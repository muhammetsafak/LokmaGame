//! Installing an update, the updater thread and the hand-over to the new binary.
//!
//! No test reaches the internet and none touches the real installed program:
//! the "installed program" is a file in a temporary directory, archives are
//! built in memory, and the transport is a fake. The hand-over tests start the
//! real `lokmagame` binary, but with a temporary data directory and without a
//! network URL it could use.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use pet_app::engine::{Runtime, RuntimeConfig};
use pet_app::instance_lock::InstanceLock;
use pet_app::paths::DataPaths;
use pet_app::settings::read_update_check_setting;
use pet_app::update::check::{CheckError, CheckOutcome, MANIFEST_NAME, Release, SIGNATURE_NAME};
use pet_app::update::install::{
    InstallError, InstallTarget, Relaunch, SwapStrategy, cleanup_leftovers, download_and_install,
    hand_over, stage,
};
use pet_app::update::manifest::Version;
use pet_app::update::transport::{BaseUrl, Transport, TransportError};
use pet_app::update::verify::{NAMESPACE, PublicKey, sha256_hex};
use pet_app::update::worker::{
    self, CommitGuard, ReleaseBackend, UpdateBackend, UpdateHandle, UpdateState, WorkerConfig,
};
use pet_app::update::{run_update_with, spawn_system_worker};
use pet_core::Rules;
use pet_sources::{IdleError, IdleKind, IdleSource};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use tempfile::TempDir;

const BASE: &str = "https://updates.example/lokmagame/";
const OLD: &[u8] = b"the old program";
const NEW: &[u8] = b"the new program, a different length";

