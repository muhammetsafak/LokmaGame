//! Signature and hash checks for the update path (ADR-015).
//!
//! The release signature is an armored SSHSIG file made with
//! `ssh-keygen -Y sign -n lokmagame-update` over `SHA256SUMS.txt`. The app
//! parses and verifies it itself (it never runs `ssh-keygen`):
//!
//! * the armor and the wire format are strict, with nothing left over;
//! * the namespace must be [`NAMESPACE`], so a signature made for another
//!   purpose with the same key is not accepted;
//! * the public key inside the signature must be one of the trusted keys (the
//!   one inside the file proves nothing by itself);
//! * the ed25519 signature must verify over the SSHSIG signed-data layout.
//!
//! Trusted keys are a parameter. The app passes the embedded ones
//! ([`super::embedded_keys`]); tests pass a key of their own.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ring::digest;
use ring::signature::{ED25519, UnparsedPublicKey};

/// SSHSIG namespace of the update signature.
pub const NAMESPACE: &str = "lokmagame-update";

const ARMOR_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const ARMOR_END: &str = "-----END SSH SIGNATURE-----";
const MAGIC: &[u8; 6] = b"SSHSIG";
const KEY_TYPE: &[u8] = b"ssh-ed25519";
const ED25519_KEY_LEN: usize = 32;
const ED25519_SIG_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    /// The allowed-signers text could not be read.
    BadKeyFile(String),
    /// The `.sig` file is not a well-formed armored SSHSIG.
    MalformedSignature(&'static str),
    /// The signature was made for another namespace.
    WrongNamespace(String),
    /// The signature uses a hash algorithm other than sha256 / sha512.
    UnsupportedHash(String),
    /// The signing key is not among the trusted keys.
    UntrustedKey { fingerprint: String },
    /// The ed25519 signature does not match the data.
    BadSignature,
    /// A SHA-256 value is not 64 hex digits.
    BadDigest(String),
    /// The data does not hash to the signed value.
    HashMismatch { expected: String, actual: String },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadKeyFile(why) => write!(f, "bad public key file: {why}"),
            Self::MalformedSignature(why) => write!(f, "malformed signature: {why}"),
            Self::WrongNamespace(found) => {
                write!(
                    f,
                    "signature namespace is {found:?}, expected {NAMESPACE:?}"
                )
            }
            Self::UnsupportedHash(found) => write!(f, "unsupported signature hash {found:?}"),
            Self::UntrustedKey { fingerprint } => {
                write!(f, "signed by an untrusted key ({fingerprint})")
            }
            Self::BadSignature => write!(f, "the signature does not match the data"),
            Self::BadDigest(value) => write!(f, "not a SHA-256 digest: {value:?}"),
            Self::HashMismatch { expected, actual } => {
                write!(f, "SHA-256 mismatch: expected {expected}, got {actual}")
            }
        }
    }
}

impl std::error::Error for VerifyError {}

/// An ed25519 public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey {
    bytes: [u8; ED25519_KEY_LEN],
}

impl PublicKey {
    pub fn from_bytes(bytes: [u8; ED25519_KEY_LEN]) -> Self {
        Self { bytes }
    }

    pub fn as_bytes(&self) -> &[u8; ED25519_KEY_LEN] {
        &self.bytes
    }

    /// The OpenSSH public key blob: `string "ssh-ed25519"`, `string key`.
    fn wire_blob(&self) -> Vec<u8> {
        let mut blob = Vec::with_capacity(4 + KEY_TYPE.len() + 4 + ED25519_KEY_LEN);
        put_string(&mut blob, KEY_TYPE);
        put_string(&mut blob, &self.bytes);
        blob
    }

    /// `SHA256:<base64>`, the form `ssh-keygen -l` prints.
    pub fn fingerprint(&self) -> String {
        let hash = digest::digest(&digest::SHA256, &self.wire_blob());
        format!("SHA256:{}", STANDARD_NO_PAD.encode(hash.as_ref()))
    }

    /// Reads a key from its OpenSSH wire blob (the base64 part of an
    /// `ssh-ed25519 AAAA...` line).
    fn from_wire_blob(blob: &[u8]) -> Result<Self, &'static str> {
        let mut reader = Reader::new(blob);
        if reader.string()? != KEY_TYPE {
            return Err("not an ssh-ed25519 key");
        }
        let key = reader.string()?;
        reader.finish()?;
        let bytes: [u8; ED25519_KEY_LEN] =
            key.try_into().map_err(|_| "ed25519 key is not 32 bytes")?;
        Ok(Self { bytes })
    }
}

/// Reads the public keys of an allowed-signers file.
///
/// Blank lines and `#` comments are skipped. Every other line must carry an
/// `ssh-ed25519 <base64>` key (principals and options before it are ignored,
/// so are comments after it); a line that does not is an error, so a damaged
/// key file is noticed instead of silently trusting fewer keys. At least one
/// key is required.
pub fn parse_allowed_signers(text: &str) -> Result<Vec<PublicKey>, VerifyError> {
    let mut keys = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |why: &str| VerifyError::BadKeyFile(format!("line {}: {why}", index + 1));
        let mut tokens = line.split_whitespace();
        if !tokens.any(|token| token == "ssh-ed25519") {
            return Err(bad("no ssh-ed25519 key"));
        }
        let encoded = tokens.next().ok_or_else(|| bad("key data is missing"))?;
        let blob = STANDARD
            .decode(encoded)
            .map_err(|_| bad("key data is not base64"))?;
        let key = PublicKey::from_wire_blob(&blob).map_err(bad)?;
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        return Err(VerifyError::BadKeyFile("no keys".to_owned()));
    }
    Ok(keys)
}

