# Moving from Docker

```bash
kanguro switch --dry-run     # look, change nothing
sudo kanguro switch          # one confirmation, then everything
sudo kanguro switch rollback # and back
```

Docker stays installed and its data is never written or deleted.

![kanguro switch](../assets/switch.gif)

## What happens
1. **Look.** Containers, images, volumes, networks, Compose projects and Pterodactyl's Wings are
   listed. You see what moves, what stays and why, the space needed and the expected
   interruption of each service. Then it asks, once.
2. **Prepare.** With Docker still running: images are taken from Docker (nothing is downloaded
   again), networks are created, and volumes get a first copy.
3. **Move, one group at a time.** Containers that share a volume, a network of yours or a Compose
   project move together. For each group: save its restart policy and set it to `no` in Docker,
   stop it cleanly, copy what changed since the first copy, start it in Kanguro, and check that it
   listens on the same ports as before and passes its health check.
4. **If one fails,** it goes back to Docker with its policy restored, and the rest continue.
5. **Report** on screen and in `/var/lib/kanguro/switch/report.json`. Values of variables never
   appear in it.

With reflinks (Btrfs, XFS), copies are instant and the interruption is little more than a restart.

## What is kept
Name, exact image, variables, labels, ports, networks and fixed addresses, volumes (named and
anonymous), user, limits, devices, capabilities, health check, restart policy, log settings and
the changes made inside the container (it warns about those: they do not survive an update).
Folders mounted from the host are used where they are.

Compose projects are adopted: `kanguro compose` in the same folder sees its containers as its own.
If the original file is gone, an equivalent one is written next to the report, and it tells you.
That file contains the variables, so it is readable only by root.

## What does not move
- Containers started with `--rm`: Docker would delete them when stopped, with no way back.
- Swarm services.
- Volumes of third-party drivers.
- Anything that is not in Docker: nginx, certbot, PHP, databases installed on the host, PM2...
  `kanguro scan` lists it and nothing touches it.

## Databases
They are stopped with their own grace period (at least 120 s for known databases) **before** the
final copy. The first copy, taken while running, is never used as the final version.

## If the power goes out
A journal is written before every step. After a reboot each service exists in exactly one place;
run `sudo kanguro switch` again and it continues.

## Going back
```bash
sudo kanguro switch rollback            # everything
sudo kanguro switch rollback jellyfin   # one service and whatever shares data with it
```
If volumes have new data created in Kanguro, it says so and asks. With `--with-data` that data is
taken back to Docker's volumes, after saving Docker's version next to them.

## Cleaning up
`sudo kanguro switch cleanup` deletes the moved containers and volumes **from Docker**. It refuses
until 7 days have passed without failures, lists everything and asks again. There is no way back
after it.

## Options
| Option | |
|---|---|
| `--dry-run` | Show the plan |
| `--only a,b` / `--exclude a,b` | Containers or Compose projects |
| `--yes` | Do not ask |
| `--json` | Plan and report as JSON |
| `--verify` | Also compare the hash of every copied file before starting. Slower: the service waits |
| `--patience 120` | Seconds each service has to answer before it goes back |

`DOCKER_HOST` selects which Docker to read.

## Ports and firewall
Migrated services keep Docker's behaviour: `8080:80` listens on every address. Only new containers
created with `kanguro run -p` default to 127.0.0.1.