// ---------------------------------------------------------------------------
// Fake transport
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct FakeTransport {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeTransport {
    fn serve(&self, name: &str, body: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(format!("{BASE}{name}"), body.to_vec());
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Transport for FakeTransport {
    fn get(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, TransportError> {
        self.requests.lock().unwrap().push(url.to_owned());
        let files = self.files.lock().unwrap();
        let body = files.get(url).ok_or(TransportError::Status(404))?;
        if body.len() as u64 > max_bytes {
            return Err(TransportError::TooLarge { limit: max_bytes });
        }
        Ok(body.clone())
    }
}

// ---------------------------------------------------------------------------
// Archives
// ---------------------------------------------------------------------------

enum Item {
    File(String, Vec<u8>),
    Dir(String),
    Symlink(String, String),
}

fn file(name: impl Into<String>, data: &[u8]) -> Item {
    Item::File(name.into(), data.to_vec())
}

fn dir(name: impl Into<String>) -> Item {
    Item::Dir(name.into())
}

fn symlink(name: impl Into<String>, target: impl Into<String>) -> Item {
    Item::Symlink(name.into(), target.into())
}

#[derive(Clone, Copy)]
enum Format {
    Zip,
    TarGz,
}

fn build(format: Format, items: &[Item]) -> Vec<u8> {
    match format {
        Format::Zip => build_zip(items),
        Format::TarGz => build_tar_gz(items),
    }
}

fn build_zip(items: &[Item]) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for item in items {
        match item {
            Item::File(name, data) => {
                writer.start_file(name.as_str(), options).unwrap();
                writer.write_all(data).unwrap();
            }
            Item::Dir(name) => writer.add_directory(name.as_str(), options).unwrap(),
            Item::Symlink(name, target) => writer
                .add_symlink(name.as_str(), target.as_str(), options)
                .unwrap(),
        }
    }
    writer.finish().unwrap().into_inner()
}

/// Writes the name straight into the tar header: the `tar` crate's own
/// `set_path` refuses `..`, and the point here is an archive that has it.
fn raw_header(name: &str, entry_type: tar::EntryType, size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    let field = &mut header.as_gnu_mut().unwrap().name;
    assert!(name.len() < field.len());
    field[..name.len()].copy_from_slice(name.as_bytes());
    header.set_entry_type(entry_type);
    header.set_size(size);
    header.set_mode(0o644);
    header
}

fn build_tar_gz(items: &[Item]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for item in items {
        match item {
            Item::File(name, data) => {
                let mut header = raw_header(name, tar::EntryType::Regular, data.len() as u64);
                header.set_cksum();
                builder.append(&header, data.as_slice()).unwrap();
            }
            Item::Dir(name) => {
                let mut header = raw_header(name, tar::EntryType::Directory, 0);
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            }
            Item::Symlink(name, target) => {
                let mut header = raw_header(name, tar::EntryType::Symlink, 0);
                header.set_link_name(target.as_str()).unwrap();
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            }
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

// ---------------------------------------------------------------------------
// A fake installation
// ---------------------------------------------------------------------------

struct Install {
    /// Keeps the directory alive.
    dir: TempDir,
    target: InstallTarget,
    transport: FakeTransport,
}

impl Install {
    /// A single "installed program" file with `OLD` as its content.
    fn binary(name: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, OLD).unwrap();
        Self {
            dir,
            target: InstallTarget::Binary(path),
            transport: FakeTransport::default(),
        }
    }

    /// A macOS-style bundle with an old inner binary.
    fn bundle() -> Self {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("LokmaGame.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS/lokmagame"), OLD).unwrap();
        fs::write(app.join("Contents/Info.plist"), b"old plist").unwrap();
        fs::write(app.join("Contents/OldOnly.txt"), b"gone after the swap").unwrap();
        Self {
            dir,
            target: InstallTarget::Bundle(app),
            transport: FakeTransport::default(),
        }
    }

    /// Serves `archive` under `name` and returns the matching release (the
    /// digest as the signed manifest would carry it).
    fn release(&self, name: &str, archive: &[u8]) -> Release {
        self.transport.serve(name, archive);
        Release {
            version: Version::parse("0.2.0").unwrap(),
            archive_name: name.to_owned(),
            archive_url: format!("{BASE}{name}"),
            sha256: sha256_hex(archive),
            signed_by: "SHA256:test".to_owned(),
        }
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn path(&self) -> &Path {
        self.target.path()
    }

    fn install(&self, release: &Release, platform: &str) -> Result<(), InstallError> {
        download_and_install(
            &self.transport,
            release,
            platform,
            &self.target,
            SwapStrategy::native(),
        )
    }

    /// The directory holds nothing but the untouched old program.
    fn assert_untouched(&self) {
        let file = self.path().file_name().unwrap().to_string_lossy();
        assert_eq!(self.names(), vec![file.into_owned()]);
        assert_eq!(fs::read(self.path()).unwrap(), OLD);
    }
}

fn windows_archive(version: &str, program: &[u8]) -> (String, Vec<u8>) {
    let top = format!("lokmagame-{version}-windows-x86_64");
    let entries = [
        dir(format!("{top}/")),
        file(format!("{top}/lokmagame.exe"), program),
        file(format!("{top}/README.md"), b"readme"),
        file(format!("{top}/LICENSE"), b"license"),
    ];
    (format!("{top}.zip"), build_zip(&entries))
}

fn linux_archive(version: &str, program: &[u8]) -> (String, Vec<u8>) {
    let top = format!("lokmagame-{version}-linux-x86_64");
    let entries = [
        file(format!("{top}/lokmagame"), program),
        file(format!("{top}/lokmagame.desktop"), b"[Desktop Entry]"),
        file(format!("{top}/README.md"), b"readme"),
    ];
    (format!("{top}.tar.gz"), build_tar_gz(&entries))
}

fn macos_archive(version: &str) -> (String, Vec<u8>) {
    let top = format!("lokmagame-{version}-macos-arm64");
    let entries = [
        dir(format!("{top}/")),
        dir(format!("{top}/LokmaGame.app/")),
        dir(format!("{top}/LokmaGame.app/Contents/")),
        file(
            format!("{top}/LokmaGame.app/Contents/Info.plist"),
            b"new plist",
        ),
        file(format!("{top}/LokmaGame.app/Contents/MacOS/lokmagame"), NEW),
        file(
            format!("{top}/LokmaGame.app/Contents/_CodeSignature/CodeResources"),
            b"new signature",
        ),
        file(format!("{top}/README.md"), b"readme"),
    ];
    (format!("{top}.zip"), build_zip(&entries))
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

#[test]
fn a_windows_zip_replaces_the_program_and_leaves_the_old_one_aside() {
    let install = Install::binary("lokmagame.exe");
    let (name, archive) = windows_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);

    download_and_install(
        &install.transport,
        &release,
        "windows-x86_64",
        &install.target,
        SwapStrategy::RenameAside,
    )
    .unwrap();

    assert_eq!(fs::read(install.path()).unwrap(), NEW);
    assert_eq!(
        fs::read(install.dir.path().join("lokmagame.exe.old")).unwrap(),
        OLD
    );
    // Nothing else: no staging file, only the release's `lokmagame.exe` was taken.
    assert_eq!(install.names(), ["lokmagame.exe", "lokmagame.exe.old"]);
    assert_eq!(install.transport.requests(), vec![release.archive_url]);
}

#[test]
fn a_linux_tar_gz_is_swapped_in_with_one_rename() {
    let install = Install::binary("lokmagame");
    let (name, archive) = linux_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);

    download_and_install(
        &install.transport,
        &release,
        "linux-x86_64",
        &install.target,
        SwapStrategy::ReplaceInPlace,
    )
    .unwrap();

    assert_eq!(fs::read(install.path()).unwrap(), NEW);
    assert_eq!(install.names(), ["lokmagame"]);
}

#[test]
fn a_macos_zip_swaps_the_whole_bundle() {
    let install = Install::bundle();
    let (name, archive) = macos_archive("0.2.0");
    let release = install.release(&name, &archive);

    install.install(&release, "macos-arm64").unwrap();

    let app = install.path();
    assert_eq!(fs::read(app.join("Contents/MacOS/lokmagame")).unwrap(), NEW);
    assert_eq!(
        fs::read(app.join("Contents/Info.plist")).unwrap(),
        b"new plist"
    );
    assert_eq!(
        fs::read(app.join("Contents/_CodeSignature/CodeResources")).unwrap(),
        b"new signature"
    );
    // The old bundle is gone as a whole, and README.md was not installed.
    assert!(!app.join("Contents/OldOnly.txt").exists());
    assert_eq!(install.names(), ["LokmaGame.app"]);
}

#[test]
fn an_archive_that_fails_verification_leaves_the_program_byte_for_byte() {
    for (platform, file) in [
        ("windows-x86_64", "lokmagame.exe"),
        ("linux-x86_64", "lokmagame"),
    ] {
        let install = Install::binary(file);
        let (name, archive) = if platform.starts_with("windows") {
            windows_archive("0.2.0", NEW)
        } else {
            linux_archive("0.2.0", NEW)
        };
        let mut release = install.release(&name, &archive);
        // The manifest promised another archive.
        release.sha256 = sha256_hex(b"something else");

        let err = install.install(&release, platform).unwrap_err();
        assert_eq!(err.code(), "hash_mismatch", "{err}");
        install.assert_untouched();
    }
}

#[test]
fn one_flipped_byte_in_the_archive_is_a_hash_mismatch() {
    let install = Install::binary("lokmagame.exe");
    let (name, mut archive) = windows_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);
    // Serve a copy that differs in one byte; the manifest digest is the original.
    let middle = archive.len() / 2;
    archive[middle] ^= 0x01;
    install.transport.serve(&name, &archive);

    let err = install.install(&release, "windows-x86_64").unwrap_err();
    assert_eq!(err.code(), "hash_mismatch");
    install.assert_untouched();
}

fn unsafe_archives() -> Vec<(&'static str, &'static str, Vec<Item>)> {
    // Every archive carries a valid program first (where the case allows), so
    // a rejection also proves that what was already staged is cleaned up.
    let top = "lokmagame-0.2.0-linux-x86_64";
    let program = || file(format!("{top}/lokmagame"), NEW);
    vec![
        (
            "parent directory",
            "unsafe_archive_entry",
            vec![program(), file(format!("{top}/../evil"), b"x")],
        ),
        (
            "escape at the start",
            "unsafe_archive_entry",
            vec![program(), file("../lokmagame", b"x")],
        ),
        (
            "backslash traversal",
            "unsafe_archive_entry",
            vec![program(), file(format!("{top}\\..\\..\\evil"), b"x")],
        ),
        (
            "absolute path",
            "unsafe_archive_entry",
            vec![program(), file("/etc/evil", b"x")],
        ),
        (
            "drive letter",
            "unsafe_archive_entry",
            vec![program(), file("C:/evil", b"x")],
        ),
        (
            "outside the release directory",
            "unexpected_archive_entry",
            vec![program(), file("other-dir/lokmagame", b"x")],
        ),
        (
            "the program is a symlink",
            "unsafe_archive_entry",
            vec![symlink(format!("{top}/lokmagame"), "/bin/sh")],
        ),
        (
            "the program is a directory",
            "unsafe_archive_entry",
            vec![dir(format!("{top}/lokmagame/"))],
        ),
        (
            "the program twice",
            "unsafe_archive_entry",
            vec![program(), file(format!("{top}/lokmagame"), b"second")],
        ),
        (
            "no program",
            "archive_incomplete",
            vec![file(format!("{top}/README.md"), b"readme")],
        ),
        (
            "an empty release directory",
            "archive_incomplete",
            vec![dir(format!("{top}/"))],
        ),
    ]
}

#[test]
fn unexpected_and_traversing_entries_are_rejected_and_nothing_changes() {
    for (label, code, items) in unsafe_archives() {
        for (format, extension) in [(Format::TarGz, "tar.gz"), (Format::Zip, "zip")] {
            // The zip writer itself refuses a name twice, so only tar can
            // carry that archive.
            if label == "the program twice" && extension == "zip" {
                continue;
            }
            let install = Install::binary("lokmagame");
            let name = format!("lokmagame-0.2.0-linux-x86_64.{extension}");
            let release = install.release(&name, &build(format, &items));

            let err = install.install(&release, "linux-x86_64").unwrap_err();
            assert_eq!(err.code(), code, "{label} ({extension}): {err}");
            install.assert_untouched();
        }
    }
}

#[test]
fn a_directory_entry_for_the_program_is_not_enough_in_a_bundle() {
    let install = Install::bundle();
    let top = "lokmagame-0.2.0-macos-arm64";
    let items = [file(
        format!("{top}/LokmaGame.app/Contents/Info.plist"),
        b"plist",
    )];
    let release = install.release(&format!("{top}.zip"), &build_zip(&items));

    let err = install.install(&release, "macos-arm64").unwrap_err();
    assert_eq!(err.code(), "archive_incomplete");
    // The old bundle is still there, complete, and no staging directory is.
    assert_eq!(install.names(), ["LokmaGame.app"]);
    assert_eq!(
        fs::read(install.path().join("Contents/MacOS/lokmagame")).unwrap(),
        OLD
    );
}

#[test]
fn bytes_that_are_not_an_archive_are_rejected() {
    for name in [
        "lokmagame-0.2.0-linux-x86_64.zip",
        "lokmagame-0.2.0-linux-x86_64.tar.gz",
    ] {
        let install = Install::binary("lokmagame");
        let release = install.release(name, b"this is not an archive at all");
        let err = install.install(&release, "linux-x86_64").unwrap_err();
        assert_eq!(err.code(), "archive_invalid", "{name}: {err}");
        install.assert_untouched();
    }
}

#[test]
fn an_unknown_archive_type_or_a_mismatched_target_is_refused_before_any_download() {
    let install = Install::binary("lokmagame");
    let release = install.release("lokmagame-0.2.0-linux-x86_64.7z", b"x");
    let err = install.install(&release, "linux-x86_64").unwrap_err();
    assert_eq!(err.code(), "unsupported_archive");

    // A bundle layout needs a bundle target.
    let (name, archive) = macos_archive("0.2.0");
    let release = install.release(&name, &archive);
    let err = install.install(&release, "macos-arm64").unwrap_err();
    assert_eq!(err.code(), "unsupported_install_location");

    assert!(install.transport.requests().is_empty());
    install.assert_untouched();
}

#[test]
fn an_unwritable_location_is_not_writable_and_nothing_is_downloaded() {
    let install = Install::binary("lokmagame.exe");
    let (name, archive) = windows_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);
    // A program whose folder does not exist cannot be replaced.
    let target = InstallTarget::Binary(install.dir.path().join("missing").join("lokmagame.exe"));

    let err = download_and_install(
        &install.transport,
        &release,
        "windows-x86_64",
        &target,
        SwapStrategy::native(),
    )
    .unwrap_err();

    assert!(err.is_not_writable(), "{err}");
    assert_eq!(err.code(), "not_writable");
    assert!(install.transport.requests().is_empty());
    assert!(!install.dir.path().join("missing").exists());
}

#[test]
fn a_download_that_fails_is_reported_and_changes_nothing() {
    let install = Install::binary("lokmagame");
    let (name, archive) = linux_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);
    install.transport.files.lock().unwrap().clear();

    let err = install.install(&release, "linux-x86_64").unwrap_err();
    assert_eq!(err.code(), "download_failed");
    install.assert_untouched();
}

#[test]
fn a_staged_update_changes_nothing_until_it_is_committed() {
    let install = Install::binary("lokmagame.exe");
    let (name, archive) = windows_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);

    let staged = stage(
        &install.transport,
        &release,
        "windows-x86_64",
        &install.target,
    )
    .unwrap();
    assert_eq!(fs::read(install.path()).unwrap(), OLD);
    assert_eq!(
        install.names(),
        ["lokmagame.exe".to_owned(), staging_name("lokmagame.exe")]
    );

    // Dropped without a commit (the app is closing): the staging file goes.
    drop(staged);
    install.assert_untouched();

    let staged = stage(
        &install.transport,
        &release,
        "windows-x86_64",
        &install.target,
    )
    .unwrap();
    staged.commit(SwapStrategy::RenameAside).unwrap();
    assert_eq!(fs::read(install.path()).unwrap(), NEW);
}

