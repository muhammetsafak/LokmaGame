//! The tray icon: left click toggles the window, right click opens a menu
//! with "Göster / Gizle" and "Çık", plus an "update" entry on top while an
//! update waits (the window may be hidden, and a hidden window draws nothing).
//!
//! Tray events arrive on the thread that pumps the tray's messages. They are
//! forwarded over a channel and the app is woken with `request_repaint`, which
//! also reaches an app whose window is hidden. Nothing here touches the game.
//!
//! A Win32 menu that is open freezes the event loop (observed on Windows), so
//! nothing time-critical may live on the UI thread: the engine and the sensors
//! run on their own threads.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::menu::UpdateEntry;

/// What the user asked of the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Show the window if hidden, hide it if shown.
    Toggle,
    /// Install the update the entry offered.
    Update,
    Quit,
}

/// The "update" entry and where it sits in the menu: first, then a separator.
struct UpdateSlot {
    menu: Menu,
    item: MenuItem,
    separator: PredefinedMenuItem,
    /// What the menu shows now; `None` while the entry is not in the menu.
    shown: Option<UpdateEntry>,
}

pub struct Tray {
    /// Dropping the icon removes it from the tray, so it is kept alive.
    _icon: TrayIcon,
    commands: Receiver<TrayCommand>,
    update: UpdateSlot,
}

impl Tray {
    /// Creates the icon. The error text is for the log; a missing tray (for
    /// example a Linux desktop without a StatusNotifier host) is not fatal.
    pub fn new(ctx: &egui::Context) -> Result<Self, String> {
        let toggle = MenuItem::new("Göster / Gizle", true, None);
        let quit = MenuItem::new("Çık", true, None);
        // Created disabled and not in the menu: see `show_update`.
        let update = MenuItem::new("Güncelle", false, None);
        let menu = Menu::new();
        menu.append_items(&[&toggle, &PredefinedMenuItem::separator(), &quit])
            .map_err(|err| err.to_string())?;

        let (sender, commands) = mpsc::channel();

        {
            let sender = sender.clone();
            let ctx = ctx.clone();
            let toggle_id: MenuId = toggle.id().clone();
            let quit_id: MenuId = quit.id().clone();
            let update_id: MenuId = update.id().clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                let command = if event.id == toggle_id {
                    TrayCommand::Toggle
                } else if event.id == update_id {
                    TrayCommand::Update
                } else if event.id == quit_id {
                    TrayCommand::Quit
                } else {
                    return;
                };
                let _ = sender.send(command);
                ctx.request_repaint();
            })));
        }
        {
            let ctx = ctx.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let _ = sender.send(TrayCommand::Toggle);
                    ctx.request_repaint();
                }
            }));
        }

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            // The menu belongs to the right button; the left one toggles.
            .with_menu_on_left_click(false)
            .with_tooltip("Lokma Game (sol tık: göster / gizle)")
            .with_icon(icon_image())
            .build()
            .map_err(|err| err.to_string())?;
        Ok(Self {
            _icon: icon,
            commands,
            update: UpdateSlot {
                menu,
                item: update,
                separator: PredefinedMenuItem::separator(),
                shown: None,
            },
        })
    }

    /// Shows, relabels or removes the update entry. Cheap when nothing
    /// changed. A failure only means the entry is not up to date: it is
    /// logged, never fatal.
    pub fn show_update(&mut self, entry: Option<&UpdateEntry>) {
        let slot = &mut self.update;
        if slot.shown.as_ref() == entry {
            return;
        }
        let result = match entry {
            Some(entry) => {
                slot.item.set_text(&entry.label);
                slot.item.set_enabled(entry.clickable);
                if slot.shown.is_some() {
                    Ok(())
                } else {
                    slot.menu
                        .insert(&slot.item, 0)
                        .and_then(|()| slot.menu.insert(&slot.separator, 1))
                }
            }
            None => slot
                .menu
                .remove(&slot.item)
                .and_then(|()| slot.menu.remove(&slot.separator)),
        };
        match result {
            Ok(()) => slot.shown = entry.cloned(),
            Err(err) => eprintln!("lokmagame: cannot update the tray menu: {err}"),
        }
    }

    /// Everything the user asked since the last call.
    pub fn drain(&self) -> Vec<TrayCommand> {
        self.commands.try_iter().collect()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // The handlers are process-wide; stop them from feeding a dead channel.
        MenuEvent::set_event_handler(None);
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
    }
}

/// 32x32 RGBA pet face drawn in code (no asset files): an orange blob with
/// two eyes and a smile. Anti-aliased by coverage over a one pixel edge.
fn icon_image() -> Icon {
    const N: u32 = 32;
    const BODY: [u8; 3] = [255, 170, 100];
    const OUTLINE: [u8; 3] = [150, 80, 40];
    const EYE: [u8; 3] = [40, 28, 24];

    let size = N as f32;
    let centre = (size - 1.0) / 2.0;
    let coverage = |distance: f32, radius: f32| (radius - distance + 0.5).clamp(0.0, 1.0);

    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32, y as f32);
            // Body: a slightly wide ellipse.
            let body_distance =
                (((fx - centre) / 1.05).powi(2) + ((fy - centre - 1.0) / 0.95).powi(2)).sqrt();
            let body = coverage(body_distance, 14.0);
            let outline = coverage(body_distance, 14.0) - coverage(body_distance, 12.2);

            let mut colour = BODY.map(f32::from);
            for (c, o) in colour.iter_mut().zip(OUTLINE) {
                *c += (f32::from(o) - *c) * outline.clamp(0.0, 1.0);
            }

            // Eyes.
            for eye_x in [centre - 5.0, centre + 5.0] {
                let distance =
                    ((fx - eye_x).powi(2) + ((fy - (centre - 2.0)) / 1.3).powi(2)).sqrt();
                let eye = coverage(distance, 2.2);
                for (c, e) in colour.iter_mut().zip(EYE) {
                    *c += (f32::from(e) - *c) * eye;
                }
            }

            // Smile: a thin arc below the eyes.
            let dx = fx - centre;
            let arc_y = centre + 5.5 + dx * dx / 18.0 - 2.0;
            let smile = if dx.abs() <= 6.5 {
                coverage((fy - arc_y).abs(), 0.8)
            } else {
                0.0
            };
            for (c, e) in colour.iter_mut().zip(EYE) {
                *c += (f32::from(e) - *c) * smile;
            }

            rgba.extend_from_slice(&[
                colour[0].round() as u8,
                colour[1].round() as u8,
                colour[2].round() as u8,
                (body * 255.0).round() as u8,
            ]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("a 32x32 RGBA buffer is a valid icon")
}
