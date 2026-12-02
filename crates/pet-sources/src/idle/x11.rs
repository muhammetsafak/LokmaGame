//! Linux X11: the XScreenSaver extension's `QueryInfo` reports the
//! milliseconds since the last user input. No grab, no record, no permission.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::screensaver::{ConnectionExt as _, QueryInfoReply};
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

use super::{IdleError, IdleKind, IdleSource};

pub(super) struct X11Idle {
    connection: RustConnection,
    root: Window,
}

impl X11Idle {
    /// Connects to `$DISPLAY` and checks that the extension exists. The error
    /// string is the reason the session counts as unavailable.
    pub(super) fn connect() -> Result<Self, String> {
        let (connection, screen) =
            x11rb::connect(None).map_err(|e| format!("cannot connect to the X server: {e}"))?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| "X server reported no screen".to_string())?
            .root;
        connection
            .screensaver_query_version(1, 1)
            .map_err(|e| format!("XScreenSaver query failed: {e}"))?
            .reply()
            .map_err(|e| format!("XScreenSaver extension unavailable: {e}"))?;
        Ok(Self { connection, root })
    }
}

impl IdleSource for X11Idle {
    fn kind(&self) -> IdleKind {
        IdleKind::X11
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        let reply: QueryInfoReply = self
            .connection
            .screensaver_query_info(self.root)
            .map_err(|e| IdleError::Read(e.to_string()))?
            .reply()
            .map_err(|e| IdleError::Read(e.to_string()))?;
        Ok(Duration::from_millis(u64::from(reply.ms_since_user_input)))
    }
}