/// The staging name this process uses next to `file`.
fn staging_name(file: &str) -> String {
    format!("{file}.new-{}", std::process::id())
}

/// A staging file of some other process (the pid is not ours).
fn other_process_staging(file: &str) -> String {
    format!("{file}.new-{}", std::process::id().wrapping_add(1))
}

#[test]
fn two_installations_at_once_do_not_share_a_staging_path() {
    let install = Install::binary("lokmagame");
    // Another process (a terminal `--update`) is half way through writing its
    // own staging file.
    let theirs = install.dir.path().join(other_process_staging("lokmagame"));
    fs::write(&theirs, b"half written by the other process").unwrap();
    let (name, archive) = linux_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);

    download_and_install(
        &install.transport,
        &release,
        "linux-x86_64",
        &install.target,
        SwapStrategy::ReplaceInPlace,
    )
    .unwrap();

    // Ours was installed whole; theirs was neither deleted nor committed.
    assert_eq!(fs::read(install.path()).unwrap(), NEW);
    assert_eq!(
        fs::read(&theirs).unwrap(),
        b"half written by the other process"
    );
    // A start-up cleanup does not take it away either: it is too fresh to be
    // an abandoned one.
    cleanup_leftovers(&install.target);
    assert!(theirs.exists());
}

#[test]
fn a_swap_that_fails_puts_the_previous_program_back() {
    let install = Install::binary("lokmagame.exe");
    let (name, archive) = windows_archive("0.2.0", NEW);
    let release = install.release(&name, &archive);
    let staged = stage(
        &install.transport,
        &release,
        "windows-x86_64",
        &install.target,
    )
    .unwrap();
    // The staged file disappears (an antivirus quarantine, say) before the swap.
    fs::remove_file(install.dir.path().join(staging_name("lokmagame.exe"))).unwrap();

    let err = staged.commit(SwapStrategy::RenameAside).unwrap_err();

    assert_eq!(err.code(), "install_failed", "{err}");
    install.assert_untouched();
}

