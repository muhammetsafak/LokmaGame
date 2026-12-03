# Contributing

Bug reports and pull requests are welcome. For a larger change, please open an
issue first so the idea can be discussed before you spend time on it. To report
a security problem, see [SECURITY.md](SECURITY.md) instead of opening an issue.

## Setup

- **Rust 1.95 or newer.** `pet-app` declares `rust-version = "1.95"` (its
  `eframe` dependency needs it); the other crates declare 1.85. The repository's
  `rust-toolchain.toml` selects the `stable` channel with `clippy` and
  `rustfmt`.
- **Linux.** CI builds on `ubuntu-22.04` without installing any extra system
  packages, so no additional build dependencies are known to be needed. At run
  time the app needs an X11 or Wayland session and OpenGL.

## Before opening a pull request

```
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

CI runs the same checks (plus a release build) on Linux, Windows and macOS.

## Trying the app

The app reads the local logs of Claude Code and Codex CLI and keeps its own
state files. When you run it while developing, point all three directories at
temporary ones so your real data is not touched:

```
LOKMAGAME_DATA_DIR=<tmp>/data  CLAUDE_CONFIG_DIR=<tmp>/claude  CODEX_HOME=<tmp>/codex
```

Note that the **start at login** item in the pet's right-click menu writes to
your real system login entry (see "Start at login" in the README); the variables
above do not redirect it. Do not switch it on while experimenting, or switch it
off again afterwards.

The update check goes to the network (GitHub, or `LOKMAGAME_UPDATE_URL`) in the
desktop-pet mode. To try it without GitHub, serve a directory with a
`SHA256SUMS.txt`, its `SHA256SUMS.txt.sig` and the archives on `127.0.0.1`, point
`LOKMAGAME_UPDATE_URL` at it (`http://` is accepted for loopback only), and build
with `LOKMAGAME_UPDATE_PUBLIC_KEY_FILE` naming the public half of a throwaway
key (an `ssh-keygen` allowed-signers file) so the build trusts it instead of the
project's key. `lokmagame --update` replaces the program that runs it in
place, so run it on a copy of the binary in a temporary directory, never on the
one you build in.

## Releasing

A release is made by tagging; the workflow in `.github/workflows/release.yml`
builds the four archives and creates a **draft** release. Then:

1. Set `version` under `[workspace.package]` in `Cargo.toml` and tag
   `vX.Y.Z` with the same number (the workflow checks that they match).
2. The workflow signs `SHA256SUMS.txt` with the private key in the repository
   secret `UPDATE_SIGNING_KEY` (`ssh-keygen -Y sign -n lokmagame-update`,
   writing `SHA256SUMS.txt.sig`) and checks the signature against
   `packaging/update-allowed-signers` before it creates the draft. The secret
   is an OpenSSH ed25519 private key, and its passphrase goes in a second
   secret, `UPDATE_SIGNING_KEY_PASSPHRASE` (leave it empty only for a key that
   has no passphrase). If `UPDATE_SIGNING_KEY` is missing, or the key cannot
   be read with the given passphrase, the job fails and no release is created.
3. Read the draft, then publish it **as the latest release, not marked as a
   pre-release**. The app finds updates through GitHub's `releases/latest`
   alias, which ignores drafts and pre-releases: a release published as a
   pre-release is invisible to every installed copy.
4. Check the published release with `lokmagame --check-update` (it should
   report the new version as `update_available` from an older build).

### The signing key

- `packaging/update-allowed-signers` holds the public key(s) in `ssh-keygen`
  allowed-signers format. It is embedded in the binary at build time, so a key
  change only reaches users through a release they can still verify.
- **Keep a backup of the private key.** If it is lost, installed versions cannot
  verify any later release; users have to install a new build by hand.
- **Rotating the key.** The program accepts several keys, and a signature from
  any one of them is enough. To rotate: add the new public key as an extra
  line in `packaging/update-allowed-signers` (keep the old one, and give the new
  line the same principal, `lokmagame-release`, which the workflow verifies
  with) and publish a release signed with the **old** key, so installed copies
  can verify it and pick up both keys. Only after that release is out, sign
  later releases with the new key (replace the `UPDATE_SIGNING_KEY` secret), and
  drop the old line in a still later release. There is no in-app rotation:
  copies that skipped the transitional release cannot verify releases signed
  with the new key.

## Language

User-facing text (menus and other interface strings) is in Turkish. Code
identifiers, comments, commit messages and documentation are in English.
