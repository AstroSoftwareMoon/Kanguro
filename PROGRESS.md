# Progress

State of the project, kept up to date while working. What is done is in the code; what was *tested* is in
[docs/COMPATIBILITY.md](docs/COMPATIBILITY.md).

## Done and tested
- Containers, images, networks, volumes, builds, Compose, API, daemon, rootless mode.
- `kanguro switch`, rollback, resume after a power cut, full disk, failing service.
- Unmodified Wings with a minimal Panel (36 checks in a virtual machine with systemd and cgroup v2).
- Media servers with real images (29 checks).
- `why`, `hop`, `pouch`, `update`, `slim`, `doctor`, `scan`, `ui`.
- English and Spanish.
- API compared with Docker 29.10 (78 requests, no differences outside the documented ones).
- Fuzzing of the four parsers, escape tests, OCI runtime conformance.

## Test suites

| Suite | Checks | Last result |
|---|--:|---|
| `cargo test --workspace` | unit | pass |
| `tests/e2e/01_containers.sh` | 76 | pass |
| `tests/e2e/02_network.sh` | 36 | pass |
| `tests/e2e/03_build.sh` | 32 | pass |
| `tests/e2e/04_compose.sh` | 39 | pass |
| `tests/e2e/05_switch.sh` | 56 | pass, with both of Docker's image stores |
| `tests/e2e/06_extras.sh` | 44 | pass |
| `tests/e2e/07_security.sh` | 46 | pass |
| `tests/e2e/08_stress.sh` | 18 | pass |
| `tests/wings/run.py` (VM) | 36 | pass |
| `tests/media/run.py` | 29 | pass |
| `tests/api/compare.py` | 78 | pass |

## Not done, or not tested
In order of importance:

1. **Windows on a real machine.** It compiles and its unit tests pass on Windows in CI; nobody has started a container.
2. **Hardware transcoding** and CDI with a real graphics card.
3. **Pterodactyl:** Paper and Steam eggs, transfer between nodes, 20 servers for 24 hours.
4. **aMule** against the real network: high ID and Kad.
5. **Debian and Linux Mint** as hosts, Ubuntu 22.04 as a host outside CI.
6. **Reflinks** on Btrfs or XFS.
7. **SELinux** labels, cosign signatures, multi-platform builds in one command.
8. **macOS** on a Mac.
9. An independent security audit.

## If you continue from here
- Test machines: `tests/vm/build-image.sh` makes a disposable virtual machine; `tests/vm/vm.sh` starts it.
- The end-to-end suites share one firewall table and one bridge: run them one at a time.
- Decisions and their reasons: [docs/DECISIONS.md](docs/DECISIONS.md).
