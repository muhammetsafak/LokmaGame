//! Update check core (ADR-015): signed manifest, platform archive, versions.
//!
//! The app's only network access is the download of `SHA256SUMS.txt`, its
//! signature and, when the user asks for an update, the release archive;
//! nothing about the user or the pet is sent.
//!
//! * [`manifest`] — `SHA256SUMS.txt` parsing, the platform archive, versions.
//! * [`verify`] — SSHSIG (ed25519) signature and SHA-256 checks.
//! * [`transport`] — the `Transport` trait, the HTTPS client, the base URL
//!   policy.
//! * [`check`] — the check itself and the `--check-update` report.
//! * [`install`] — extracting the verified archive, swapping it in, cleaning
//!   up, handing over to the new binary; the `--update` mode builds on it.
//! * [`worker`] — the background thread and the [`UpdateHandle`] the UI uses.

pub mod check;
pub mod install;
pub mod manifest;
pub mod transport;
pub mod verify;
pub mod worker;

use std::ffi::OsString;

pub use check::{CheckError, CheckOutcome, Release};
pub use install::{InstallError, InstallTarget, Relaunch, SwapStrategy, hand_over};
pub use manifest::{Version, current_platform};
pub use transport::{BadBaseUrl, BaseUrl, HttpsTransport, Transport, TransportError};
pub use verify::{PublicKey, VerifyError};
pub use worker::{UpdateFailure, UpdateHandle, UpdateState, WorkerConfig};

/// Overrides [`DEFAULT_BASE_URL`] (a non-empty value). `https://` only, except
/// plain `http://` for `127.0.0.1` and `localhost`.
pub const ENV_UPDATE_URL: &str = "LOKMAGAME_UPDATE_URL";

/// Where the latest release's manifest and archives are served from.
pub const DEFAULT_BASE_URL: &str =
    "https://github.com/muhammetsafak/LokmaGame/releases/latest/download/";

/// The trusted keys in `ssh-keygen` allowed-signers format, chosen at build
/// time by `build.rs` (`packaging/update-allowed-signers`, or the file named by
/// `LOKMAGAME_UPDATE_PUBLIC_KEY_FILE`).
const EMBEDDED_ALLOWED_SIGNERS: &str =
    include_str!(concat!(env!("OUT_DIR"), "/update-allowed-signers"));

/// The embedded trusted keys. `build.rs` guarantees the file carries a key;
/// the parser is strict, so a damaged file yields an error rather than fewer
/// keys.
pub fn embedded_keys() -> Result<Vec<PublicKey>, VerifyError> {
    verify::parse_allowed_signers(EMBEDDED_ALLOWED_SIGNERS)
}

/// The base URL to check: the override when set and non-empty, else the
/// default. The result is validated.
pub fn base_url_from(env_override: Option<OsString>) -> Result<BaseUrl, BadBaseUrl> {
    match env_override.filter(|value| !value.is_empty()) {
        Some(value) => match value.to_str() {
            Some(text) => BaseUrl::parse(text),
            None => Err(BadBaseUrl(format!("{ENV_UPDATE_URL} is not valid UTF-8"))),
        },
        None => BaseUrl::parse(DEFAULT_BASE_URL),
    }
}

/// `--check-update`: one check against the real network, as a JSON report.
/// The flag is `true` when the check itself succeeded (up to date or a verified
/// update was found); `false` for any failure.
pub fn run_check_update() -> (serde_json::Value, bool) {
    let current = env!("CARGO_PKG_VERSION");
    // `key_id` stays in every report once the embedded keys were read, so a
    // script asking "which key is this build trusting" gets an answer even
    // when the URL or the platform is the problem.
    let failure = |key_id: Option<String>, code: &str, message: String| {
        (
            serde_json::json!({
                "current": current,
                "latest": null,
                "status": "error",
                "reason": { "code": code, "message": message },
                "update": { "key_id": key_id, "signed_by": null, "archive": null },
            }),
            false,
        )
    };

    let keys = match embedded_keys() {
        Ok(keys) => keys,
        Err(err) => return failure(None, "embedded_key_invalid", err.to_string()),
    };
    let key_id = keys.first().map(PublicKey::fingerprint);
    let base = match base_url_from(std::env::var_os(ENV_UPDATE_URL)) {
        Ok(base) => base,
        Err(err) => return failure(key_id, "bad_update_url", err.to_string()),
    };
    let Some(platform) = current_platform() else {
        return failure(
            key_id,
            "unsupported_platform",
            "no release archive exists for this platform".to_owned(),
        );
    };
    let transport = HttpsTransport::for_base(&base);
    let result = check::check(&transport, &base, &keys, current, platform);
    let ok = result.is_ok();
    (check::report(current, &keys, &result), ok)
}

