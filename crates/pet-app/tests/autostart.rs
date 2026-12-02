//! The autostart switch, tested against a fake store and against file stores
//! rooted in temporary directories. Nothing here touches the real login list
//! (the Windows `Run` key, `~/.config/autostart`, `~/Library/LaunchAgents`).

use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use pet_app::autostart::{
    Autostart, AutostartError, AutostartStore, DESKTOP_ENTRY_FILE, FileStore, LAUNCH_AGENT_LABEL,
    Launch, LoginRegistry, RunKeyStore, approval_disables, desktop_entry, launch_agent_plist,
    windows_run_command,
};

fn exe() -> PathBuf {
    std::env::temp_dir()
        .join("Virtual Game")
        .join("virtualgame")
}

fn launch() -> Launch {
    Launch::new(&exe()).expect("an absolute path")
}

// ---------------------------------------------------------------------------
// A fake login list
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FakeState {
    entry: Option<String>,
    writes: u32,
    removals: u32,
    /// Fail the next write or removal.
    fail: bool,
}

#[derive(Clone, Default)]
struct FakeStore(Rc<RefCell<FakeState>>);

impl FakeStore {
    fn state(&self) -> std::cell::Ref<'_, FakeState> {
        self.0.borrow()
    }
}

impl AutostartStore for FakeStore {
    fn is_enabled(&self) -> Result<bool, AutostartError> {
        Ok(self.0.borrow().entry.is_some())
    }