#[test]
fn a_failed_swap_that_cannot_be_undone_says_where_the_old_program_is() {
    let err = InstallError::RestoreFailed {
        action: "put the new program in place",
        aside: PathBuf::from("/opt/lokmagame.exe.old"),
        target: PathBuf::from("/opt/lokmagame.exe"),
        source: std::io::Error::other("first"),
        restore: std::io::Error::other("second"),
    };
    assert_eq!(err.code(), "restore_failed");
    let message = err.to_string();
    assert!(
        message.contains("first") && message.contains("second"),
        "{message}"
    );
    assert!(message.contains("lokmagame.exe.old"), "{message}");
    assert!(message.contains("by hand"), "{message}");
}

// ---------------------------------------------------------------------------
// Leftovers
// ---------------------------------------------------------------------------

#[test]
fn the_previous_version_and_an_abandoned_staging_file_are_cleaned_up() {
    let install = Install::binary("lokmagame.exe");
    let dir = install.dir.path();
    fs::write(dir.join("lokmagame.exe.old"), OLD).unwrap();
    // This process's own staging file from an earlier run of the same pid.
    fs::write(dir.join(staging_name("lokmagame.exe")), b"half").unwrap();
    // Another process's staging file, untouched for an hour: it died.
    let abandoned = dir.join(other_process_staging("lokmagame.exe"));
    fs::write(&abandoned, b"half").unwrap();
    let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&abandoned)
        .unwrap()
        .set_modified(an_hour_ago)
        .unwrap();
    // A fresh one of another process may be a live installation: kept.
    let fresh = dir.join(format!(
        "lokmagame.exe.new-{}",
        std::process::id().wrapping_add(2)
    ));
    fs::write(&fresh, b"in progress").unwrap();
    // A neighbour that merely looks similar is not ours.
    fs::write(dir.join("lokmagame.exe.bak"), b"user file").unwrap();

    let report = cleanup_leftovers(&install.target);

    assert_eq!(report.removed.len(), 3, "{report:?}");
    assert!(report.remaining.is_empty());
    let mut expected = vec![
        "lokmagame.exe".to_owned(),
        "lokmagame.exe.bak".to_owned(),
        fresh.file_name().unwrap().to_string_lossy().into_owned(),
    ];
    expected.sort();
    assert_eq!(install.names(), expected);
    assert_eq!(fs::read(install.path()).unwrap(), OLD);
}

#[test]
fn a_leftover_bundle_directory_is_cleaned_up_too() {
    let install = Install::bundle();
    let old = install.dir.path().join("LokmaGame.app.old");
    fs::create_dir_all(old.join("Contents/MacOS")).unwrap();
    fs::write(old.join("Contents/MacOS/lokmagame"), OLD).unwrap();

    let report = cleanup_leftovers(&install.target);
    assert_eq!(report.removed, [old]);
    assert_eq!(install.names(), ["LokmaGame.app"]);
}

#[test]
fn cleanup_with_nothing_to_clean_is_quiet() {
    let install = Install::binary("lokmagame");
    let report = cleanup_leftovers(&install.target);
    assert!(report.removed.is_empty() && report.remaining.is_empty());
    install.assert_untouched();
}

#[test]
fn a_bundle_target_is_found_from_the_inner_binary() {
    let exe = Path::new("/Applications/LokmaGame.app/Contents/MacOS/lokmagame");
    assert_eq!(
        InstallTarget::from_executable(exe, true).unwrap(),
        InstallTarget::Bundle(PathBuf::from("/Applications/LokmaGame.app"))
    );
    let err =
        InstallTarget::from_executable(Path::new("/usr/local/bin/lokmagame"), true).unwrap_err();
    assert_eq!(err.code(), "unsupported_install_location");
    assert_eq!(
        InstallTarget::from_executable(Path::new("/usr/local/bin/lokmagame"), false).unwrap(),
        InstallTarget::Binary(PathBuf::from("/usr/local/bin/lokmagame"))
    );
}

// ---------------------------------------------------------------------------
// Handing over: the old process lets go of the lock first
// ---------------------------------------------------------------------------

struct ChildEnv {
    /// Keeps the directory alive.
    dir: TempDir,
    paths: DataPaths,
}

impl ChildEnv {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let paths = DataPaths::new(dir.path().join("data"));
        paths.ensure_exists().unwrap();
        Self { dir, paths }
    }

    /// The real `lokmagame` with `args`, confined to this temporary data
    /// directory and with no update URL it could reach.
    fn relaunch(&self, args: &[&str]) -> Relaunch {
        let mut relaunch = Relaunch::new(env!("CARGO_BIN_EXE_lokmagame"))
            .env("LOKMAGAME_DATA_DIR", self.paths.dir())
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            .env("CODEX_HOME", self.dir.path().join("codex"))
            .env("LOKMAGAME_UPDATE_URL", "http://127.0.0.1:9/");
        for arg in args {
            relaunch = relaunch.arg(*arg);
        }
        relaunch
    }
}

fn wait_for_exit(mut child: Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the started process did not exit in time");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Holds the lock a little while after its drop begins, the way a runtime
/// that is still saving does. A process started *before* the drop has finished
/// finds the lock taken, however quickly it gets going.
struct SlowToRelease(Option<InstanceLock>);

impl Drop for SlowToRelease {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(1500));
        self.0.take();
    }
}

/// Starting the new process while the lock is held fails; handing over (lock
/// dropped first) succeeds. Both halves, so the test proves the order matters.
fn assert_lock_is_released_before_the_start(args: &[&str]) {
    let env = ChildEnv::new();
    let relaunch = env.relaunch(args);
    let lock = InstanceLock::acquire(&env.paths.lock_file()).unwrap();

    let blocked = wait_for_exit(relaunch.spawn().unwrap());
    assert!(
        !blocked.success(),
        "the started process took the lock while it was held"
    );

    let started = hand_over(SlowToRelease(Some(lock)), &relaunch).unwrap();
    let status = wait_for_exit(started);
    assert!(
        status.success(),
        "the started process did not exit cleanly after the hand-over: {status}"
    );
}

#[test]
fn the_new_process_gets_the_lock_when_the_old_one_hands_over() {
    assert_lock_is_released_before_the_start(&["--diagnose"]);
}

/// A hidden window needs a display; it also breaks the "tests open no window"
/// rule, so it is skipped on CI and on a Linux box without a display.
fn window_test_skip_reason() -> Option<&'static str> {
    if std::env::var_os("CI").is_some() {
        return Some("CI is set");
    }
    if cfg!(target_os = "linux")
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
    {
        return Some("no display");
    }
    None
}

#[test]
fn the_hidden_window_process_gets_the_lock_when_the_old_one_hands_over() {
    if let Some(reason) = window_test_skip_reason() {
        eprintln!("skipped: {reason}");
        return;
    }
    assert_lock_is_released_before_the_start(&["--start-hidden", "--exit-after", "1"]);
}

struct StillIdle;

