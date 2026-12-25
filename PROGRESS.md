# Progress

State of the project, kept up to date while working. What is done is in the code; what was *tested* is in
[docs/COMPATIBILITY.md](docs/COMPATIBILITY.md).

## Done and tested
- Containers, images, networks, volumes, builds, Compose, API, daemon, rootless mode.
- `kanguro switch`, rollback, resume after a power cut, full disk, failing service.
- Unmodified Wings with a minimal Panel (36 checks in a virtual machine with systemd and cgroup v2), and with the real Panel:
  the node moved from Docker with its servers, a power cut, and back to Docker.
- Paper with Geyser: Java over TCP and Bedrock over UDP.
- 20 servers in constant use for 12 minutes, without leaks.
- Installer, `.deb`, upgrade and removal (14 checks in a virtual machine).
- Continuous integration on Ubuntu 22.04, 24.04 and ARM64, with every end-to-end suite; Windows builds and passes its tests.
- Media servers with real images (29 checks).
- `why`, `hop`, `pouch`, `update`, `slim`, `doctor`, `scan`, `ui`.
- English and Spanish.
- API compared with Docker 29.10 (78 requests, no differences outside the documented ones).
- Fuzzing of the four parsers, escape tests, OCI runtime conformance.

## Test suites

| Suite | Checks | Last result |
|---|--:|---|
| `cargo test --workspace` | unit | pass |
| `tests/e2e/01_containers.sh` | 77 | pass |
| `tests/e2e/02_network.sh` | 39 | pass |
| `tests/e2e/03_build.sh` | 33 | pass |
| `tests/e2e/04_compose.sh` | 40 | pass |
| `tests/e2e/05_switch.sh` | 57 | pass, with both of Docker's image stores |
| `tests/e2e/06_extras.sh` | 45 | pass |
| `tests/e2e/07_security.sh` | 47 | pass |
| `tests/e2e/08_stress.sh` | 20 | pass |
| `tests/wings/run.py` (VM) | 36 | pass |
| `tests/media/run.py` | 29 | pass |
| `tests/api/compare.py` | 78 | pass |

## Not done, or not tested
In order of importance:

1. **Windows on a real machine.** It compiles and its unit tests pass on Windows in CI; nobody has started a container.
2. **Hardware transcoding** and CDI with a real graphics card.
3. **Pterodactyl:** a Steam egg, transfer between nodes, 20 servers for 24 hours (12 minutes were tested).
4. **aMule** against the real network: high ID and Kad.
5. **Debian and Linux Mint** as hosts.
6. **Reflinks** on Btrfs or XFS.
7. **SELinux** labels, cosign signatures, multi-platform builds in one command.
8. **macOS** on a Mac.
9. An independent security audit.

## If you continue from here
- Test machines: `tests/vm/build-image.sh` makes a disposable virtual machine; `tests/vm/vm.sh` starts it.
- The end-to-end suites share one firewall table and one bridge: run them one at a time.
- Decisions and their reasons: [docs/DECISIONS.md](docs/DECISIONS.md).
