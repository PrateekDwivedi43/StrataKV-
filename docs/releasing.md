# Releasing

All of this is free: GitHub Actions, Releases and Pages cost nothing for public repositories, and crates.io is free. Nothing here runs until you push.

## One-time setup

1. Push the repository to GitHub (`origin` is `PrateekDwivedi43/StrataKV-`). The workflows in `.github/workflows` start by themselves.
2. Watch the first **CI** run. It has never run: expect to fix something. The macOS and Windows jobs are experimental and may fail without blocking.
3. For API documentation: Settings > Pages > Source = **GitHub Actions**. The **Docs** workflow then publishes rustdoc.

## Publishing a version

1. Update `version` in `Cargo.toml` (and `Cargo.lock`: run `cargo check`). Commit.
2. Check locally: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-targets`, `cargo package --locked`.
3. Tag and push: `git tag v0.1.0 && git push origin v0.1.0`. The **Release** workflow checks that the tag equals the package version, runs the tests, builds `stratakv` for Linux x86-64, macOS arm64 and Windows x86-64, smoke-tests each, and creates a **draft** GitHub Release with archives and SHA-256 files. Read the draft and publish it by hand.
4. Optional, manual and irreversible: `cargo login`, then `cargo publish`. A published version can be yanked but never deleted. The crate name `strata-kv` was unclaimed on crates.io when checked (2026-12-02); that can change. docs.rs then builds the API documentation by itself.

## Before you announce it

The project is educational. Say so, link [limitations](limitations.md), and do not describe it as production ready.