    fn enable(&mut self, launch: &Launch) -> Result<(), AutostartError> {
        let mut state = self.0.borrow_mut();
        if state.fail {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        state.entry = Some(launch.exe().to_owned());
        state.writes += 1;
        Ok(())
    }

    fn disable(&mut self) -> Result<(), AutostartError> {
        let mut state = self.0.borrow_mut();
        if state.fail {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        state.entry = None;
        state.removals += 1;
        Ok(())
    }
}

fn with_fake() -> (Autostart, FakeStore) {
    let store = FakeStore::default();
    (Autostart::new(Box::new(store.clone()), launch()), store)
}

#[test]
fn it_is_off_until_the_user_turns_it_on() {
    let (autostart, store) = with_fake();
    assert!(!autostart.is_enabled().unwrap());
    assert_eq!(store.state().writes, 0);
    assert_eq!(store.state().removals, 0);
}

#[test]
fn turning_it_on_writes_the_entry_for_this_program() {
    let (mut autostart, store) = with_fake();
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
    assert_eq!(store.state().entry.as_deref(), Some(launch().exe()));
}

#[test]
fn turning_it_off_removes_the_entry() {
    let (mut autostart, store) = with_fake();
    autostart.set_enabled(true).unwrap();
    autostart.set_enabled(false).unwrap();
    assert!(!autostart.is_enabled().unwrap());
    assert_eq!(store.state().entry, None);
}

#[test]
fn the_requested_state_is_applied_whatever_the_entry_looks_like_now() {
    // The menu shows what it read when it opened. If the entry changed behind
    // its back, the user's click still means "set it to this".
    let (mut autostart, store) = with_fake();
    autostart.set_enabled(true).unwrap();
    // The user removes the entry in the system's own settings, then unchecks the
    // box that still shows it as on.
    store.0.borrow_mut().entry = None;
    autostart.set_enabled(false).unwrap();
    assert!(
        !autostart.is_enabled().unwrap(),
        "unchecking must not turn it on"
    );

    // And the other way: the entry appeared behind the menu's back, the user
    // checks the box that showed it off.
    store.0.borrow_mut().entry = Some(launch().exe().to_owned());
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap(), "asking twice is harmless");
}

#[test]
fn turning_it_on_again_rewrites_a_stale_entry() {
    let (mut autostart, store) = with_fake();
    store.0.borrow_mut().entry = Some("/somewhere/else/virtualgame".into());
    autostart.set_enabled(true).unwrap();
    assert_eq!(store.state().entry.as_deref(), Some(launch().exe()));
}

#[test]
fn a_failed_change_is_reported_and_leaves_the_entry_alone() {
    let (mut autostart, store) = with_fake();
    store.0.borrow_mut().fail = true;
    assert!(matches!(
        autostart.set_enabled(true),
        Err(AutostartError::Io(_))
    ));
    assert!(!autostart.is_enabled().unwrap());

    store.0.borrow_mut().fail = false;
    autostart.set_enabled(true).unwrap();
    store.0.borrow_mut().fail = true;
    assert!(autostart.set_enabled(false).is_err());
    assert!(autostart.is_enabled().unwrap());
}

// ---------------------------------------------------------------------------
// The program path
// ---------------------------------------------------------------------------

#[test]
fn a_relative_program_path_is_refused() {
    let err = Launch::new(std::path::Path::new("virtualgame")).unwrap_err();
    assert!(matches!(err, AutostartError::UnusablePath(_)));
}

#[test]
fn a_path_with_a_line_break_or_other_control_character_is_refused() {
    // A line break would split the `Exec=` line of a `.desktop` file in two and
    // the second half would be read as a key of its own.
    for name in ["a\nExec=evil", "a\tb", "a\rb", "a\u{7}b"] {
        let err = Launch::new(&std::env::temp_dir().join(name)).unwrap_err();
        assert!(
            matches!(err, AutostartError::UnusablePath(_)),
            "{name:?} must be refused"
        );
    }
}

#[test]
fn a_macos_translocated_path_is_refused_with_its_own_error() {
    let path = "/private/var/folders/ab/cd/T/AppTranslocation/6F2C1D9E-0000-4000-8000-0123456789AB/d/VirtualGame.app/Contents/MacOS/virtualgame";
    assert!(pet_app::autostart::is_translocated(path));
    let err = Launch::new(std::path::Path::new(path)).unwrap_err();
    assert!(matches!(err, AutostartError::Translocated(_)), "{err}");
    assert!(err.to_string().contains("Applications"));

    assert!(!pet_app::autostart::is_translocated(
        "/Applications/VirtualGame.app/Contents/MacOS/virtualgame"
    ));
}

#[test]
fn the_current_executable_is_usable() {
    let launch = Launch::current().expect("the test binary has an absolute UTF-8 path");
    assert!(std::path::Path::new(launch.exe()).is_absolute());
}

// ---------------------------------------------------------------------------
// Entry formats
// ---------------------------------------------------------------------------

#[test]
fn the_windows_value_is_the_quoted_path() {
    let launch = launch();
    assert_eq!(
        windows_run_command(&launch),
        format!("\"{}\"", exe().to_str().unwrap())
    );
}

#[test]
fn the_desktop_entry_quotes_the_path_and_has_the_required_keys() {
    let text = desktop_entry(&launch());
    assert!(text.starts_with("[Desktop Entry]\n"));
    assert!(text.contains("\nType=Application\n"));
    assert!(text.contains("\nName=VirtualGame\n"));
    assert!(text.contains("\nTerminal=false\n"));
    let exec = text
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .expect("an Exec line");
    assert!(exec.starts_with('"') && exec.ends_with('"'), "{exec}");
    // A path with a space stays one quoted argument.
    assert!(exec.contains("Virtual Game"));
}

#[test]
fn the_desktop_entry_escapes_what_the_specification_reserves() {
    let path = std::env::temp_dir().join("a\"b$c`d%e");
    let text = desktop_entry(&Launch::new(&path).unwrap());
    let exec = text
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .unwrap();
    // `"`, `$` and `` ` `` get a quoting backslash, which the string escape
    // doubles; `%` is doubled.
    assert!(exec.contains("a\\\\\"b\\\\$c\\\\`d%%e"), "{exec}");
}

#[test]
fn the_desktop_entry_doubles_backslashes_twice() {
    let path = PathBuf::from(if cfg!(windows) {
        r"C:\odd\path"
    } else {
        r"/odd\path"
    });
    let text = desktop_entry(&Launch::new(&path).unwrap());
    let exec = text
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .unwrap();
    // One backslash in the path becomes four in the file.
    assert!(exec.contains(r"odd\\\\path"), "{exec}");
}

#[test]
fn the_launch_agent_runs_the_program_once_at_login() {
    let text = launch_agent_plist(&launch());
    assert!(text.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
    assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(!text.contains("KeepAlive"));
    assert!(text.contains(&format!("<string>{}</string>", exe().to_str().unwrap())));
}

#[test]
fn the_launch_agent_escapes_xml() {
    let path = std::env::temp_dir().join("a&b<c>d'e");
    let text = launch_agent_plist(&Launch::new(&path).unwrap());
    assert!(text.contains("a&amp;b&lt;c&gt;d&apos;e"));
    assert!(!text.contains("a&b"));
}

// ---------------------------------------------------------------------------
// File stores in a temporary directory
// ---------------------------------------------------------------------------

#[test]
fn the_xdg_store_creates_and_removes_the_autostart_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::xdg_in(dir.path());
    assert_eq!(
        store.path(),
        dir.path().join("autostart").join(DESKTOP_ENTRY_FILE)
    );
    assert!(!store.is_enabled().unwrap());

    store.enable(&launch()).unwrap();
    assert!(store.is_enabled().unwrap());
    let written = std::fs::read_to_string(store.path()).unwrap();
    assert_eq!(written, desktop_entry(&launch()));

    store.disable().unwrap();
    assert!(!store.is_enabled().unwrap());
    assert!(!store.path().exists());
}

#[test]
fn the_launch_agent_store_creates_and_removes_the_plist() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::launch_agent_in(dir.path());
    assert_eq!(
        store.path(),
        dir.path()
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    );
    store.enable(&launch()).unwrap();
    assert_eq!(
        std::fs::read_to_string(store.path()).unwrap(),
        launch_agent_plist(&launch())
    );
    store.disable().unwrap();
    assert!(!store.path().exists());
}

