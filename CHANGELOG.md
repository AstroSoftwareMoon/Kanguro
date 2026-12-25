# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com) and versions follow
[Semantic Versioning](https://semver.org).

## [Unreleased]

## [0.1.0] - 2026-12-25

First public version. Not audited: see `SECURITY.md`. What was and was not tested is in
`docs/COMPATIBILITY.md`.

### Added
- Containers, images, networks, volumes and builds with Docker's commands and options, with or
  without a daemon, as root or rootless.
- Docker-compatible API on a Unix socket.
- Compose files: profiles, `extends`, `include`, health-based dependencies, replicas, `watch`.
- `kanguro switch`: moves a Docker installation over, with verification, resume and rollback.
- Support for an unmodified Pterodactyl Wings, and `kanguro pterodactyl check`.
- `why`, `scan`, `hop`, `pouch`, `update`, `doctor`, `slim` and `ui`.
- Windows client on a WSL 2 machine of its own, and an experimental macOS client.