/// `--update`: checks, verifies and installs a newer release over the running
/// program, as a JSON report. Opens no window and does not restart the app.
/// The flag is `true` when the run succeeded (the program was updated, or no
/// newer release exists).
///
/// The JSON is the `--check-update` report with `status: "updated"` for an
/// installed update and `update.installed` (`true` only then). An installation
/// that failed is `status: "error"` with the install error's `reason` (the
/// release it was about is still named in `latest` and `update.archive`).
pub fn run_update() -> (serde_json::Value, bool) {
    let current = env!("CARGO_PKG_VERSION");
    let failure = |key_id: Option<String>, code: &str, message: String| {
        (
            serde_json::json!({
                "current": current,
                "latest": null,
                "status": "error",
                "reason": { "code": code, "message": message },
                "update": { "key_id": key_id, "signed_by": null, "archive": null, "installed": false },
            }),
            false,
        )
    };
    let keys = match embedded_keys() {
        Ok(keys) => keys,
        Err(err) => return failure(None, "embedded_key_invalid", err.to_string()),
    };
    let key_id = keys.first().map(PublicKey::fingerprint);
    let base = match base_url_from(std::env::var_os(ENV_UPDATE_URL)) {
        Ok(base) => base,
        Err(err) => return failure(key_id, "bad_update_url", err.to_string()),
    };
    let Some(platform) = current_platform() else {
        return failure(
            key_id,
            "unsupported_platform",
            "no release archive exists for this platform".to_owned(),
        );
    };
    // Before anything is swapped: afterwards the running program's own path
    // is no longer reliable (see the `install` module docs).
    let target = match InstallTarget::for_running_executable() {
        Ok(target) => target,
        Err(err) => return failure(key_id, err.code(), err.to_string()),
    };
    let transport = HttpsTransport::for_base(&base);
    run_update_with(
        &transport,
        &base,
        &keys,
        current,
        platform,
        &target,
        SwapStrategy::native(),
    )
}

/// [`run_update`] with everything injected (tests use a fake transport and a
/// temporary "installed program").
pub fn run_update_with(
    transport: &dyn Transport,
    base: &BaseUrl,
    keys: &[PublicKey],
    current_version: &str,
    platform: &str,
    target: &InstallTarget,
    strategy: SwapStrategy,
) -> (serde_json::Value, bool) {
    let result = check::check(transport, base, keys, current_version, platform);
    let mut report = check::report(current_version, keys, &result);
    let mut installed = false;
    let mut ok = result.is_ok();
    if let Ok(CheckOutcome::Available(release)) = &result {
        match install::download_and_install(transport, release, platform, target, strategy) {
            Ok(()) => {
                installed = true;
                report["status"] = serde_json::json!("updated");
            }
            Err(err) => {
                ok = false;
                report["status"] = serde_json::json!("error");
                report["reason"] =
                    serde_json::json!({ "code": err.code(), "message": err.to_string() });
            }
        }
    }
    report["update"]["installed"] = serde_json::json!(installed);
    (report, ok)
}

/// Starts the updater thread for the window mode: the real backend, enabled as
/// the user's setting says. `Err` when this installation cannot update at all
/// (no archive for the platform, a bad `LOKMAGAME_UPDATE_URL`, an unusual
/// install location); the app then simply runs without an updater.
pub fn spawn_system_worker(enabled: bool) -> Result<UpdateHandle, UpdateFailure> {
    let backend = worker::ReleaseBackend::system()?;
    Ok(worker::spawn(WorkerConfig::new(enabled), Box::new(backend)))
}

/// Removes what an earlier update left next to the running program (the
/// previous version, an abandoned staging path). Local housekeeping: no
/// network, independent of the update setting; retried in the background when
/// the previous process still holds a file.
pub fn cleanup_after_update() {
    if let Ok(target) = InstallTarget::for_running_executable() {
        install::cleanup_leftovers_in_background(target);
    }
}
