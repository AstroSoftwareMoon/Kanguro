# Pterodactyl

Wings works **without changes**. It only has to be told where the engine is, with a systemd
drop-in. Its unit and its `config.yml` are not edited.

## Moving a node that already runs on Docker

```bash
kanguro pterodactyl check       # is everything ready?
sudo kanguro switch --dry-run
sudo kanguro switch
```

Servers are stopped in order, Wings is pointed at Kanguro, and the servers that were running are
started again and checked. Files of the servers stay in `/var/lib/pterodactyl/volumes`: nothing is
copied. If Wings does not come back, it returns to Docker by itself.

To go back: `sudo kanguro switch rollback pterodactyl`.

## Setting it up by hand

```bash
sudo mkdir -p /etc/systemd/system/wings.service.d
sudo tee /etc/systemd/system/wings.service.d/kanguro.conf <<'X'
[Unit]
After=kanguro.service kanguro-containers.service
Wants=kanguro.service

[Service]
Environment=DOCKER_HOST=unix:///run/kanguro/kanguro.sock
X
sudo systemctl daemon-reload && sudo systemctl restart wings
```

Wings creates its own network, `pterodactyl_nw`, with the interface `pterodactyl0`.

> The unit in Pterodactyl's documentation has `Requires=docker.service` and
> `PartOf=docker.service`. systemd does not allow a drop-in to remove those. While Docker is
> installed that is harmless, except that restarting Docker also restarts Wings (servers keep
> running). **Before uninstalling Docker**, delete those two lines from
> `/etc/systemd/system/wings.service`.

## What is supported
Everything Wings asks for: read-only root with a writable `/tmp`, `no-new-privileges`, dropped
capabilities, memory with reservation and swap, CPU quota, shares and pinning, PIDs, I/O weight,
limits changed while the server runs, `cpu.max.burst`, OOM detection, statistics, console,
installers, image pulls with progress and registry credentials, forced outgoing addresses
(`ip-*` networks), IPv4 and IPv6.

- **Consoles survive** a restart or upgrade of Kanguro: each one belongs to the supervisor of its
  container, not to the daemon.
- **A server that prints a lot does not stall.** With Wings' `mode=non-blocking`, a slow console
  loses lines instead of blocking the game.
- `LogPath` is a real file that Wings can truncate at any time.

## Things to know
- cgroup v2 is needed to change limits on a running server (Ubuntu 22.04+, Debian 11+).
- `io.weight` needs a disk scheduler that supports it. If the kernel does not, Kanguro says so in
  the response and continues, like Docker.
- Two engines cannot own the same interface: after a switch, `pterodactyl0` belongs to Kanguro.

## How it is tested
- `tests/wings/run.py`: an unmodified Wings with a minimal Panel: 36 checks, including restarts of
  Wings and Kanguro with servers on, 20,000 lines of console, OOM, crash detection, backups, SFTP.
- `tests/ptero/run.py`: the **real Panel** and Wings, with servers created from the Panel.

Results and what is missing are in [COMPATIBILITY.md](COMPATIBILITY.md).
