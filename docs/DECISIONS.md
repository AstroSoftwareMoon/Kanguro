# Design decisions

Each entry says what was decided, why, and what it costs.

## 1. One binary, no mandatory daemon
`kanguro` is a single multi-call binary: CLI, daemon (`kanguro daemon`), per-container
supervisor and OCI runtime (`kanguro oci …`). The engine is a library over on-disk state
protected by file locks, so the CLI, the API, Compose and the builder all run the same code.
**Cost:** two processes can race; every state change takes a `flock` and writes atomically.

## 2. One supervisor per container
A small process owns each container: mounts, network namespace, published ports, DNS, output,
health checks and restarts. The daemon can be restarted, upgraded or killed and containers do
not notice. When the daemon accepts an `attach` or `exec`, it passes the client's socket to the
supervisor (`SCM_RIGHTS`), so even open consoles survive a daemon restart.
**Cost:** a few MB per container that a single big daemon would share.

## 3. libcontainer, in its own process
Containers are created by [youki](https://github.com/youki-dev/youki)'s `libcontainer`, not by
code of ours. It forks, which is not safe in a multi-threaded process, so it always runs in a
fresh single-threaded `kanguro oci create`. The binary is bind-mounted read-only for that
process, so a container cannot overwrite it through `/proc/self/exe` (CVE-2019-5736).

## 4. Own device filter
Device access on cgroup v2 is enforced by a BPF program generated in `devices_bpf.rs` and
attached between *create* and *start*. The rules are the same as Docker's defaults.

## 5. cgroups
Containers live in `/sys/fs/cgroup/kanguro/<id>`, a plain directory tree. Wings reads
`/proc/<pid>/cgroup` and writes `cpu.max.burst` there; both work. cgroup v2 is the supported
mode; v1 and hybrid hosts run containers but cannot change limits on a running one.

## 6. Networking
- nftables, one table of ours (`inet kanguro`), rendered whole and replaced atomically. Nothing
  else is ever flushed. If iptables' `FORWARD` policy is DROP (UFW, Docker), one jump to a chain
  of ours lets container traffic through. The daemon puts it back if something flushes it.
- Published ports use DNAT, so programs see the real client address. A small proxy handles only
  what DNAT cannot: loopback, and holding the port so nothing else takes it.
- The default address pool is `10.208.0.0/12`, away from Docker's `172.17–31` and `192.168`, so
  both engines can run side by side.
- `com.docker.network.bridge.enable_icc=false` uses bridge port isolation, in the kernel.

## 7. Ports are published on 127.0.0.1 by the CLI
`kanguro run -p 8080:80` listens on 127.0.0.1; `-p 0.0.0.0:8080:80` opens it. Docker opens to
the world and bypasses UFW, which surprises people. The API, Compose and anything migrated keep
Docker's behaviour, because programs depend on it. Change the CLI default with `KANGURO_DEFAULT_IP`
or `{"default_ip": "0.0.0.0"}` in `/etc/kanguro/config.json`.

## 8. Images
- The image ID is the digest of its configuration, like Docker's classic store.
- Layers are kept compressed as downloaded *and* extracted. Pushing an image never recompresses
  a downloaded layer. Layers built here are regenerated on demand, byte for byte.
- Extraction resolves every path with `openat2(RESOLVE_IN_ROOT)`, so links inside a layer cannot
  point outside. Devices are dropped when rootless; sizes are capped (`KANGURO_MAX_LAYER_GIB`).

## 9. Logs
Both `json-file` and `local` write JSON lines and rotate by default (Docker's `json-file` never
rotates). Files are opened with `O_APPEND`, so Wings truncating `LogPath` is safe. With
`mode=non-blocking`, slow console clients lose lines instead of blocking the program.

## 10. API: no TCP
The API is only served on a Unix socket. There is no flag to open it over TCP: plain TCP is a
remote root shell, and mutual TLS is better done by a tool made for it (`ssh -L`, stunnel).
Clients see API 1.51 and can negotiate down to 1.24.

## 11. Builder
A native builder: parallel stages, cache keyed by content, `RUN --mount` for cache, secret, bind
and tmpfs. The BuildKit gRPC protocol is not implemented; `docker build` against Kanguro needs
`DOCKER_BUILDKIT=0`. `kanguro build` does not need anything.

## 12. Refusing to start on a missing disk
A bind mount whose disk is in `/etc/fstab` but not mounted, or that was a mount point the last
time and is not now, stops the container from starting. Otherwise services fill the system
disk and "lose" their library. Turn it off with the label `dev.kanguro.mount-guard=off`. The
daemon retries when the disk appears.

## 13. Switching from Docker
- Docker is only used through its API, plus reading volume folders. Its data is never written.
- Before a container is stopped in Docker, its restart policy is saved in a journal and set to
  `no`. After a power cut at any point, each service exists exactly once.
- Containers that share volumes, networks or namespaces move together.
- Data is copied twice: hot, while the service runs, and a final pass with it stopped. With
  reflinks, one instant clone. The final pass compares size, times and metadata; `--verify`
  style hashing is used by the test suite, not by default, because it would lengthen the
  interruption.
- Hard links are never used between Docker's data and Kanguro's.
- Verification compares listening ports before and after, plus the health check.

## 14. Wings
Wings is told where the socket is with a systemd drop-in,
`/etc/systemd/system/wings.service.d/kanguro.conf`. Its unit and `config.yml` are not edited,
except for nothing: rollback only deletes the drop-in.

## 15. Shared network namespaces (VPN)
A container with `network_mode: service:vpn` uses the VPN container's namespace, which is kept
alive if the VPN container dies. Its only way out was the tunnel, so traffic stops; it never
falls back to the host's route.

## 16. Seccomp and AppArmor
The seccomp profile is Moby's, unmodified (Apache-2.0, see `NOTICE`). The AppArmor profile
follows Docker's rules. SELinux labels are not set yet (see `docs/COMPATIBILITY.md`).
