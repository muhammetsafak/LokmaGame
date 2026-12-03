//! The update check: download the signed manifest, verify it, say whether this
//! platform has a strictly newer release.
//!
//! Nothing is installed here and nothing but `SHA256SUMS.txt` and its `.sig`
//! is downloaded (no GitHub API, ADR-015). The release version is read from
//! the archive name inside the verified manifest.

use std::fmt;

use serde_json::{Value, json};

use super::manifest::{self, Archive, ManifestError, Version};
use super::transport::{BaseUrl, Transport, TransportError};
use super::verify::{self, PublicKey, VerifyError};

pub const MANIFEST_NAME: &str = "SHA256SUMS.txt";
pub const SIGNATURE_NAME: &str = "SHA256SUMS.txt.sig";
/// A manifest has a handful of lines; anything big is not ours.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// An ed25519 SSHSIG file is under 400 bytes.
pub const MAX_SIGNATURE_BYTES: u64 = 8 * 1024;

/// A newer release for this platform, with everything an installer needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub archive_name: String,
    /// Where the archive is served from.
    pub archive_url: String,
    /// Lower-case hex SHA-256 from the signed manifest.
    pub sha256: String,
    /// Fingerprint of the key that signed the manifest.
    pub signed_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// A strictly newer, verified release exists.
    Available(Release),
    /// The latest release is the running version.
    UpToDate { latest: Version, signed_by: String },
    /// The latest release is older than the running version. Never offered
    /// as an update (no downgrades).
    OlderThanCurrent { latest: Version, signed_by: String },
}

#[derive(Debug)]
pub enum CheckError {
    /// The running version is not `major.minor.patch`.
    BadCurrentVersion(ManifestError),
    Download {
        file: &'static str,
        source: TransportError,
    },
    Signature(VerifyError),
    Manifest(ManifestError),
}

impl CheckError {
    /// A short stable code for machine readers (`--check-update`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadCurrentVersion(_) => "bad_current_version",
            Self::Download {
                source: TransportError::TooLarge { .. },
                ..
            } => "download_too_large",
            Self::Download { .. } => "download_failed",
            Self::Signature(_) => "signature_invalid",
            Self::Manifest(ManifestError::NoArchive { .. }) => "no_archive_for_platform",
            Self::Manifest(_) => "manifest_invalid",
        }
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadCurrentVersion(err) => write!(f, "running version: {err}"),
            Self::Download { file, source } => write!(f, "cannot download {file}: {source}"),
            Self::Signature(err) => write!(f, "{err}"),
            Self::Manifest(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for CheckError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::BadCurrentVersion(err) | Self::Manifest(err) => Some(err),
            Self::Download { source, .. } => Some(source),
            Self::Signature(err) => Some(err),
        }
    }
}

/// Runs one check against `base`.
///
/// The signature is verified over the exact bytes that were downloaded, before
/// the manifest is parsed. `keys` are the trusted public keys. A failed
/// signature check is retried once with a fresh download of both files (see
/// the comment in the body).
pub fn check(
    transport: &dyn Transport,
    base: &BaseUrl,
    keys: &[PublicKey],
    current_version: &str,
    platform: &str,
) -> Result<CheckOutcome, CheckError> {
    let current = Version::parse(current_version).map_err(CheckError::BadCurrentVersion)?;

    let (manifest_bytes, signed_by) = match fetch_verified(transport, base, keys) {
        // The manifest and its signature are two requests to a "latest" alias.
        // A release published between them pairs the old manifest with the new
        // signature, which looks like a bad signature. Fetch both again, once;
        // a real forgery fails the same way the second time.
        Err(CheckError::Signature(VerifyError::BadSignature)) => {
            fetch_verified(transport, base, keys)?
        }
        other => other?,
    };

    let entries = manifest::parse_manifest(&manifest_bytes).map_err(CheckError::Manifest)?;
    let Archive {
        version,
        name,
        sha256,
    } = manifest::select_archive(&entries, platform).map_err(CheckError::Manifest)?;

    Ok(if manifest::is_newer(version, current) {
        CheckOutcome::Available(Release {
            archive_url: base.join(&name),
            version,
            archive_name: name,
            sha256,
            signed_by,
        })
    } else if version == current {
        CheckOutcome::UpToDate {
            latest: version,
            signed_by,
        }
    } else {
        CheckOutcome::OlderThanCurrent {
            latest: version,
            signed_by,
        }
    })
}

/// Downloads the manifest and its signature and verifies one against the
/// other. Returns the manifest bytes and the fingerprint of the signing key.
fn fetch_verified(
    transport: &dyn Transport,
    base: &BaseUrl,
    keys: &[PublicKey],
) -> Result<(Vec<u8>, String), CheckError> {
    let manifest_bytes = transport
        .get(&base.join(MANIFEST_NAME), MAX_MANIFEST_BYTES)
        .map_err(|source| CheckError::Download {
            file: MANIFEST_NAME,
            source,
        })?;
    let signature = transport
        .get(&base.join(SIGNATURE_NAME), MAX_SIGNATURE_BYTES)
        .map_err(|source| CheckError::Download {
            file: SIGNATURE_NAME,
            source,
        })?;
    let signer = verify::verify_signature(keys, &manifest_bytes, &signature)
        .map_err(CheckError::Signature)?;
    Ok((manifest_bytes, signer.fingerprint()))
}

/// The `--check-update` JSON. `key_id` is the fingerprint of the first
/// embedded key; `signed_by` the key that actually signed the manifest (only
/// when the signature verified).
pub fn report(
    current_version: &str,
    embedded_keys: &[PublicKey],
    result: &Result<CheckOutcome, CheckError>,
) -> Value {
    let key_id = embedded_keys.first().map(PublicKey::fingerprint);
    let (status, latest, signed_by, archive, reason) = match result {
        Ok(CheckOutcome::Available(release)) => (
            "update_available",
            Some(release.version.to_string()),
            Some(release.signed_by.clone()),
            Some(release.archive_name.clone()),
            None,
        ),
        Ok(CheckOutcome::UpToDate { latest, signed_by }) => (
            "up_to_date",
            Some(latest.to_string()),
            Some(signed_by.clone()),
            None,
            None,
        ),
        Ok(CheckOutcome::OlderThanCurrent { latest, signed_by }) => (
            "older_than_current",
            Some(latest.to_string()),
            Some(signed_by.clone()),
            None,
            None,
        ),
        Err(err) => (
            "error",
            None,
            None,
            None,
            Some(json!({ "code": err.code(), "message": err.to_string() })),
        ),
    };
    json!({
        "current": current_version,
        "latest": latest,
        "status": status,
        "reason": reason,
        "update": {
            "key_id": key_id,
            "signed_by": signed_by,
            "archive": archive,
        },
    })
}
