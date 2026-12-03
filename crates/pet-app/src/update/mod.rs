//! Update check core (ADR-015): signed manifest, platform archive, versions.
//!
//! This module only *finds out* whether a newer release exists. Installing it
//! and the UI come later. The app's only network access is the download of
//! `SHA256SUMS.txt` and its signature from the release page; nothing about the
//! user or the pet is sent.
//!
//! * [`manifest`] — `SHA256SUMS.txt` parsing, the platform archive, versions.
//! * [`verify`] — SSHSIG (ed25519) signature and SHA-256 checks.
//! * [`transport`] — the `Transport` trait, the HTTPS client, the base URL
//!   policy.
//! * [`check`] — the check itself and the `--check-update` report.

pub mod check;
pub mod manifest;
pub mod transport;
pub mod verify;

use std::ffi::OsString;

pub use check::{CheckError, CheckOutcome, Release};
pub use manifest::{Version, current_platform};
pub use transport::{BadBaseUrl, BaseUrl, HttpsTransport, Transport, TransportError};
pub use verify::{PublicKey, VerifyError};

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
