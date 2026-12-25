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
| `tests/e2e/01_containers.sh` | 74 | pass |
| `tests/e2e/02_network.sh` | 36 | pass |
| `tests/e2e/03_build.sh` | 32 | pass |
| `tests/e2e/04_compose.sh` | 39 | pass |
| `tests/e2e/05_switch.sh` | 56 | pass |
| `tests/e2e/06_extras.sh` | 44 | pass |
| `tests/e2e/07_security.sh` | 46 | pass |
| `tests/e2e/08_stress.sh` | 18 | pass |
| `tests/wings/run.py` (VM) | 36 | pass |
| `tests/media/run.py` | 29 | pass |
| `tests/api/compare.py` | 78 | pass |

