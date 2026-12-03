//! The right-click menu: care actions, hide and quit.
//!
//! It is an egui menu popup, so Escape closes it, the arrow keys move through
//! it and Enter activates the focused item. It returns the user's choice; what
//! happens next is `ui/mod.rs`'s business.

use eframe::egui::{Button, Checkbox, Popup, PopupAnchor, Pos2, Response, SetOpenCommand, Ui};

use crate::update::UpdateState;

/// What the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Feed,
    Play,
    Rest,
    /// Set start-at-login to what the check box now shows.
    SetAutostart(bool),
    /// Turn the background update check on or off, as the check box now shows.
    SetUpdateCheck(bool),
    /// Download and install the update the menu offered.
    InstallUpdate,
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

/// The "check for updates automatically" setting as the menu shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheckItem {
    /// This run has no updater (a screenshot run, or an installation that
    /// cannot update): the setting cannot be changed.
    Unavailable,
    On,
    Off,
}

/// The "update to vX.Y.Z" entry, shared by the right-click menu and the tray
/// menu so that both say the same thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateEntry {
    pub label: String,
    /// `false` while the update is being installed.
    pub clickable: bool,
}

/// The entry for the updater's state; `None` when there is nothing to offer
/// (up to date, checking, switched off, or a failed check: a background check
/// that fails is not worth interrupting the user for).
///
/// `retry` is the version of an installation that failed in a way the user
/// may try again; it turns a `Failed` state into a "try again" entry (the
/// updater keeps the release and accepts a new installation request then).
pub fn update_entry(state: &UpdateState, retry: Option<&str>) -> Option<UpdateEntry> {
    match state {
        UpdateState::Failed { .. } => retry.map(|version| UpdateEntry {
            label: format!("v{version} güncellemesini tekrar dene"),
            clickable: true,
        }),
        UpdateState::Available { version } => Some(UpdateEntry {
            label: format!("v{version} sürümüne güncelle"),
            clickable: true,
        }),
        UpdateState::Downloading => Some(UpdateEntry {
            label: "Güncelleme indiriliyor…".to_owned(),
            clickable: false,
        }),
        UpdateState::ReadyToRestart => Some(UpdateEntry {
            label: "Yeniden başlatılıyor…".to_owned(),
            clickable: false,
        }),
        UpdateState::Disabled
        | UpdateState::Idle
        | UpdateState::Checking
        | UpdateState::UpToDate => None,
    }
}

/// What the menu needs to know to label and enable its items.
#[derive(Debug, Clone)]
pub struct MenuModel {
    pub points: u64,
    pub feed_cost: u64,
    pub play_cost: u64,
    pub rest_cost: u64,
    pub autostart: AutostartItem,
    pub update_check: UpdateCheckItem,
    /// What the updater is doing; an update entry is offered while one waits.
    pub update: UpdateState,
    /// Set after an installation failed in a way worth another try.
    pub retry_version: Option<String>,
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

    /// The update entry to show at the top of the menu, if any.
    pub fn update_entry(&self) -> Option<UpdateEntry> {
        update_entry(&self.update, self.retry_version.as_deref())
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
    model: &MenuModel,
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

fn items(ui: &mut Ui, model: &MenuModel) -> Option<Choice> {
    ui.set_min_width(168.0);
    let mut picked = None;

    if let Some(entry) = model.update_entry() {
        if ui
            .add_enabled(entry.clickable, Button::new(entry.label))
            .clicked()
        {
            picked = Some(Choice::InstallUpdate);
        }
        ui.separator();
    }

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
        autostart.on_hover_text("Bilgisayara giriş yapınca Lokma Game kendiliğinden açılır")
    } else {
        autostart.on_disabled_hover_text(match model.autostart {
            AutostartItem::NeedsInstall => {
                "Önce Lokma Game'i Applications klasörüne taşıyıp yeniden açın"
            }
            _ => "Bu sistemde açılışta başlatma ayarlanamıyor",
        })
    };
    if autostart.changed() {
        picked = Some(Choice::SetAutostart(checked));
    }

    let update_available = model.update_check != UpdateCheckItem::Unavailable;
    let mut update_checked = model.update_check == UpdateCheckItem::On;
    let update_check = ui.add_enabled(
        update_available,
        Checkbox::new(&mut update_checked, "Güncellemeleri otomatik denetle"),
    );
    let update_check = if update_available {
        update_check.on_hover_text(
            "Günde bir yeni sürüm var mı diye bakılır; kurulum yalnız sizin onayınızla yapılır",
        )
    } else {
        update_check.on_disabled_hover_text("Bu kurulumda güncelleme denetlenemiyor")
    };
    if update_check.changed() {
        picked = Some(Choice::SetUpdateCheck(update_checked));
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
            update_check: UpdateCheckItem::On,
            update: UpdateState::Idle,
            retry_version: None,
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

    #[test]
    fn an_available_update_produces_a_clickable_entry_naming_the_version() {
        let mut model = model(0, false);
        model.update = UpdateState::Available {
            version: "1.2.3".to_owned(),
        };
        let entry = model.update_entry().expect("an update entry");
        assert_eq!(entry.label, "v1.2.3 sürümüne güncelle");
        assert!(entry.clickable);
    }

    #[test]
    fn an_update_that_is_being_installed_shows_a_disabled_entry() {
        for state in [UpdateState::Downloading, UpdateState::ReadyToRestart] {
            let entry = update_entry(&state, None).expect("an entry while installing");
            assert!(!entry.clickable, "{state:?}");
        }
    }

    #[test]
    fn no_update_entry_unless_an_update_is_waiting_or_being_installed() {
        for state in [
            UpdateState::Disabled,
            UpdateState::Idle,
            UpdateState::Checking,
            UpdateState::UpToDate,
            UpdateState::Failed {
                reason: crate::update::UpdateFailure::new("download_failed", "offline"),
            },
        ] {
            assert_eq!(update_entry(&state, None), None, "{state:?}");
        }
    }

    #[test]
    fn a_failed_installation_can_be_offered_again_but_a_plain_failure_is_not() {
        let failed = UpdateState::Failed {
            reason: crate::update::UpdateFailure::new("hash_mismatch", "bad"),
        };
        assert_eq!(update_entry(&failed, None), None);
        let entry = update_entry(&failed, Some("1.2.3")).expect("a retry entry");
        assert!(entry.label.contains("1.2.3") && entry.label.contains("tekrar dene"));
        assert!(entry.clickable);
        // The retry hint means nothing outside a failure.
        assert_eq!(update_entry(&UpdateState::UpToDate, Some("1.2.3")), None);
    }
}
