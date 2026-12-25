# Security

## Reporting a problem
Use **Security → Report a vulnerability** in this repository (a private advisory). Please do not
open a public issue. Include the version, the host (`kanguro doctor --json`) and how to reproduce it.

## What Kanguro is and is not suitable for
Kanguro has **not been audited**. Use it for software you chose to run on machines you control.
Do **not** rely on it to contain hostile code, and do not sell hosting to third parties on top of
it, until someone independent has reviewed it. Containers share the kernel of the host: a kernel
bug is a way out of any container engine.

## Trust boundaries

| From | To | What protects it |
|---|---|---|
| Program in a container | Host | Namespaces, `pivot_root`, 14 capabilities, `no_new_privs` when asked, Moby's seccomp profile, AppArmor, masked `/proc` and `/sys` paths, device filter, cgroup limits |
| Image or registry | Host | Digests verified before use; extraction confined with `openat2`; size limits; devices ignored when rootless |
| Dockerfile and build context | Host | Build steps run in containers; `COPY` and `.dockerignore` cannot leave the context; secrets are mounted, never stored in layers, history, cache keys or logs |
| Local user | Engine | Socket is `0600`, or `0660` with `--group` |
| Network | Engine | Nothing listens on TCP |
| Container | Container | Separate namespaces; `enable_icc=false` isolates ports of a bridge |

### Access to the socket is root
Anyone who can write to `/run/kanguro/kanguro.sock` can mount `/` in a container and own the
machine. `--group` gives exactly that. Mounting the socket in a container (Portainer, Watchtower)
gives it to that container. Rootless mode limits the damage to your user.

There is no option to open the API over TCP. If you need it remotely, forward the socket with SSH.

### What weakens the isolation
`--privileged`, `--cap-add SYS_ADMIN`, `--pid host`, `--network host`, mounting `/`, `/etc`,
`/run` or the socket, `seccomp=unconfined`, `apparmor=unconfined`. Kanguro obeys: these options
exist for a reason. `kanguro switch` keeps the permissions a container had in Docker and lists the
dangerous ones in its report instead of changing them behind your back.

### Defaults worth knowing
- `kanguro run -p 8080:80` listens on 127.0.0.1 only. The API, Compose and migrated containers
  follow Docker and listen on every address. Published ports go around UFW rules, as in Docker.
- Rootless mode maps root in the container to your user.
- Downloaded images are trusted by digest, not by signature: Kanguro does not verify cosign
  signatures yet.

## Known limits
- SELinux labels (`:z`, `:Z`) are accepted and ignored.
- User namespace remapping for the root daemon is not implemented; use rootless mode.
- On cgroup v1 hosts, device rules and limits depend on the host's controllers.
- A pouch (`kanguro pouch save`) contains the variables of the containers, passwords included. It
  is created readable only by you. Encrypt it before sending it anywhere.

## How it is tested
Unit tests, fuzz targets for the four parsers that read untrusted input (`fuzz/`), and end-to-end
suites that try known ways out of a container (`tests/e2e/07_security.sh`) on disposable machines.
All `unsafe` blocks carry a `SAFETY` comment; the build fails without one.
