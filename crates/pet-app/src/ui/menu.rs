//! The right-click menu: care actions, hide and quit.
//!
//! It is an egui menu popup, so Escape closes it, the arrow keys move through
//! it and Enter activates the focused item. It returns the user's choice; what
//! happens next is `ui/mod.rs`'s business.

use eframe::egui::{Button, Checkbox, Popup, PopupAnchor, Pos2, Response, SetOpenCommand, Ui};

/// What the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Feed,
    Play,
    Rest,
    /// Set start-at-login to what the check box now shows.
    SetAutostart(bool),
    Hide,
    Quit,
}

/// The start-at-login setting as the menu shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartItem {
    /// The system's login list cannot be read or changed.
    Unavailable,
    /// A macOS app running from a temporary (translocated) copy: a login entry
    /// would be dead after the next restart.
    NeedsInstall,
    On,
    Off,
}

/// What the menu needs to know to label and enable its items.
#[derive(Debug, Clone, Copy)]
pub struct MenuModel {
    pub points: u64,
    pub feed_cost: u64,
    pub play_cost: u64,
    pub rest_cost: u64,
    pub autostart: AutostartItem,
    /// Hiding is only offered when the tray can bring the window back.
    pub can_hide: bool,
    /// The save file is from a newer version: the game is closed and the care
    /// actions are off (hide, quit and the login setting still work).
    pub game_locked: bool,
}

impl MenuModel {
    /// Whether a care action costing `cost` can be picked.
    fn can_care(&self, cost: u64) -> bool {
        !self.game_locked && self.points >= cost
    }

    /// Why a care action costing `cost` is off.
    fn care_refusal(&self, cost: u64) -> String {
        if self.game_locked {
            "Oyun kapalı: kayıt daha yeni bir sürümle yazılmış".to_owned()
        } else {
            format!("Yetersiz puan: {cost} gerekli, {} var", self.points)
        }
    }
}

/// How the menu is asked to open or close this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Request {
    /// Open now, at the anchor (a secondary click, or the keyboard).
    Open,
    /// Leave as is.
    Keep,
}

/// Shows the menu anchored to `anchor` (the last place it was opened at) and
/// returns the item picked this frame, if any.
pub fn show(
    response: &Response,
    anchor: Pos2,
    request: Request,
    model: MenuModel,
) -> Option<Choice> {
    let open = match request {
        Request::Open => Some(SetOpenCommand::Bool(true)),
        Request::Keep => None,
    };
    Popup::menu(response)
        .open_memory(open)
        .anchor(PopupAnchor::Position(anchor))
        .accessible_name("Evcil hayvan menüsü")
        .show(|ui| items(ui, model))
        .and_then(|inner| inner.inner)
}

fn items(ui: &mut Ui, model: MenuModel) -> Option<Choice> {
    ui.set_min_width(168.0);
    let mut picked = None;

    let care = [
        ("Besle", model.feed_cost, Choice::Feed),
        ("Oyna", model.play_cost, Choice::Play),
        ("Dinlendir", model.rest_cost, Choice::Rest),
    ];
    for (label, cost, choice) in care {
        let enabled = model.can_care(cost);
        let response = ui.add_enabled(enabled, Button::new(format!("{label}  ({cost} puan)")));
        let response = if enabled {
            response
        } else {
            response.on_disabled_hover_text(model.care_refusal(cost))
        };
        if response.clicked() {
            picked = Some(choice);
        }
    }

    ui.separator();

    let available = !matches!(
        model.autostart,
        AutostartItem::Unavailable | AutostartItem::NeedsInstall
    );
    let mut checked = model.autostart == AutostartItem::On;
    let autostart = ui.add_enabled(available, Checkbox::new(&mut checked, "Açılışta başlat"));
    let autostart = if available {
        autostart.on_hover_text("Bilgisayara giriş yapınca VirtualGame kendiliğinden açılır")
    } else {
        autostart.on_disabled_hover_text(match model.autostart {
            AutostartItem::NeedsInstall => {
                "Önce VirtualGame'i Applications klasörüne taşıyıp yeniden açın"
            }
            _ => "Bu sistemde açılışta başlatma ayarlanamıyor",
        })
    };
    if autostart.changed() {
        picked = Some(Choice::SetAutostart(checked));
    }

    ui.separator();

    let hide = ui.add_enabled(model.can_hide, Button::new("Gizle"));
    let hide = if model.can_hide {
        hide
    } else {
        hide.on_disabled_hover_text("Tepsi simgesi kullanılamıyor, pencere geri getirilemezdi")
    };
    if hide.clicked() {
        picked = Some(Choice::Hide);
    }
    if ui.add(Button::new("Çık")).clicked() {
        picked = Some(Choice::Quit);
    }

    if picked.is_some() {
        ui.close();
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(points: u64, game_locked: bool) -> MenuModel {
        MenuModel {
            points,
            feed_cost: 10,
            play_cost: 15,
            rest_cost: 5,
            autostart: AutostartItem::Off,
            can_hide: true,
            game_locked,
        }
    }

    #[test]
    fn care_needs_enough_points() {
        let model = model(10, false);
        assert!(model.can_care(10));
        assert!(!model.can_care(11));
        assert!(model.care_refusal(11).starts_with("Yetersiz puan"));
    }

    #[test]
    fn a_locked_game_turns_every_care_action_off_whatever_the_points() {
        let model = model(1_000, true);
        assert!(!model.can_care(0));
        assert!(!model.can_care(10));
        assert!(model.care_refusal(10).starts_with("Oyun kapalı"));
    }
}
