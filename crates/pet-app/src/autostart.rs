//! Start the pet when the user logs in (opt-in, off by default).
//!
//! The user's choice lives in the operating system's own login-item list, not
//! in the pet's save file: the system's entry is the setting, so removing or
//! disabling it in the system's own settings is seen by the menu (it is read
//! again every time the menu opens).
//!
//! The system part sits behind [`AutostartStore`] so the logic (and the tests)
//! never need the real thing:
//!
//! - Windows: a value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
//!   plus the "approved" flag Windows keeps next to it (see [`RunKeyStore`]).
//! - macOS: a launch agent, `~/Library/LaunchAgents/io.github.muhammetsafak.lokmagame.plist`.
//! - Linux and other Unix: an XDG autostart file,
//!   `$XDG_CONFIG_HOME/autostart/lokmagame.desktop`.
//!
//! The macOS and Linux stores are plain files ([`FileStore`]) and take their
//! directory as a parameter. The Windows store's logic runs against the
//! [`LoginRegistry`] trait (a fake in the tests); only the thin
//! `SystemRegistry` behind it talks to the real registry, and that part is
//! exercised by hand.
//!
//! No other crate is involved on purpose: `auto-launch` drives macOS through
//! AppleScript by default (an "automation" permission prompt) and each of these
//! three mechanisms is a few lines.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Name of the Windows `Run` value.
pub const REGISTRY_VALUE_NAME: &str = "LokmaGame";
/// File name of the XDG autostart entry.
pub const DESKTOP_ENTRY_FILE: &str = "lokmagame.desktop";
/// Label (and file stem) of the macOS launch agent. Also the bundle identifier
/// in `packaging/macos/Info.plist`; keep the two in step.
pub const LAUNCH_AGENT_LABEL: &str = "io.github.muhammetsafak.lokmagame";

#[derive(Debug)]
pub enum AutostartError {
    /// This system has no login-item mechanism the app knows, or its location
    /// (home directory, config directory) cannot be determined.
    Unavailable(String),
    /// The running program's path is unknown, relative or not valid Unicode, so
    /// it cannot be written into a login entry.
    UnusablePath(PathBuf),
    /// macOS runs a quarantined app that the user has not moved from a random
    /// read-only copy ("App Translocation"); a login entry pointing there
    /// would be dead after the next restart.
    Translocated(PathBuf),
    Io(io::Error),
    /// A Windows registry call failed with this Win32 error code.
    Registry(u32),
}

impl fmt::Display for AutostartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "login start is unavailable: {why}"),
            Self::UnusablePath(path) => write!(
                f,
                "the program path cannot be used for a login entry: {}",
                path.display()
            ),
            Self::Translocated(path) => write!(
                f,
                "the app runs from a temporary location ({}); move it to the \
                 Applications folder and start it again",
                path.display()
            ),
            Self::Io(err) => write!(f, "cannot update the login entry: {err}"),
            Self::Registry(code) => write!(f, "registry error {code}"),
        }
    }
}

impl std::error::Error for AutostartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for AutostartError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// What a login entry starts: this program, with no arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    exe: String,
}

impl Launch {
    /// `exe` must be absolute, valid Unicode and free of control characters
    /// (login entries are text files and registry strings; a path that does
    /// not survive the trip would start something else, or nothing, and a line
    /// break in it would split a `.desktop` line in two). A path inside a macOS
    /// App Translocation directory is refused with
    /// [`AutostartError::Translocated`].
    pub fn new(exe: &Path) -> Result<Self, AutostartError> {
        let Some(text) = exe.to_str() else {
            return Err(AutostartError::UnusablePath(exe.to_path_buf()));
        };
        if is_translocated(text) {
            return Err(AutostartError::Translocated(exe.to_path_buf()));
        }
        if !exe.is_absolute() || text.chars().any(char::is_control) {
            return Err(AutostartError::UnusablePath(exe.to_path_buf()));
        }
        Ok(Self {
            exe: text.to_owned(),
        })
    }

    /// The running executable.
    pub fn current() -> Result<Self, AutostartError> {
        let exe = std::env::current_exe()?;
        Self::new(&exe)
    }

    pub fn exe(&self) -> &str {
        &self.exe
    }
}

/// Whether `path` is in the randomized read-only location macOS runs a
/// quarantined app from when the user has not moved it (Gatekeeper Path
/// Randomization).
pub fn is_translocated(path: &str) -> bool {
    path.contains("/AppTranslocation/")
}

