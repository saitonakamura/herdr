---
id: herdr-fork-formula-ships-loom-rust
title: The Homebrew formula installs herdr and herdr-sidebar but not loom-rust, so loom wait and run fail on tap installs
status: open
labels:
  - wayfinder:task
parent: herdr-fork-map
blocked_by:
assignee: saitonakamura
claimed_by:
---

## Question

Found by the dotfiles loom cockpit on 2026-12-01, on the primary mac's work server. Filed on the
user's word.

A work-lane agent reported "loom-rust isn't installed here". The primary mac's work session runs
Homebrew's herdr, `/opt/homebrew/bin/herdr` at `0.9.5+fork.3` from `saitonakamura/homebrew-tap`.
The cutover is 013/001. The server's PATH doesn't include `~/.local/opt/herdr-fork/bin`, and that's
where `scripts/dogfood.sh` puts `loom-rust`.

So in that lane:

- **`loom wait` and `loom run` die.** dotfiles loom resolves `loom-rust` through `command -v` (or
  `LOOM_RUST_BIN`), and both commands refuse without it.
- **Wait readers are unaffected.** They run through dotfiles loom 127's per-kind reader processes,
  which don't use `loom-rust`.

**The release builds loom-rust, but the formula drops it.** The `v0.9.5+fork.3` release carries
`loom-rust-{macos,linux}-{aarch64,x86_64}` (`.github/workflows/fork-release.yml`). The formula comes
from the tap repo's `scripts/render-formula`, and it declares only `herdr` plus a `herdr-sidebar`
resource. Nothing installs `loom-rust`.

## Fix

- **Render a `loom-rust` resource per platform** in `render-formula`, from the release's assets and
  their sha256, as `herdr-sidebar` is done, and install it to `bin/loom-rust`.
- **Bump the tap.** Check that after `brew upgrade` on the primary mac, `/opt/homebrew/bin/loom-rust`
  exists and `loom-rust --version` (or its equivalent) matches the herdr version.
- **Say whether the formula's `test do` block should cover `loom-rust`.**
- **Leave the other platforms' `loom-rust` alone.** Wherever `render-formula` already handles
  multiple platforms, follow its pattern.

## Check

- A fresh work-lane pane runs `loom wait --on node:<id> --deadline 5m --then self` without
  `LOOM_RUST_BIN`. Live checks on the work server are the user's to run.
- dotfiles has a stopgap in `.zshrc`: it sets `LOOM_RUST_BIN` from the dogfood build when `loom-rust`
  isn't on PATH. Once the formula ships `loom-rust`, the guard stops firing on its own, so the
  stopgap needs no removal. Say so in the resolution, so the dotfiles loom cockpit can drop it.

## Parent

[000-map](./000-map.md)

## Blocked by

Nothing.
