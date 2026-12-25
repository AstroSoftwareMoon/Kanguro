# Root file system of the WSL 2 machine. Built with Kanguro itself:
#   kanguro build -t kanguro-wsl -f packaging/wsl/Dockerfile <folder with the kanguro binary and packaging/>
#   id=$(kanguro create kanguro-wsl true); kanguro export "$id" | gzip -9 > kanguro-wsl-rootfs.tar.gz
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends iptables nftables libseccomp2 ca-certificates iproute2 \
 && apt-get clean && rm -rf /var/lib/apt/lists/* /usr/share/doc/* /usr/share/man/* /usr/share/locale/*
COPY --chmod=755 kanguro /usr/bin/kanguro
COPY --chmod=755 packaging/wsl/kanguro-machine /usr/bin/kanguro-machine
COPY packaging/wsl/wsl.conf /etc/wsl.conf