/// Where the login entry is kept. One implementation per mechanism, plus a fake
/// in the tests.
pub trait AutostartStore {
    /// Whether the system will start a program at login: an entry exists
    /// (whatever program it points at) and the user has not disabled it.
    fn is_enabled(&self) -> Result<bool, AutostartError>;
    /// Writes the entry, replacing an older one (for example from a copy of the
    /// program that has since moved), and lifts a disabling the user did in the
    /// system's settings.
    fn enable(&mut self, launch: &Launch) -> Result<(), AutostartError>;
    /// Removes the entry; a missing entry is not an error.
    fn disable(&mut self) -> Result<(), AutostartError>;
}

/// The switch the UI flips.
pub struct Autostart {
    store: Box<dyn AutostartStore>,
    launch: Launch,
}

impl fmt::Debug for Autostart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Autostart")
            .field("launch", &self.launch)
            .finish_non_exhaustive()
    }
}

impl Autostart {
    pub fn new(store: Box<dyn AutostartStore>, launch: Launch) -> Self {
        Self { store, launch }
    }

    /// The real thing: this system's login-item mechanism, starting the
    /// running executable. Touches nothing until [`Autostart::set_enabled`].
    /// Fails with [`AutostartError::Translocated`] for a macOS app that runs
    /// from a translocated copy.
    pub fn system() -> Result<Self, AutostartError> {
        Ok(Self::new(system_store()?, Launch::current()?))
    }

    pub fn is_enabled(&self) -> Result<bool, AutostartError> {
        self.store.is_enabled()
    }

    /// Makes the entry what the user asked for (the state of the menu's check
    /// box, not "the opposite of what is there now"). Turning it on always
    /// rewrites it, so the entry ends up pointing at this copy of the program.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), AutostartError> {
        if enabled {
            self.store.enable(&self.launch)
        } else {
            self.store.disable()
        }
    }
}

// ---------------------------------------------------------------------------
// Entry formats (pure, so every platform's text is testable everywhere)
// ---------------------------------------------------------------------------

/// The `Run` value: the quoted path, so a path with spaces stays one program.
pub fn windows_run_command(launch: &Launch) -> String {
    format!("\"{}\"", launch.exe())
}

/// The XDG autostart entry (Desktop Entry Specification 1.5).
///
/// The `Exec` argument is quoted, and inside the quotes `"`, `` ` ``, `$` and
/// `\` get a backslash; `%` is doubled so it is not a field code. The
/// specification then applies the general string escape on top, which doubles
/// every backslash again.
pub fn desktop_entry(launch: &Launch) -> String {
    let mut quoted = String::new();
    for ch in launch.exe().chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            other => quoted.push(other),
        }
    }
    let exec = format!("\"{}\"", quoted.replace('\\', "\\\\"));
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Lokma Game\n\
         Comment=Desktop virtual pet\n\
         Exec={exec}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// The macOS launch agent: run once at login, no restarts.
