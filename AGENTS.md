# AGENTS.md

Repository instructions for `howdy-notifier` (`AGPL-3.0-or-later`).

## Overview

Single-crate Rust CLI (`edition = "2021"`) that watches a Linux camera device
for `open` access events using `inotify` and plays a notification sound via
non-interactive `sudo` + `paplay`. It does not read Howdy authentication
results.

## Entrypoints

- `Cargo.toml` / `Cargo.lock`: crate manifest (`howdy-notifier`, `inotify`).
- `src/main.rs`: camera device watcher and audio notification runner.
- `.github/workflows/ci.yml`: delegates to `Seduce0068/workflows`
  (`rust-gates.yml` and `secret-gates.yml`).
- `.github/workflows/repo-hygiene.yml`: delegates lint and PR metadata checks
  (`lint-gates.yml` and `pr-harness-guard.yml`).
- `README.md`: runtime environment variables and sudoers prerequisites.

## Environment Variables

- `HOWDY_CAMERA_DEVICE`: absolute path to camera device (default
  `/dev/video2`).
- `HOWDY_NOTIFY_SOUND`: absolute path to audio file (default
  `/usr/share/sounds/alsa/Front_Center.wav`).
- `HOWDY_SUDO_USER`: target desktop user for `paplay` (unset skips audio;
  `root` and system accounts are disallowed).

## Verification Commands

```bash
cargo fmt --all -- --check
cargo check --all-targets --locked
cargo test --all-targets --locked
cargo clippy --all-targets --locked -- \
  -D warnings -D clippy::undocumented_unsafe_blocks
cargo audit
```

## Conventions

- Always pass `--locked` to Cargo commands; keep `Cargo.lock` committed.
- Keep `unsafe` blocks documented (`-D clippy::undocumented_unsafe_blocks`).
- Keep `sudo` non-interactive (`sudo -n -u <user> /usr/bin/paplay <sound>`)
  and preserve absolute-path and user validation.
- Pin GitHub Actions and reusable `Seduce0068/workflows` references by full
  commit SHA with `permissions: contents: read`.
- Run `betterleaks dir --no-banner --redact .` before pushing changes.
