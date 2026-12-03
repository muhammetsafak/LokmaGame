//! The tray icon: the pet's head in pixel art, showing the pet's expression;
//! left click toggles the window, right click opens a menu with "Göster /
//! Gizle" and "Çık", plus an "update" entry on top while an update waits (the
//! window may be hidden, and a hidden window draws nothing).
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

use super::character::{Expression, resting_face};
use super::menu::UpdateEntry;
use super::sprite;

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
    icon: TrayIcon,
    /// The expression the icon shows now.
    shown: IconState,
    commands: Receiver<TrayCommand>,
    update: UpdateSlot,
}

impl Tray {
    /// Creates the icon. The error text is for the log; a missing tray (for
    /// example a Linux desktop without a StatusNotifier host) is not fatal.
    pub fn new(ctx: &egui::Context, expression: Expression) -> Result<Self, String> {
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
            .with_icon(icon_for(expression))
            .build()
            .map_err(|err| err.to_string())?;
        Ok(Self {
            icon,
            shown: IconState::new(expression),
            commands,
            update: UpdateSlot {
                menu,
                item: update,
                separator: PredefinedMenuItem::separator(),
                shown: None,
            },
        })
    }

    /// Changes the icon to match `expression`. Cheap when nothing changed. A
    /// failure only leaves the old picture up: it is logged once per change,
    /// never fatal.
    pub fn show_expression(&mut self, expression: Expression) {
        if !self.shown.change_to(expression) {
            return;
        }
        if let Err(err) = self.icon.set_icon(Some(icon_for(expression))) {
            eprintln!("lokmagame: cannot change the tray icon: {err}");
        }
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

/// The expression the tray icon shows. Setting an icon is not free (a new
/// native icon on Windows, a D-Bus signal on Linux), so it is only done when
/// the expression differs from the one on show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IconState {
    expression: Expression,
}

impl IconState {
    fn new(expression: Expression) -> Self {
        Self { expression }
    }

    /// Records `expression`; whether the icon has to be set again. A failed
    /// `set_icon` is not retried: the new expression is on record all the same.
    fn change_to(&mut self, expression: Expression) -> bool {
        let changed = self.expression != expression;
        self.expression = expression;
        changed
    }
}

/// The tray icon for `expression`: the pet's head, 32 x 32, in the same
/// pixels and palette as the character on screen.
fn icon_for(expression: Expression) -> Icon {
    let size = sprite::HEAD_SIZE as u32;
    Icon::from_rgba(icon_rgba(expression), size, size).expect("a 32x32 RGBA buffer is a valid icon")
}

/// The icon's pixels, row by row, as 8-bit RGBA.
fn icon_rgba(expression: Expression) -> Vec<u8> {
    sprite::head(&resting_face(expression)).to_rgba(expression == Expression::Sad)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPRESSIONS: [Expression; 5] = [
        Expression::Happy,
        Expression::Calm,
        Expression::Worried,
        Expression::Sleepy,
        Expression::Sad,
    ];

    #[test]
    fn every_expression_has_a_valid_32_by_32_icon() {
        for expression in EXPRESSIONS {
            let rgba = icon_rgba(expression);
            assert_eq!(rgba.len(), 32 * 32 * 4, "{expression:?}");
            assert!(
                Icon::from_rgba(rgba.clone(), 32, 32).is_ok(),
                "{expression:?} is not a valid icon"
            );
            // Hard edges only: a pixel is either there or not.
            assert!(
                rgba.chunks(4).all(|pixel| pixel[3] == 0 || pixel[3] == 255),
                "{expression:?} has translucent pixels"
            );
            // A head, not a speck: well over a third of the icon is drawn, and
            // the corners (beside the ears) are empty.
            let drawn = rgba.chunks(4).filter(|pixel| pixel[3] == 255).count();
            assert!(drawn > 32 * 32 / 3, "{expression:?} draws {drawn} pixels");
            assert_eq!(rgba[3], 0, "{expression:?} top-left corner is empty");
        }
    }

    #[test]
    fn the_icon_is_only_set_again_when_the_expression_changes() {
        let mut state = IconState::new(Expression::Calm);
        // Every bookkeeping pass reports the same expression: nothing to do.
        for _ in 0..10 {
            assert!(!state.change_to(Expression::Calm));
        }
        assert!(state.change_to(Expression::Sad));
        assert!(!state.change_to(Expression::Sad));
        assert!(state.change_to(Expression::Calm), "and back again");
    }

    #[test]
    fn the_five_icons_differ_from_each_other() {
        let icons: Vec<_> = EXPRESSIONS.map(icon_rgba).to_vec();
        for (index, icon) in icons.iter().enumerate() {
            for other in &icons[index + 1..] {
                assert_ne!(icon, other);
            }
        }
    }
}
