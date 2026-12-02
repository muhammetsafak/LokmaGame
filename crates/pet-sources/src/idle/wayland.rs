//! Linux Wayland: `ext-idle-notify-v1`.
//!
//! The compositor does not expose "time since last input". Instead the client
//! registers a timeout and is told when the seat has been idle for that long
//! (`idled`) and when input resumes (`resumed`). [`IdleClock`] turns those two
//! notifications into the idle duration. Needs a compositor that implements
//! the protocol (Mutter 48+, KWin 6.4+, Sway); otherwise the source is
//! unavailable.

use std::io::ErrorKind;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

use super::{IdleClock, IdleError, IdleKind, IdleSource};

struct State {
    origin: Instant,
    clock: IdleClock,
}

pub(super) struct WaylandIdle {
    origin: Instant,
    state: State,
    queue: EventQueue<State>,
    // Kept alive: dropping the notification object stops the notifications.
    _notification: ExtIdleNotificationV1,
    _notifier: ExtIdleNotifierV1,
}

impl WaylandIdle {
    /// Connects to the compositor and registers an idle notification with the
    /// given timeout. The error string is the reason the session counts as
    /// unavailable.
    pub(super) fn connect(idle_threshold: Duration) -> Result<Self, String> {
        let connection = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland compositor: {e}"))?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .map_err(|e| format!("cannot read the Wayland registry: {e}"))?;
        let qh = queue.handle();

        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=2, ())
            .map_err(|_| "compositor does not implement ext-idle-notify-v1".to_string())?;
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=1, ())
            .map_err(|_| "compositor exposes no wl_seat".to_string())?;

        let timeout_ms = u32::try_from(idle_threshold.as_millis().max(1)).unwrap_or(u32::MAX);
        // Version 2 can ignore idle inhibitors (a playing video must not make
        // the user look "active"); version 1 cannot.
        let notification = if notifier.version() >= 2 {
            notifier.get_input_idle_notification(timeout_ms, &seat, &qh, ())
        } else {
            notifier.get_idle_notification(timeout_ms, &seat, &qh, ())
        };

        let origin = Instant::now();
        let mut state = State {
            origin,
            clock: IdleClock::new(idle_threshold),
        };
        // One round trip so protocol errors surface now and the registration
        // is known to have reached the compositor.
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("idle notification registration failed: {e}"))?;

        Ok(Self {
            origin,
            state,
            queue,
            _notification: notification,
            _notifier: notifier,
        })
    }

    /// Dispatches whatever the compositor has sent, without blocking.
    fn pump(&mut self) -> Result<(), IdleError> {
        let read_error = |e: &dyn std::fmt::Display| IdleError::Read(e.to_string());
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| read_error(&e))?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(read_error(&e)),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| read_error(&e))?;
        Ok(())
    }
}

impl IdleSource for WaylandIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::ExtIdleNotify
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        self.pump()?;
        Ok(self.state.clock.idle_for(self.origin.elapsed()))
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Globals appearing or disappearing later do not matter: the notifier
        // and seat were bound once at start-up.
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The notifier has no events.
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                state.clock.on_idled(state.origin.elapsed());
            }
            ext_idle_notification_v1::Event::Resumed => state.clock.on_resumed(),
            _ => {}
        }
    }
}
