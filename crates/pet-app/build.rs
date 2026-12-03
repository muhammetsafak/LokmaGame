//! Embeds the update public key(s) at build time (ADR-015).
//!
//! The keys come from `packaging/update-allowed-signers` (`ssh-keygen`
//! allowed-signers format) unless `LOKMAGAME_UPDATE_PUBLIC_KEY_FILE` names
//! another file in the same format. The override exists so a test or fork build
//! can trust its own signing key without editing the repository. The chosen
//! file is copied to `OUT_DIR`; `src/update/mod.rs` includes it from there.

use std::env;
use std::fs;
use std::path::PathBuf;

const OVERRIDE_ENV: &str = "LOKMAGAME_UPDATE_PUBLIC_KEY_FILE";
const DEFAULT_KEY_FILE: &str = "../../packaging/update-allowed-signers";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed={OVERRIDE_ENV}");

    let source = match env::var_os(OVERRIDE_ENV).filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .join(DEFAULT_KEY_FILE),
    };
    println!("cargo:rerun-if-changed={}", source.display());

    let text = fs::read_to_string(&source).unwrap_or_else(|err| {
        panic!(
            "cannot read the update public key file {}: {err}",
            source.display()
        )
    });
    // A coarse sanity check; the runtime parser is the strict one and the tests
    // cover it. An empty or key-less file must not produce a binary that can
    // never verify an update (or, worse, one that looks configured).
    let has_key = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|line| line.split_whitespace().any(|token| token == "ssh-ed25519"));
    assert!(
        has_key,
        "{} holds no `ssh-ed25519` key in allowed-signers format",
        source.display()
    );

    let out =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("update-allowed-signers");
    fs::write(&out, text).expect("cannot write the embedded key file");
}