#[test]
fn removing_a_missing_file_entry_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::xdg_in(dir.path());
    store.disable().unwrap();
    store.disable().unwrap();
}

#[test]
fn enabling_twice_replaces_the_file_and_leaves_no_temporary_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::xdg_in(dir.path());
    store.enable(&launch()).unwrap();
    let moved = Launch::new(&std::env::temp_dir().join("moved").join("virtualgame")).unwrap();
    store.enable(&moved).unwrap();
    assert_eq!(
        std::fs::read_to_string(store.path()).unwrap(),
        desktop_entry(&moved)
    );
    let leftovers: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, [std::ffi::OsString::from(DESKTOP_ENTRY_FILE)]);
}

#[test]
fn a_blocked_directory_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    // `autostart` exists as a plain file, so the directory cannot be made.
    std::fs::write(dir.path().join("autostart"), b"in the way").unwrap();
    let mut store = FileStore::xdg_in(dir.path());
    assert!(matches!(
        store.enable(&launch()),
        Err(AutostartError::Io(_))
    ));
}

#[test]
fn a_file_store_drives_the_switch_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut autostart = Autostart::new(Box::new(FileStore::xdg_in(dir.path())), launch());
    assert!(!autostart.is_enabled().unwrap());
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
    assert!(
        dir.path()
            .join("autostart")
            .join(DESKTOP_ENTRY_FILE)
            .exists()
    );
    autostart.set_enabled(false).unwrap();
    assert!(!autostart.is_enabled().unwrap());
    assert!(
        !dir.path()
            .join("autostart")
            .join(DESKTOP_ENTRY_FILE)
            .exists()
    );
}

// ---------------------------------------------------------------------------
// The Windows store, against a fake registry
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FakeRegistryState {
    /// The `Run` value, `None` when absent.
    run: Option<String>,
    /// The `StartupApproved\Run` value, `None` when absent.
    approval: Option<Vec<u8>>,
}

#[derive(Clone, Default)]
struct FakeRegistry(Rc<RefCell<FakeRegistryState>>);

impl LoginRegistry for FakeRegistry {
    fn run_exists(&self) -> Result<bool, AutostartError> {
        Ok(self.0.borrow().run.is_some())
    }

    fn set_run(&mut self, command: &str) -> Result<(), AutostartError> {
        self.0.borrow_mut().run = Some(command.to_owned());
        Ok(())
    }

    fn delete_run(&mut self) -> Result<(), AutostartError> {
        self.0.borrow_mut().run = None;
        Ok(())
    }

    fn approval(&self) -> Result<Option<Vec<u8>>, AutostartError> {
        Ok(self.0.borrow().approval.clone())
    }

    fn delete_approval(&mut self) -> Result<(), AutostartError> {
        self.0.borrow_mut().approval = None;
        Ok(())
    }
}