impl IdleSource for StillIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::Win32
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        Ok(Duration::ZERO)
    }
}

#[test]
fn handing_over_a_runtime_saves_the_game_and_stops_the_updater_first() {
    let env = ChildEnv::new();
    let mut runtime = Runtime::start(
        &env.paths,
        Rules::default(),
        Box::new(StillIdle),
        vec![],
        RuntimeConfig::default(),
    )
    .unwrap();
    let backend = FnBackend::new(|| Ok(up_to_date()), |_| Ok(()));
    runtime.attach_updater(worker::spawn(WorkerConfig::new(false), Box::new(backend)));
    assert!(runtime.updater().is_some());

    let relaunch = env.relaunch(&["--diagnose"]);
    // While the runtime lives the new process is turned away ...
    assert!(!wait_for_exit(relaunch.spawn().unwrap()).success());
    // ... and right after the hand-over it gets in.
    let started = hand_over(runtime, &relaunch).unwrap();
    assert!(wait_for_exit(started).success());
    assert!(env.paths.pet_file().exists(), "the runtime did not save");
}

// ---------------------------------------------------------------------------
// The updater thread
// ---------------------------------------------------------------------------

fn up_to_date() -> CheckOutcome {
    CheckOutcome::UpToDate {
        latest: Version::parse("0.1.1").unwrap(),
        signed_by: "SHA256:test".to_owned(),
    }
}

fn available(version: &str) -> CheckOutcome {
    CheckOutcome::Available(Release {
        version: Version::parse(version).unwrap(),
        archive_name: format!("lokmagame-{version}-windows-x86_64.zip"),
        archive_url: format!("{BASE}lokmagame-{version}-windows-x86_64.zip"),
        sha256: sha256_hex(b"archive"),
        signed_by: "SHA256:test".to_owned(),
    })
}

type CheckFn = Box<dyn FnMut() -> Result<CheckOutcome, CheckError> + Send>;
type InstallFn = Box<dyn FnMut(&Release, &CommitGuard<'_>) -> Result<(), InstallError> + Send>;

/// A backend whose answers are closures.
struct FnBackend {
    check: CheckFn,
    install: InstallFn,
}

impl FnBackend {
    fn new(
        check: impl FnMut() -> Result<CheckOutcome, CheckError> + Send + 'static,
        mut install: impl FnMut(&Release) -> Result<(), InstallError> + Send + 'static,
    ) -> Self {
        // `install` is handed the release the check offers (always 0.2.0 here).
        let release = match available("0.2.0") {
            CheckOutcome::Available(release) => release,
            _ => unreachable!(),
        };
        Self {
            check: Box::new(check),
            install: Box::new(move |_, _| install(&release)),
        }
    }

    fn guarded(
        check: impl FnMut() -> Result<CheckOutcome, CheckError> + Send + 'static,
        mut install: impl FnMut(&CommitGuard<'_>) -> Result<(), InstallError> + Send + 'static,
    ) -> Self {
        Self {
            check: Box::new(check),
            install: Box::new(move |_, guard| install(guard)),
        }
    }
}

impl UpdateBackend for FnBackend {
    fn check(&mut self) -> Result<CheckOutcome, CheckError> {
        (self.check)()
    }

    fn install(&mut self, release: &Release, guard: &CommitGuard<'_>) -> Result<(), InstallError> {
        (self.install)(release, guard)
    }
}

fn timing(enabled: bool, first_delay_ms: u64, interval_ms: u64) -> WorkerConfig {
    WorkerConfig {
        enabled,
        first_delay: Duration::from_millis(first_delay_ms),
        interval: Duration::from_millis(interval_ms),
    }
}

const HOUR_MS: u64 = 60 * 60 * 1000;

fn wait_for_state(handle: &UpdateHandle, expected: UpdateState) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = handle.state();
        if state == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected:?}, the state is {state:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn counter() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::SeqCst)
}

#[test]
fn the_worker_goes_idle_checking_available() {
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (proceed, proceed_rx) = mpsc::channel::<()>();
    let backend = FnBackend::new(
        move || {
            entered_tx.send(()).unwrap();
            proceed_rx.recv().unwrap();
            Ok(available("0.2.0"))
        },
        |_| Ok(()),
    );
    let handle = worker::spawn(timing(true, 200, HOUR_MS), Box::new(backend));
    let repaints = counter();
    {
        let repaints = Arc::clone(&repaints);
        handle.set_repaint_hook(move || {
            repaints.fetch_add(1, Ordering::SeqCst);
        });
    }

    assert_eq!(handle.state(), UpdateState::Idle);
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(handle.state(), UpdateState::Checking);
    proceed.send(()).unwrap();
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    // One repaint per state change: Checking, Available.
    assert_eq!(count(&repaints), 2);
}

#[test]
fn a_current_version_is_up_to_date_and_a_failure_is_reported() {
    let checks = counter();
    let backend = {
        let checks = Arc::clone(&checks);
        FnBackend::new(
            move || {
                if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(up_to_date())
                } else {
                    Err(CheckError::Download {
                        file: MANIFEST_NAME,
                        source: TransportError::Status(503),
                    })
                }
            },
            |_| Ok(()),
        )
    };
    let handle = worker::spawn(timing(true, 10, HOUR_MS), Box::new(backend));
    wait_for_state(&handle, UpdateState::UpToDate);

    handle.check_now();
    let deadline = Instant::now() + Duration::from_secs(10);
    let failure = loop {
        if let UpdateState::Failed { reason } = handle.state() {
            break reason;
        }
        assert!(Instant::now() < deadline, "no failure was reported");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(failure.code, "download_failed");
    assert!(failure.message.contains("503"));
}

#[test]
fn an_older_release_is_never_offered() {
    let backend = FnBackend::new(
        || {
            Ok(CheckOutcome::OlderThanCurrent {
                latest: Version::parse("0.0.9").unwrap(),
                signed_by: "SHA256:test".to_owned(),
            })
        },
        |_| Ok(()),
    );
    let handle = worker::spawn(timing(true, 10, HOUR_MS), Box::new(backend));
    wait_for_state(&handle, UpdateState::UpToDate);
}

#[test]
fn a_damaged_or_newer_settings_file_means_no_request_is_ever_made() {
    // The startup wiring of `main.rs`: the worker is spawned with what the
    // real settings reader allows. The user had switched checks off; the file
    // is then damaged (or written by a newer version). No request may follow.
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::new(dir.path());
    for content in [
        &b"{ not json"[..],
        b"",
        br#"{"schema_version": 1, "update_check_enabled": "off"}"#,
        br#"{"schema_version": 99, "update_check_enabled": false}"#,
    ] {
        fs::write(paths.settings_file(), content).unwrap();
        let setting = read_update_check_setting(&paths);
        assert!(!setting.allows_checks(), "{setting:?}");

        let checks = counter();
        let backend = {
            let checks = Arc::clone(&checks);
            FnBackend::new(
                move || {
                    checks.fetch_add(1, Ordering::SeqCst);
                    Ok(available("0.2.0"))
                },
                |_| Ok(()),
            )
        };
        let handle = worker::spawn(timing(setting.allows_checks(), 5, 20), Box::new(backend));
        assert_eq!(handle.state(), UpdateState::Disabled);
        handle.check_now();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count(&checks), 0, "a request was made: {setting:?}");
        assert_eq!(handle.state(), UpdateState::Disabled);
    }
}

