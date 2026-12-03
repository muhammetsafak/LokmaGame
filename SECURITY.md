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
- It makes no network connections.
- It writes to its own data directory (the pet's state, the read positions in
  the AI logs and a lock file), to the start-at-login entry of your system if
  you switch it on, and, with the `--screenshot <file>` option, to the file you
  name.

The README section "Privacy: what is read and what is not" has the details.