pub fn launch_agent_plist(launch: &Launch) -> String {
    let mut exe = String::new();
    for ch in launch.exe().chars() {
        match ch {
            '&' => exe.push_str("&amp;"),
            '<' => exe.push_str("&lt;"),
            '>' => exe.push_str("&gt;"),
            '"' => exe.push_str("&quot;"),
            '\'' => exe.push_str("&apos;"),
            other => exe.push(other),
        }
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LAUNCH_AGENT_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{exe}</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

// ---------------------------------------------------------------------------
// File-based store (macOS, Linux)
// ---------------------------------------------------------------------------

/// A login entry that is one text file.
#[derive(Debug, Clone)]
pub struct FileStore {
    path: PathBuf,
    render: fn(&Launch) -> String,
}

impl FileStore {
    /// An entry at `path`, written by `render`. The parent directory is created
    /// on demand.
    pub fn new(path: PathBuf, render: fn(&Launch) -> String) -> Self {
        Self { path, render }
    }

    /// The XDG autostart entry under `config_home` (`~/.config`).
    pub fn xdg_in(config_home: &Path) -> Self {
        Self::new(
            config_home.join("autostart").join(DESKTOP_ENTRY_FILE),
            desktop_entry,
        )
    }

    /// The launch agent under `home`.
    pub fn launch_agent_in(home: &Path) -> Self {
        Self::new(
            home.join("Library")
                .join("LaunchAgents")
                .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
            launch_agent_plist,
        )
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AutostartStore for FileStore {
    fn is_enabled(&self) -> Result<bool, AutostartError> {
        Ok(self.path.try_exists()?)
    }

    fn enable(&mut self, launch: &Launch) -> Result<(), AutostartError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| AutostartError::Unavailable("the entry has no directory".into()))?;
        fs::create_dir_all(parent)?;
        // Written next to the target and renamed over it, so a login never
        // sees half a file.
        let mut temp_name = self
            .path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        temp_name.push(".tmp");
        let temp = parent.join(temp_name);
        fs::write(&temp, (self.render)(launch))?;
        if let Err(err) = fs::rename(&temp, &self.path) {
            let _ = fs::remove_file(&temp);
            return Err(err.into());
        }
        Ok(())
    }

    fn disable(&mut self) -> Result<(), AutostartError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Windows registry store
// ---------------------------------------------------------------------------

/// The Windows registry as the login store needs it: the per-user `Run` value
/// and the "approved" flag next to it. Real registry access is
/// `SystemRegistry`; the tests use a fake.
pub trait LoginRegistry {
    /// Whether the `Run` value exists.
    fn run_exists(&self) -> Result<bool, AutostartError>;
    /// Writes the `Run` value, creating the `Run` key if it is missing.
    fn set_run(&mut self, command: &str) -> Result<(), AutostartError>;
    /// Deletes the `Run` value; a missing value is not an error.
    fn delete_run(&mut self) -> Result<(), AutostartError>;
    /// The raw `StartupApproved\Run` value, `None` when there is none.
    fn approval(&self) -> Result<Option<Vec<u8>>, AutostartError>;
    /// Deletes the `StartupApproved\Run` value; a missing value is not an error.
    fn delete_approval(&mut self) -> Result<(), AutostartError>;
}

/// Whether a `StartupApproved\Run` value says "disabled".
///
/// Windows 10 and 11 (Settings, Apps, Startup; Task Manager, Startup) switch an
/// entry off without touching its `Run` value: they write a binary value of
/// the same name under
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run`
/// whose first byte is even (`02`, `06`) for enabled and odd (`01`, `03`) for
/// disabled. The flag outlives the `Run` value, so a re-created entry stays off
/// until the flag is removed.
pub fn approval_disables(value: &[u8]) -> bool {
    value.first().is_some_and(|flags| flags & 1 == 1)
}

/// The Windows login entry: the `Run` value, honouring and clearing the
/// "approved" flag.
///
/// - enabled = the `Run` value exists and is not flagged as disabled,
/// - enabling writes the value and removes the flag (Windows then treats the
///   entry as approved), also when the user had switched it off in Settings,
/// - disabling deletes the value and the flag.
#[derive(Debug)]
pub struct RunKeyStore<R> {
    registry: R,
}

impl<R: LoginRegistry> RunKeyStore<R> {
    pub fn new(registry: R) -> Self {
        Self { registry }
    }
}

impl<R: LoginRegistry> AutostartStore for RunKeyStore<R> {
    fn is_enabled(&self) -> Result<bool, AutostartError> {
        if !self.registry.run_exists()? {
            return Ok(false);
        }
        Ok(!self
            .registry
            .approval()?
            .is_some_and(|value| approval_disables(&value)))
    }

    fn enable(&mut self, launch: &Launch) -> Result<(), AutostartError> {
        self.registry.set_run(&windows_run_command(launch))?;
        self.registry.delete_approval()
    }

    fn disable(&mut self) -> Result<(), AutostartError> {
        self.registry.delete_run()?;
        self.registry.delete_approval()
    }
}

#[cfg(windows)]
pub use registry::SystemRegistry;

#[cfg(windows)]
mod registry {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SAM_FLAGS, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };

    use super::{AutostartError, LoginRegistry, REGISTRY_VALUE_NAME};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED_KEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An open registry key, closed on drop.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful open or create call and
            // is closed exactly once, here.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// The real per-user registry. Writes to it are real: there is no test
    /// double for this type, the fake [`LoginRegistry`] covers the logic around
    /// it.
    #[derive(Debug, Clone)]
    pub struct SystemRegistry {
        value: Vec<u16>,
    }

    impl SystemRegistry {
        /// The `LokmaGame` value under the current user's `Run` and
        /// `StartupApproved\Run` keys.
        pub fn current_user() -> Self {
            Self {
                value: wide(REGISTRY_VALUE_NAME),
            }
        }

        /// Opens `subkey` of `HKEY_CURRENT_USER`, or `None` when it does not
        /// exist.
        fn open(subkey: &str, access: REG_SAM_FLAGS) -> Result<Option<Key>, AutostartError> {
            let subkey = wide(subkey);
            let mut key: HKEY = std::ptr::null_mut();
            // SAFETY: `subkey` is NUL-terminated and outlives the call; `key`
            // is a valid out pointer.
            let status =
                unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut key) };
            match status {
                ERROR_SUCCESS => Ok(Some(Key(key))),
                ERROR_FILE_NOT_FOUND => Ok(None),
                code => Err(AutostartError::Registry(code)),
            }
        }

        /// Opens `subkey`, creating it (and missing parents) when needed.
        fn open_or_create(subkey: &str, access: REG_SAM_FLAGS) -> Result<Key, AutostartError> {
            let subkey = wide(subkey);
            let mut key: HKEY = std::ptr::null_mut();
            // SAFETY: `subkey` is NUL-terminated and outlives the call; the
            // class, security attributes and disposition pointers may be null;
            // `key` is a valid out pointer.
            let status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    access,
                    std::ptr::null(),
                    &mut key,
                    std::ptr::null_mut(),
                )
            };
            match status {
                ERROR_SUCCESS => Ok(Key(key)),
                code => Err(AutostartError::Registry(code)),
            }
        }

        fn delete_value(&self, subkey: &str) -> Result<(), AutostartError> {
            let Some(key) = Self::open(subkey, KEY_SET_VALUE)? else {
                return Ok(());
            };
            // SAFETY: `value` is NUL-terminated and outlives the call.
            let status = unsafe { RegDeleteValueW(key.0, self.value.as_ptr()) };
            match status {
                ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
                code => Err(AutostartError::Registry(code)),
            }
        }

        /// The value's raw bytes, `None` when the key or the value is missing.
        fn read_value(&self, subkey: &str) -> Result<Option<Vec<u8>>, AutostartError> {
            let Some(key) = Self::open(subkey, KEY_QUERY_VALUE)? else {
                return Ok(None);
            };
            let mut size: u32 = 0;
            // SAFETY: `value` is NUL-terminated; a null data pointer asks only
            // for the size, which goes to `size`.
            let status = unsafe {
                RegQueryValueExW(
                    key.0,
                    self.value.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut size,
                )
            };
            match status {
                ERROR_SUCCESS => {}
                ERROR_FILE_NOT_FOUND => return Ok(None),
                code => return Err(AutostartError::Registry(code)),
            }
            let mut data = vec![0u8; size as usize];
            // SAFETY: `data` holds `size` bytes and `size` says so.
            let status = unsafe {
                RegQueryValueExW(
                    key.0,
                    self.value.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    data.as_mut_ptr(),
                    &mut size,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    data.truncate(size as usize);
                    Ok(Some(data))
                }
                // Gone between the two calls.
                ERROR_FILE_NOT_FOUND => Ok(None),
                code => Err(AutostartError::Registry(code)),
            }
        }
    }

    impl LoginRegistry for SystemRegistry {
        fn run_exists(&self) -> Result<bool, AutostartError> {
            Ok(self.read_value(RUN_KEY)?.is_some())
        }

        fn set_run(&mut self, command: &str) -> Result<(), AutostartError> {
            let key = Self::open_or_create(RUN_KEY, KEY_SET_VALUE)?;
            let data = wide(command);
            let bytes = u32::try_from(data.len() * 2)
                .map_err(|_| AutostartError::UnusablePath(command.into()))?;
            // SAFETY: `data` holds `bytes` bytes, NUL-terminated as `REG_SZ`
            // requires, and outlives the call.
            let status = unsafe {
                RegSetValueExW(
                    key.0,
                    self.value.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast::<u8>(),
                    bytes,
                )
            };
            match status {
                ERROR_SUCCESS => Ok(()),
                code => Err(AutostartError::Registry(code)),
            }
        }

        fn delete_run(&mut self) -> Result<(), AutostartError> {
            self.delete_value(RUN_KEY)
        }

        fn approval(&self) -> Result<Option<Vec<u8>>, AutostartError> {
            self.read_value(APPROVED_KEY)
        }

        fn delete_approval(&mut self) -> Result<(), AutostartError> {
            self.delete_value(APPROVED_KEY)
        }
    }
}

// ---------------------------------------------------------------------------
// This system's store
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn system_store() -> Result<Box<dyn AutostartStore>, AutostartError> {
    Ok(Box::new(RunKeyStore::new(SystemRegistry::current_user())))
}

#[cfg(target_os = "macos")]
fn system_store() -> Result<Box<dyn AutostartStore>, AutostartError> {
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| AutostartError::Unavailable("no home directory".into()))?;
    Ok(Box::new(FileStore::launch_agent_in(dirs.home_dir())))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn system_store() -> Result<Box<dyn AutostartStore>, AutostartError> {
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| AutostartError::Unavailable("no home directory".into()))?;
    Ok(Box::new(FileStore::xdg_in(dirs.config_dir())))
}

#[cfg(not(any(windows, unix)))]
fn system_store() -> Result<Box<dyn AutostartStore>, AutostartError> {
    Err(AutostartError::Unavailable(
        "this platform has no supported login-item mechanism".into(),
    ))
}