#[test]
fn with_the_setting_off_no_request_is_ever_made() {
    let checks = counter();
    let installs = counter();
    let backend = {
        let (checks, installs) = (Arc::clone(&checks), Arc::clone(&installs));
        FnBackend::new(
            move || {
                checks.fetch_add(1, Ordering::SeqCst);
                Ok(available("0.2.0"))
            },
            move |_| {
                installs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
    };
    // The first-check delay is tiny: any request would come within ms.
    let handle = worker::spawn(timing(false, 5, 20), Box::new(backend));
    assert_eq!(handle.state(), UpdateState::Disabled);

    handle.check_now();
    handle.install();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(count(&checks), 0, "a check ran while the setting was off");
    assert_eq!(count(&installs), 0);
    assert_eq!(handle.state(), UpdateState::Disabled);

    // Turned on: it becomes Idle and checks.
    handle.set_enabled(true);
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    assert!(count(&checks) >= 1);

    // Turned off again: Disabled, and the count stops.
    handle.set_enabled(false);
    wait_for_state(&handle, UpdateState::Disabled);
    let frozen = count(&checks);
    handle.check_now();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(count(&checks), frozen);
    assert_eq!(count(&installs), 0);
}

#[test]
fn an_update_that_is_already_known_is_not_looked_for_again() {
    let checks = counter();
    let backend = {
        let checks = Arc::clone(&checks);
        FnBackend::new(
            move || {
                checks.fetch_add(1, Ordering::SeqCst);
                Ok(available("0.2.0"))
            },
            |_| Ok(()),
        )
    };
    let handle = worker::spawn(timing(true, 5, 30), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(count(&checks), 1);
}

#[test]
fn nothing_is_installed_unless_the_user_asks() {
    let installs = counter();
    let backend = {
        let installs = Arc::clone(&installs);
        FnBackend::new(
            || Ok(available("0.2.0")),
            move |_| {
                installs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(count(&installs), 0);

    handle.install();
    wait_for_state(&handle, UpdateState::ReadyToRestart);
    assert_eq!(count(&installs), 1);

    // Nothing moves a finished installation: not a check, not another install,
    // not switching the setting off.
    handle.check_now();
    handle.install();
    handle.set_enabled(false);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(handle.state(), UpdateState::ReadyToRestart);
    assert_eq!(count(&installs), 1);
}

#[test]
fn a_download_failure_forgets_the_stale_release_and_looks_again() {
    // 0.2.0 is found; then 0.3.0 is published, so the 0.2.0 archive URL (under
    // `latest/download/`) is a 404. Retrying the stale release cannot work.
    let checks = counter();
    let installed = Arc::new(Mutex::new(Vec::<String>::new()));
    let backend = FnBackend {
        check: {
            let checks = Arc::clone(&checks);
            Box::new(move || {
                Ok(if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                    available("0.2.0")
                } else {
                    available("0.3.0")
                })
            })
        },
        install: {
            let installed = Arc::clone(&installed);
            Box::new(move |release, _| {
                installed.lock().unwrap().push(release.version.to_string());
                if release.version.to_string() == "0.2.0" {
                    Err(InstallError::Download(TransportError::Status(404)))
                } else {
                    Ok(())
                }
            })
        },
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );

    handle.install();
    // The stale release is replaced by what the page offers now.
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.3.0".to_owned(),
        },
    );
    assert_eq!(count(&checks), 2);

    // The next click installs the new one, not the old one again.
    handle.install();
    wait_for_state(&handle, UpdateState::ReadyToRestart);
    assert_eq!(*installed.lock().unwrap(), ["0.2.0", "0.3.0"]);
}

#[test]
fn install_does_nothing_before_a_release_is_known() {
    let installs = counter();
    let backend = {
        let installs = Arc::clone(&installs);
        FnBackend::new(
            || Ok(up_to_date()),
            move |_| {
                installs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(&handle, UpdateState::UpToDate);
    handle.install();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(count(&installs), 0);
    assert_eq!(handle.state(), UpdateState::UpToDate);
}

#[test]
fn downloading_is_visible_and_a_failed_installation_can_be_retried() {
    let attempts = counter();
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (proceed, proceed_rx) = mpsc::channel::<()>();
    let backend = {
        let attempts = Arc::clone(&attempts);
        FnBackend::new(
            || Ok(available("0.2.0")),
            move |_| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered_tx.send(()).unwrap();
                    proceed_rx.recv().unwrap();
                    Err(InstallError::NotWritable {
                        dir: PathBuf::from("/opt/lokmagame"),
                        source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                    })
                } else {
                    Ok(())
                }
            },
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );

    handle.install();
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(handle.state(), UpdateState::Downloading);
    proceed.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let reason = loop {
        if let UpdateState::Failed { reason } = handle.state() {
            break reason;
        }
        assert!(Instant::now() < deadline, "the failure was not reported");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(reason.is_not_writable());
    assert_eq!(reason.code, "not_writable");

    handle.install();
    wait_for_state(&handle, UpdateState::ReadyToRestart);
    assert_eq!(count(&attempts), 2);
}

#[test]
fn a_panicking_backend_is_a_failure_not_a_dead_thread() {
    let checks = counter();
    let backend = {
        let checks = Arc::clone(&checks);
        FnBackend::new(
            move || {
                if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("boom");
                }
                Ok(up_to_date())
            },
            |_| Ok(()),
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(handle.state(), UpdateState::Failed { .. }) {
        assert!(Instant::now() < deadline, "the panic was not reported");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.check_now();
    wait_for_state(&handle, UpdateState::UpToDate);
}

#[test]
fn dropping_the_handle_stops_the_thread_promptly() {
    let handle = worker::spawn(
        timing(true, HOUR_MS, HOUR_MS),
        Box::new(FnBackend::new(|| Ok(up_to_date()), |_| Ok(()))),
    );
    let started = Instant::now();
    drop(handle);
    assert!(started.elapsed() < Duration::from_millis(900));
}

#[test]
fn a_swap_in_progress_is_waited_for_and_a_new_one_never_starts() {
    // Closing while the swap runs: the drop waits for it.
    let committed = Arc::new(AtomicBool::new(false));
    let (swapping_tx, swapping) = mpsc::channel::<()>();
    let backend = {
        let committed = Arc::clone(&committed);
        FnBackend::guarded(
            || Ok(available("0.2.0")),
            move |guard| {
                guard
                    .run(|| {
                        swapping_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(300));
                        committed.store(true, Ordering::SeqCst);
                    })
                    .ok_or(InstallError::Cancelled)
            },
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    handle.install();
    swapping.recv_timeout(Duration::from_secs(10)).unwrap();
    drop(handle);
    assert!(
        committed.load(Ordering::SeqCst),
        "the handle was dropped in the middle of the swap"
    );

    // Closing before the swap: it is not started at all.
    let committed = Arc::new(AtomicBool::new(false));
    let (staged_tx, staged) = mpsc::channel::<()>();
    let (go, go_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
    let backend = {
        let committed = Arc::clone(&committed);
        FnBackend::guarded(
            || Ok(available("0.2.0")),
            move |guard| {
                staged_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                guard
                    .run(|| committed.store(true, Ordering::SeqCst))
                    .ok_or(InstallError::Cancelled)
            },
        )
    };
    let handle = worker::spawn(timing(true, 5, HOUR_MS), Box::new(backend));
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    handle.install();
    staged.recv_timeout(Duration::from_secs(10)).unwrap();
    // The drop gives up waiting for the "download" after its grace period ...
    drop(handle);
    // ... and when the download finishes late, the swap is refused.
    go.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !committed.load(Ordering::SeqCst),
        "a swap started after the app began closing"
    );
}

// ---------------------------------------------------------------------------
// The real backend end to end: signed manifest, archive, swap
// ---------------------------------------------------------------------------

struct Signer {
    pair: Ed25519KeyPair,
}

fn put(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&u32::try_from(value.len()).unwrap().to_be_bytes());
    out.extend_from_slice(value);
}

impl Signer {
    fn new() -> Self {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Self {
            pair: Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap(),
        }
    }

    fn public_key(&self) -> PublicKey {
        PublicKey::from_bytes(self.pair.public_key().as_ref().try_into().unwrap())
    }

    /// An armored SSHSIG over `message`, the way `ssh-keygen -Y sign` writes it.
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let mut key_blob = Vec::new();
        put(&mut key_blob, b"ssh-ed25519");
        put(&mut key_blob, self.pair.public_key().as_ref());

        let digest = ring::digest::digest(&ring::digest::SHA512, message);
        let mut signed = b"SSHSIG".to_vec();
        put(&mut signed, NAMESPACE.as_bytes());
        put(&mut signed, b"");
        put(&mut signed, b"sha512");
        put(&mut signed, digest.as_ref());
        let signature = self.pair.sign(&signed);

        let mut signature_blob = Vec::new();
        put(&mut signature_blob, b"ssh-ed25519");
        put(&mut signature_blob, signature.as_ref());

        let mut raw = b"SSHSIG".to_vec();
        raw.extend_from_slice(&1_u32.to_be_bytes());
        put(&mut raw, &key_blob);
        put(&mut raw, NAMESPACE.as_bytes());
        put(&mut raw, b"");
        put(&mut raw, b"sha512");
        put(&mut raw, &signature_blob);

        let encoded = STANDARD.encode(raw);
        let mut text = String::from("-----BEGIN SSH SIGNATURE-----\n");
        for chunk in encoded.as_bytes().chunks(70) {
            text.push_str(std::str::from_utf8(chunk).unwrap());
            text.push('\n');
        }
        text.push_str("-----END SSH SIGNATURE-----\n");
        text.into_bytes()
    }
}

/// A release page serving `archive` for `version`, signed by a fresh key.
/// `manifest_digest` is what the signed manifest claims (normally the
/// archive's own digest).
fn serve_release(
    transport: &FakeTransport,
    signer: &Signer,
    version: &str,
    archive: &[u8],
    manifest_digest: &str,
) {
    let name = format!("lokmagame-{version}-windows-x86_64.zip");
    let manifest = format!("{manifest_digest}  {name}\n");
    transport.serve(MANIFEST_NAME, manifest.as_bytes());
    transport.serve(SIGNATURE_NAME, &signer.sign(manifest.as_bytes()));
    transport.serve(&name, archive);
}

fn backend_for(install: &Install, signer: &Signer, current: &str) -> Box<dyn UpdateBackend> {
    Box::new(ReleaseBackend::new(
        Box::new(install.transport.clone()),
        BaseUrl::parse(BASE).unwrap(),
        vec![signer.public_key()],
        current,
        "windows-x86_64",
        install.target.clone(),
        SwapStrategy::RenameAside,
    ))
}

#[test]
fn the_real_backend_checks_downloads_verifies_and_swaps() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, archive) = windows_archive("0.2.0", NEW);
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &archive,
        &sha256_hex(&archive),
    );

    let handle = worker::spawn(
        timing(true, 5, HOUR_MS),
        backend_for(&install, &signer, "0.1.1"),
    );
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    // The check downloaded the manifest and the signature, not the archive.
    assert_eq!(install.transport.requests().len(), 2);
    assert_eq!(fs::read(install.path()).unwrap(), OLD);

    handle.install();
    wait_for_state(&handle, UpdateState::ReadyToRestart);
    assert_eq!(fs::read(install.path()).unwrap(), NEW);
    assert_eq!(install.names(), ["lokmagame.exe", "lokmagame.exe.old"]);

    let plan = handle.relaunch_plan().expect("a restart plan");
    assert_eq!(plan.program(), install.path());
}

#[test]
fn the_real_backend_refuses_an_archive_that_does_not_match_the_signed_digest() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, genuine) = windows_archive("0.2.0", NEW);
    let (_, swapped) = windows_archive("0.2.0", b"malicious program");
    // Signed manifest for the genuine archive; the server serves another.
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &swapped,
        &sha256_hex(&genuine),
    );

    let handle = worker::spawn(
        timing(true, 5, HOUR_MS),
        backend_for(&install, &signer, "0.1.1"),
    );
    wait_for_state(
        &handle,
        UpdateState::Available {
            version: "0.2.0".to_owned(),
        },
    );
    handle.install();
    let deadline = Instant::now() + Duration::from_secs(10);
    let reason = loop {
        if let UpdateState::Failed { reason } = handle.state() {
            break reason;
        }
        assert!(Instant::now() < deadline, "the mismatch was not reported");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(reason.code, "hash_mismatch");
    install.assert_untouched();
}

// ---------------------------------------------------------------------------
// --update
// ---------------------------------------------------------------------------

fn run_update(install: &Install, signer: &Signer, current: &str) -> (Value, bool) {
    run_update_with(
        &install.transport,
        &BaseUrl::parse(BASE).unwrap(),
        &[signer.public_key()],
        current,
        "windows-x86_64",
        &install.target,
        SwapStrategy::RenameAside,
    )
}

#[test]
fn update_installs_a_newer_release_and_reports_it() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, archive) = windows_archive("0.2.0", NEW);
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &archive,
        &sha256_hex(&archive),
    );

    let (report, ok) = run_update(&install, &signer, "0.1.1");

    assert!(ok, "{report}");
    assert_eq!(report["status"], "updated");
    assert_eq!(report["current"], "0.1.1");
    assert_eq!(report["latest"], "0.2.0");
    assert_eq!(report["reason"], Value::Null);
    assert_eq!(report["update"]["installed"], true);
    assert_eq!(
        report["update"]["archive"],
        "lokmagame-0.2.0-windows-x86_64.zip"
    );
    assert!(
        report["update"]["signed_by"]
            .as_str()
            .unwrap()
            .starts_with("SHA256:")
    );
    assert_eq!(fs::read(install.path()).unwrap(), NEW);

    // The next start removes the previous version.
    assert_eq!(cleanup_leftovers(&install.target).removed.len(), 1);
    assert_eq!(install.names(), ["lokmagame.exe"]);
}

