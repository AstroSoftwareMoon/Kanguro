# Media servers

Tested with the real images of Jellyfin, aMule, qBittorrent and Sonarr: set up in Docker, moved
with `kanguro switch`, checked, and moved back (`tests/media/run.py`). What could not be tested is
at the end.

## Jellyfin

```yaml
services:
  jellyfin:
    image: jellyfin/jellyfin
    user: "1000:1000"
    group_add: ["992"]                 # group of /dev/dri/renderD128: stat -c %g /dev/dri/renderD128
    ports: ["8096:8096", "7359:7359/udp"]
    volumes:
      - config:/config
      - cache:/cache
      - /srv/media:/media:ro
    devices: ["/dev/dri:/dev/dri"]
    restart: unless-stopped
volumes: {config: , cache: }
```

- **Finding it on the local network** needs `network_mode: host`; broadcasts do not cross a bridge.
- **Behind nginx**, publish on loopback (`127.0.0.1:8096:8096`) and forward WebSockets as in
  Jellyfin's documentation. Kanguro keeps connections open and does not buffer.
- **New files** are noticed by themselves on local disks. On network disks (NFS, SMB) the kernel
  sends no notifications, in any container engine: schedule a library scan.

### Hardware acceleration
- **Intel and AMD:** pass `/dev/dri` and the group that owns it.
- **NVIDIA:** Kanguro uses [CDI](https://github.com/cncf-tags/container-device-interface). Install
  `nvidia-container-toolkit`, run `sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml`, and
  use `--gpus all` or `--device nvidia.com/gpu=all`. If the CDI file is missing, the container does
  not start and the error says how to create it.
- **Is it really using the GPU?** Jellyfin falls back to the processor in silence. Play something
  that needs transcoding and look:
  ```bash
  kanguro exec jellyfin sh -c 'ls -t /config/log/FFmpeg.Transcode* | head -1 | xargs grep -m1 -o "h264_[a-z]*\|hevc_[a-z]*\|libx26[45]"'
  ```
  `libx264` means processor. `kanguro stats jellyfin` shows it too.

## aMule

```yaml
services:
  amule:
    image: ngosang/amule
    environment: {PUID: "1000", PGID: "1000", TZ: Europe/Madrid, GUI_PWD: "...", WEBUI_PWD: "..."}
    ports:
      - "4662:4662"                    # eD2k TCP: high ID
      - "4665:4665/udp"
      - "4672:4672/udp"                # Kad
      - "127.0.0.1:4711:4711"          # web: this machine only
      - "127.0.0.1:4712:4712"          # remote control: this machine only
    ulimits: {nofile: 32768}
    volumes: ["config:/home/amule/.aMule", "/srv/downloads:/incoming", "temp:/temp"]
```

High ID and open Kad need those ports to be open **in your router and firewall** as well. The port
inside and outside must be the same number, because aMule tells it to others.

`kanguro switch` publishes exactly the addresses Docker published: an interface that was on
loopback stays on loopback.

## LinuxServer images
`PUID`, `PGID`, `UMASK`, `TZ` and s6-overlay work unchanged.

**Hard links** instead of copies need downloads and library under the same mount:

```yaml
volumes: ["/srv/data:/data"]           # /data/downloads and /data/library
```

Two separate mounts are two file systems for the program, and it will copy.

## Through a VPN

```yaml
services:
  vpn:
    image: qmcgaw/gluetun
    cap_add: [NET_ADMIN]
    devices: [/dev/net/tun]
    ports: ["127.0.0.1:8080:8080"]     # ports of the services behind go here
  qbittorrent:
    image: linuxserver/qbittorrent
    network_mode: service:vpn
```

`qbittorrent` has no network of its own. If the VPN container dies its network stays, without a
way out, so traffic stops instead of leaving through your real address. When the VPN container
starts again it gets the same network back and everything continues, without restarting the
services behind it.

## Disks that are not mounted
If a folder of the host belongs to a disk in `/etc/fstab` that is not mounted, or was a mount
point the last time and is not now, the container does not start. It would write into an empty
folder on the system disk, and Jellyfin would think that the library was deleted. Services start
by themselves when the disk appears. To turn this off for a container:
`--label dev.kanguro.mount-guard=off`.

## Not tested
- Hardware transcoding: the test machines have no graphics card. Software transcoding is tested.
- High ID and Kad against the real network: the test machines have no route to it. The ports are
  checked from outside the container.
- Multi-terabyte libraries.
- Transmission, Radarr, Prowlarr, Bazarr and Jellyseerr were not run. Radarr, Prowlarr and Bazarr
  use the same base as Sonarr.
