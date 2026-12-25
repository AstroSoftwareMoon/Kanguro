# Contributing

Thank you for helping. Small, tested changes are the easiest to accept.

## Set up
Linux with cgroup v2, stable Rust (see `rust-version` in `Cargo.toml`) and `libseccomp-dev`:

```bash
sudo apt install build-essential pkg-config libseccomp-dev iptables passt uidmap jq
cargo build && cargo test --workspace
```

## Before opening a pull request
```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check
sudo bash tests/e2e/01_containers.sh      # and the suite of what you changed
```

The end-to-end suites start real containers as root. They use their own folders in `/tmp` and
never touch an installed Kanguro, but they do create network interfaces and firewall rules: run
them on a machine you can afford to break, or in the test VM (`tests/vm/`). Run one at a time.

`05_switch.sh` moves **every** container of the Docker it is pointed at. It refuses to run without
an explicit `DOCKER_HOST`. Never point it at a Docker you care about.

## Rules
- No feature without a test that fails when it breaks. No command that pretends to work.
- Every `unsafe` block is minimal and has a `SAFETY` comment.
- An error says what happened, why, and what to do.
- Text for people goes through `tr!` and has a Spanish translation in
  `crates/kanguro-cli/locales/es.json`; a test checks it. To add a language, copy that file.
- If Docker behaves in some way, behave the same, or write down why not in `docs/DECISIONS.md`.
- Do not copy code from projects with incompatible licences. Give credit in `NOTICE`.

By contributing you agree that your work is licensed under Apache-2.0.