#[test]
fn update_with_nothing_newer_installs_nothing() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, archive) = windows_archive("0.1.1", NEW);
    serve_release(
        &install.transport,
        &signer,
        "0.1.1",
        &archive,
        &sha256_hex(&archive),
    );

    let (report, ok) = run_update(&install, &signer, "0.1.1");

    assert!(ok);
    assert_eq!(report["status"], "up_to_date");
    assert_eq!(report["update"]["installed"], false);
    install.assert_untouched();
    // Only the manifest and the signature were fetched.
    assert_eq!(install.transport.requests().len(), 2);
}

#[test]
fn update_with_a_hash_mismatch_fails_and_leaves_the_program_alone() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, genuine) = windows_archive("0.2.0", NEW);
    let mut tampered = genuine.clone();
    let middle = tampered.len() / 2;
    tampered[middle] ^= 0x01;
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &tampered,
        &sha256_hex(&genuine),
    );

    let (report, ok) = run_update(&install, &signer, "0.1.1");

    assert!(!ok);
    assert_eq!(report["status"], "error");
    assert_eq!(report["reason"]["code"], "hash_mismatch");
    assert_eq!(report["latest"], "0.2.0");
    assert_eq!(report["update"]["installed"], false);
    install.assert_untouched();
}

#[test]
fn update_without_a_valid_signature_never_downloads_the_archive() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, archive) = windows_archive("0.2.0", NEW);
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &archive,
        &sha256_hex(&archive),
    );
    // The signature file is somebody else's.
    let other = Signer::new();
    let manifest = format!(
        "{}  lokmagame-0.2.0-windows-x86_64.zip\n",
        sha256_hex(&archive)
    );
    install
        .transport
        .serve(SIGNATURE_NAME, &other.sign(manifest.as_bytes()));

    let (report, ok) = run_update(&install, &signer, "0.1.1");

    assert!(!ok);
    assert_eq!(report["status"], "error");
    assert_eq!(report["reason"]["code"], "signature_invalid");
    assert_eq!(report["update"]["installed"], false);
    install.assert_untouched();
    assert!(
        install
            .transport
            .requests()
            .iter()
            .all(|url| !url.ends_with(".zip")),
        "the archive was downloaded without a valid signature"
    );
}

