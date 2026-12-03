# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub's private
vulnerability reporting: open the repository's **Security** tab and choose
**Report a vulnerability**. Please do not open a public issue for a
vulnerability.

## Supported versions

Only the latest release (once one is published) and the `main` branch are
supported. The project is at an early, pre-release stage.

## What the application touches

This is what the application is meant to do, to help you judge whether
something you found is a vulnerability:

- It reads the local session logs of Claude Code and Codex CLI (read-only, never
  modified) and asks the operating system how long ago the last input happened.
- Its only network access is the update check (on by default, switched off from
  the pet's right-click menu) and, when you click the update entry, the
  download of the new version. Both go to the project's GitHub releases page
  (`https://github.com/muhammetsafak/LokmaGame/releases/latest/download/`), or
  to the address in `LOKMAGAME_UPDATE_URL`: `https://` only, plain `http://`
  for `127.0.0.1` and `localhost` only. Nothing about you or the pet is sent.
  Background checks run only in the desktop-pet mode, about 30 seconds after
  start and then every 24 hours; `--diagnose`, `--headless` and `--screenshot`
  make no requests. `--check-update` and `--update` always do.
- Updates are verified before anything is installed. `SHA256SUMS.txt` of the
  release must carry a valid ed25519 signature (OpenSSH signature, namespace
  `lokmagame-update`) from a key whose public half is embedded in the program at
  build time (`packaging/update-allowed-signers`); the downloaded archive must
  match the SHA-256 in that signed list; and the version must be strictly newer
  than the running one. The signature is made in the release workflow with the
  private key kept in the repository's `UPDATE_SIGNING_KEY` secret. Nothing is
  installed without your click (or an explicit `--update`).
- The program files themselves are not code-signed (see the README). The update
  signature covers the update path, not the first download; the same limit
  applies to the checksum file.
- Known limits of the update signature: whoever controls the repository's
  GitHub account or its workflow secret can publish a release the program will
  accept; and an old signed release that is served again keeps a program on that
  version (it can never be downgraded, only held back). If the private key is
  lost, installed versions cannot verify later releases and have to be replaced
  by hand.
- It writes to its own data directory (the pet's state, the read positions in
  the AI logs, `settings.json` with the update-check switch, and a lock file),
  to the start-at-login entry of your system if you switch it on, with the
  `--screenshot <file>` option to the file you name, and, when you accept an
  update, to the program's own files: the program is replaced, and a staging
  copy (`<program>.new-<pid>`) and the previous version (`<program>.old`) sit
  next to it until a later start removes them.

The README section "Privacy: what is read and what is not" has the details.