/// Verifies `signature` (an armored SSHSIG file) over `message` and returns
/// the trusted key that made it.
pub fn verify_signature<'a>(
    keys: &'a [PublicKey],
    message: &[u8],
    signature: &[u8],
) -> Result<&'a PublicKey, VerifyError> {
    let blob = decode_armor(signature)?;
    let parsed = parse_sshsig(&blob)?;
    if parsed.namespace != NAMESPACE.as_bytes() {
        return Err(VerifyError::WrongNamespace(
            String::from_utf8_lossy(parsed.namespace).into_owned(),
        ));
    }
    let algorithm = match parsed.hash_algorithm {
        b"sha256" => &digest::SHA256,
        b"sha512" => &digest::SHA512,
        other => {
            return Err(VerifyError::UnsupportedHash(
                String::from_utf8_lossy(other).into_owned(),
            ));
        }
    };
    let signer = keys
        .iter()
        .find(|key| key.bytes == parsed.public_key.bytes)
        .ok_or_else(|| VerifyError::UntrustedKey {
            fingerprint: parsed.public_key.fingerprint(),
        })?;

    // What ed25519 actually signs: the SSHSIG preamble plus the message hash.
    let message_hash = digest::digest(algorithm, message);
    let mut signed = Vec::new();
    signed.extend_from_slice(MAGIC);
    put_string(&mut signed, parsed.namespace);
    put_string(&mut signed, parsed.reserved);
    put_string(&mut signed, parsed.hash_algorithm);
    put_string(&mut signed, message_hash.as_ref());

    UnparsedPublicKey::new(&ED25519, signer.bytes)
        .verify(&signed, parsed.signature)
        .map_err(|_| VerifyError::BadSignature)?;
    Ok(signer)
}

/// Lower-case hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

/// Checks that `data` hashes to `expected_hex` (64 hex digits, any case).
pub fn verify_sha256(data: &[u8], expected_hex: &str) -> Result<(), VerifyError> {
    let expected = normalize_digest(expected_hex)?;
    let actual = sha256_hex(data);
    if actual == expected {
        Ok(())
    } else {
        Err(VerifyError::HashMismatch { expected, actual })
    }
}

/// Validates a SHA-256 hex digest and returns it in lower case.
pub fn normalize_digest(value: &str) -> Result<String, VerifyError> {
    if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(VerifyError::BadDigest(value.chars().take(80).collect()))
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

// ---------------------------------------------------------------------------
// SSHSIG parsing
// ---------------------------------------------------------------------------

struct SshSig<'a> {
    public_key: PublicKey,
    namespace: &'a [u8],
    reserved: &'a [u8],
    hash_algorithm: &'a [u8],
    signature: &'a [u8],
}

/// Strips the PEM-style armor and decodes the body. The whole file must be the
/// armor: a header line, base64 lines, a footer line, optional blank lines
/// around it.
fn decode_armor(file: &[u8]) -> Result<Vec<u8>, VerifyError> {
    let malformed = VerifyError::MalformedSignature;
    let text = std::str::from_utf8(file).map_err(|_| malformed("not text"))?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some(ARMOR_BEGIN) {
        return Err(malformed("missing the BEGIN SSH SIGNATURE line"));
    }
    let mut body = String::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line == ARMOR_END {
            closed = true;
            break;
        }
        body.push_str(line);
    }
    if !closed {
        return Err(malformed("missing the END SSH SIGNATURE line"));
    }
    if lines.next().is_some() {
        return Err(malformed("data after the END line"));
    }
    STANDARD
        .decode(body)
        .map_err(|_| malformed("the body is not base64"))
}

fn parse_sshsig(blob: &[u8]) -> Result<SshSig<'_>, VerifyError> {
    parse_sshsig_inner(blob).map_err(VerifyError::MalformedSignature)
}

fn parse_sshsig_inner(blob: &[u8]) -> Result<SshSig<'_>, &'static str> {
    let mut reader = Reader::new(blob);
    if reader.take(MAGIC.len())? != MAGIC {
        return Err("bad magic");
    }
    if reader.u32()? != 1 {
        return Err("unsupported SSHSIG version");
    }
    let public_key = PublicKey::from_wire_blob(reader.string()?)?;
    let namespace = reader.string()?;
    let reserved = reader.string()?;
    let hash_algorithm = reader.string()?;
    let signature_blob = reader.string()?;
    reader.finish()?;

    let mut inner = Reader::new(signature_blob);
    if inner.string()? != KEY_TYPE {
        return Err("signature is not ssh-ed25519");
    }
    let signature = inner.string()?;
    inner.finish()?;
    if signature.len() != ED25519_SIG_LEN {
        return Err("ed25519 signature is not 64 bytes");
    }
    Ok(SshSig {
        public_key,
        namespace,
        reserved,
        hash_algorithm,
        signature,
    })
}

/// A cursor over the SSH wire format (`uint32` lengths, big endian).
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        if self.rest.len() < len {
            return Err("truncated");
        }
        let (head, tail) = self.rest.split_at(len);
        self.rest = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        let bytes: [u8; 4] = self.take(4)?.try_into().map_err(|_| "truncated")?;
        Ok(u32::from_be_bytes(bytes))
    }

    fn string(&mut self) -> Result<&'a [u8], &'static str> {
        let len = usize::try_from(self.u32()?).map_err(|_| "string too long")?;
        self.take(len)
    }

    fn finish(self) -> Result<(), &'static str> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err("trailing data")
        }
    }
}

fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    // Everything written here is a few dozen bytes.
    let len = u32::try_from(value.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value);
}