#[test]
fn update_in_an_unwritable_location_reports_not_writable() {
    let install = Install::binary("lokmagame.exe");
    let signer = Signer::new();
    let (_, archive) = windows_archive("0.2.0", NEW);
    serve_release(
        &install.transport,
        &signer,
        "0.2.0",
        &archive,
        &sha256_hex(&archive),
    );
    let target = InstallTarget::Binary(install.dir.path().join("missing").join("lokmagame.exe"));

    let (report, ok) = run_update_with(
        &install.transport,
        &BaseUrl::parse(BASE).unwrap(),
        &[signer.public_key()],
        "0.1.1",
        "windows-x86_64",
        &target,
        SwapStrategy::native(),
    );

    assert!(!ok);
    assert_eq!(report["status"], "error");
    assert_eq!(report["reason"]["code"], "not_writable");
    assert_eq!(report["update"]["installed"], false);
    // The archive itself was never requested.
    assert!(
        install
            .transport
            .requests()
            .iter()
            .all(|url| !url.ends_with(".zip"))
    );
}

// ---------------------------------------------------------------------------
// The real binary
// ---------------------------------------------------------------------------

fn run_lokmagame(env: &ChildEnv, args: &[&str]) -> (bool, String) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_lokmagame"));
    command
        .args(args)
        .env("LOKMAGAME_DATA_DIR", env.paths.dir())
        .env("CLAUDE_CONFIG_DIR", env.dir.path().join("claude"))
        .env("CODEX_HOME", env.dir.path().join("codex"))
        // Nothing listens here: if the binary tried the network, it fails fast.
        .env("LOKMAGAME_UPDATE_URL", "http://127.0.0.1:9/");
    let output = command.output().unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn the_binary_update_flag_fails_cleanly_when_the_server_is_unreachable() {
    let env = ChildEnv::new();
    let (ok, stdout) = run_lokmagame(&env, &["--update"]);
    assert!(!ok);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["status"], "error");
    // On macOS the test binary is not inside a .app bundle: refused up front.
    let expected = if cfg!(target_os = "macos") {
        "unsupported_install_location"
    } else {
        "download_failed"
    };
    assert_eq!(report["reason"]["code"], expected);
    assert_eq!(report["update"]["installed"], false);
}

#[test]
fn the_binary_update_flag_rejects_plain_http_to_a_remote_host() {
    let env = ChildEnv::new();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_lokmagame"));
    command
        .arg("--update")
        .env("LOKMAGAME_DATA_DIR", env.paths.dir())
        .env("LOKMAGAME_UPDATE_URL", "http://example.com/");
    let output = command.output().unwrap();
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["reason"]["code"], "bad_update_url");
    // Even this early failure names the key the build trusts.
    assert!(report["update"]["key_id"].is_string());
}

#[test]
fn spawn_system_worker_starts_disabled_without_any_request() {
    // The real backend (real transport) with the setting off: Disabled, and
    // the thread stops with the handle. No URL is reachable from here anyway.
    if cfg!(target_os = "macos") {
        // The test binary is not inside a .app bundle, so there is nothing to
        // update there (the documented `unsupported_install_location`).
        assert!(spawn_system_worker(false).is_err());
        return;
    }
    let handle = spawn_system_worker(false).expect("this build can update");
    assert_eq!(handle.state(), UpdateState::Disabled);
    handle.check_now();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(handle.state(), UpdateState::Disabled);
    assert!(handle.relaunch_plan().is_some());
}