fn with_fake_registry() -> (Autostart, FakeRegistry) {
    let registry = FakeRegistry::default();
    let autostart = Autostart::new(Box::new(RunKeyStore::new(registry.clone())), launch());
    (autostart, registry)
}

/// What Windows writes when the user switches an entry off (`03 00 ... `
/// followed by a FILETIME) and on again (`02 00 ...`).
fn approval_off() -> Vec<u8> {
    let mut value = vec![0x03, 0, 0, 0];
    value.extend_from_slice(&[0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0x01]);
    value
}

fn approval_on() -> Vec<u8> {
    let mut value = vec![0x02, 0, 0, 0];
    value.extend_from_slice(&[0; 8]);
    value
}

#[test]
fn the_approval_flag_is_read_from_the_low_bit_of_the_first_byte() {
    assert!(approval_disables(&[0x03, 0, 0, 0]));
    assert!(approval_disables(&[0x01]));
    assert!(!approval_disables(&[0x02, 0, 0, 0]));
    assert!(!approval_disables(&[0x06, 0, 0, 0]));
    assert!(!approval_disables(&[]), "an empty value disables nothing");
}

#[test]
fn the_windows_store_is_off_until_the_user_turns_it_on() {
    let (autostart, registry) = with_fake_registry();
    assert!(!autostart.is_enabled().unwrap());
    assert_eq!(registry.0.borrow().run, None);
}

#[test]
fn turning_it_on_writes_the_quoted_path_to_the_run_value() {
    let (mut autostart, registry) = with_fake_registry();
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
    assert_eq!(
        registry.0.borrow().run.as_deref(),
        Some(windows_run_command(&launch()).as_str())
    );
}

#[test]
fn an_entry_switched_off_in_windows_settings_reads_as_off() {
    // Settings, Apps, Startup leaves the `Run` value and flags it in
    // `StartupApproved\Run`.
    let (mut autostart, registry) = with_fake_registry();
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());

    registry.0.borrow_mut().approval = Some(approval_off());
    assert!(
        !autostart.is_enabled().unwrap(),
        "the menu must not show it as on while Windows will not start it"
    );
}

#[test]
fn an_entry_switched_on_in_windows_settings_reads_as_on() {
    let (mut autostart, registry) = with_fake_registry();
    autostart.set_enabled(true).unwrap();
    registry.0.borrow_mut().approval = Some(approval_on());
    assert!(autostart.is_enabled().unwrap());
}

#[test]
fn turning_it_on_again_lifts_a_windows_settings_disabling() {
    let (mut autostart, registry) = with_fake_registry();
    autostart.set_enabled(true).unwrap();
    registry.0.borrow_mut().approval = Some(approval_off());
    assert!(!autostart.is_enabled().unwrap());

    // The user checks the box in the menu.
    autostart.set_enabled(true).unwrap();
    assert!(
        autostart.is_enabled().unwrap(),
        "checking the box has to make Windows start the program again"
    );
    assert_eq!(registry.0.borrow().approval, None);
    assert!(registry.0.borrow().run.is_some());
}

#[test]
fn turning_it_off_after_a_settings_disabling_clears_both_values() {
    let (mut autostart, registry) = with_fake_registry();
    autostart.set_enabled(true).unwrap();
    registry.0.borrow_mut().approval = Some(approval_off());

    autostart.set_enabled(false).unwrap();
    assert_eq!(registry.0.borrow().run, None);
    assert_eq!(
        registry.0.borrow().approval,
        None,
        "a leftover flag would keep a later, re-created entry off"
    );
    // Turning it on later works from a clean slate.
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
}

#[test]
fn a_leftover_flag_without_a_run_value_is_not_an_entry() {
    // Windows keeps flags of removed entries; they must not count as enabled
    // (or as anything else).
    let (autostart, registry) = with_fake_registry();
    registry.0.borrow_mut().approval = Some(approval_on());
    assert!(!autostart.is_enabled().unwrap());
    registry.0.borrow_mut().approval = Some(approval_off());
    assert!(!autostart.is_enabled().unwrap());
}

#[test]
fn turning_it_on_with_a_leftover_flag_and_no_run_value_works() {
    let (mut autostart, registry) = with_fake_registry();
    registry.0.borrow_mut().approval = Some(approval_off());
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
}
