<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <img src="assets/banner-light.svg" alt="Kanguro. Your apps, in a pouch." height="190">
  </picture>
</p>

<p align="center">
  A container engine in Rust that can replace Docker, moves everything over with one command, and can take it all back.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#30-seconds">30 seconds</a> ·
  <a href="docs/SWITCH.md">Move from Docker</a> ·
  <a href="docs/PTERODACTYL.md">Pterodactyl</a> ·
  <a href="docs/MEDIA.md">Media servers</a> ·
  <a href="docs/COMPATIBILITY.md">Compatibility</a> ·
  <a href="https://astrosoftwaremoon.github.io/Kanguro/es/">Español</a>
</p>

![A real recording of kanguro switch: a shop with its database and a Jellyfin move from Docker to Kanguro](assets/switch.gif)

> [!WARNING]
> Kanguro is new and **has not been audited**. Keep backups, try it first with something you can stop,
> and do not use it to contain hostile code or to sell hosting to third parties. See [SECURITY.md](SECURITY.md).

## Why
- **Leaving Docker is one command, and so is coming back.** `kanguro switch` moves containers, images, volumes,
  networks and Compose projects, checks that each service answers, and returns to Docker the ones that do not.
  Docker's data is only read.
- **Nothing depends on a daemon.** Every container has its own small supervisor. Restart or upgrade Kanguro and
  your services, and even open consoles, do not notice.
- **It works with what you have.** Same commands, Compose files, Dockerfiles and API. An unmodified
  [Pterodactyl Wings](docs/PTERODACTYL.md) runs on it.
- **It tells you what is wrong.** `kanguro why web` explains a failure in plain words, in English or Spanish.

## Install
Ubuntu 22.04+, Debian 12+ or Linux Mint 21+, on x86-64 or ARM64. It lives next to Docker and does not touch it.

```bash
curl -fsSL https://github.com/AstroSoftwareMoon/Kanguro/releases/latest/download/install.sh | sudo sh
```

There are also `.deb` and `.rpm` packages and a Windows 10/11 installer in
[Releases](https://github.com/AstroSoftwareMoon/Kanguro/releases). To build it yourself:

```bash
sudo apt install build-essential pkg-config libseccomp-dev iptables nftables
cargo build --release && sudo packaging/install.sh --binary target/release/kanguro
```

`packaging/uninstall.sh` removes it and keeps your data unless you confirm otherwise.

## 30 seconds

```bash
kanguro run --rm alpine echo hello
kanguro run -d --name web -p 8080:80 nginx     # http://127.0.0.1:8080
kanguro logs -f web
kanguro compose up -d                          # your compose.yaml, unchanged
kanguro switch --dry-run                       # what would move from Docker
```

`-p 8080:80` listens on this machine only. To open it to the network, ask for it: `-p 0.0.0.0:8080:80`.
Compose, the API and anything moved from Docker keep Docker's behaviour. [Why](docs/DECISIONS.md#7-ports-are-published-on-127001-by-the-cli).

## Things Docker does not have

| | |
|---|---|
| `kanguro why web` | Why it failed and how to fix it |
| `kanguro hop` | Detects the kind of project, proposes a Dockerfile and starts it |
| `kanguro update` | Updates images, checks that the service answers, goes back if it does not |
| `kanguro pouch save shop` | A whole project in one verified file, with consistent database dumps |
| `kanguro slim image` | What takes space in an image and how to reduce it |
| `kanguro scan` | Read-only inventory of the server: what is compatible, what is not, and the risks |
| `kanguro ui` | Everything in one screen |

![kanguro why: the container used more memory than its limit; raise it with kanguro update](assets/why.png)

![kanguro ui: containers with their processor and memory, details and logs](assets/ui.png)

## Compared honestly

| | Kanguro | Docker Engine | Podman |
|---|---|---|---|
| Moves an existing Docker setup, with undo | ✅ | – | ❌ |
| Works without a daemon | ✅ | ❌ | ✅ |
| Docker API | most of it | the reference | most of it |
| Compose | built in | official plugin | another program |
| Rootless | ✅ | ✅ | ✅, more mature |
| Swarm, plugins, built-in BuildKit | ❌ | ✅ | ❌ |
| SELinux | ❌ not yet | ✅ | ✅ |
| Years in production, audits, community | none yet | many | many |

<!-- bench -->
| Same machine, same images | Kanguro | Docker | Podman |
|---|--:|--:|--:|
| Run a container and remove it | **101 ms** | 309 ms | 528 ms |
| `exec` in a running one | **20 ms** | 99 ms | 182 ms |
| Pull `python:3.12-slim`, local registry | **568 ms** | 1316 ms | 1522 ms |
| Build with three stages, no cache | **895 ms** | 1790 ms | 3949 ms |
| Memory of the service at rest | 10 MB | 146 MB | no service |

Medians on one virtual machine. Method, versions and the rest, including what Kanguro loses: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).
<!-- /bench -->

## What it does not do
- **Swarm**, third-party volume and network **plugins**, and image **signature** verification.
- **BuildKit is not built in.** `docker build` pointed at Kanguro starts its own BuildKit container and needs `--load`,
  or use `DOCKER_BUILDKIT=0`. `kanguro build` needs nothing.
- **SELinux** labels are accepted and ignored.
- **cgroup v1** hosts can run containers but cannot change the limits of a running one.
- **macOS** is an experimental client that nobody has tested on a Mac.
- There is no API over TCP, on purpose.

Everything that was tested, how, and what was not: [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md).

## Documentation
[Moving from Docker](docs/SWITCH.md) · [Pterodactyl](docs/PTERODACTYL.md) · [Media servers](docs/MEDIA.md) ·
[Compatibility](docs/COMPATIBILITY.md) · [Benchmarks](docs/BENCHMARKS.md) · [Design decisions](docs/DECISIONS.md) ·
[Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md)

## Licence
[Apache-2.0](LICENSE). Kanguro stands on [youki](https://github.com/youki-dev/youki)'s libcontainer and many other
crates; see [NOTICE](NOTICE). It is an independent project, not affiliated with Docker, Inc.
