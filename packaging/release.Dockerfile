# Build the release binary against the oldest supported C library (glibc 2.35):
#   kanguro build -t kanguro-release -f packaging/release.Dockerfile .
#   id=$(kanguro create kanguro-release); kanguro cp $id:/kanguro dist/kanguro; kanguro rm $id
FROM ubuntu:22.04
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config libseccomp-dev curl ca-certificates && rm -rf /var/lib/apt/lists/*
RUN curl -fsSLo /tmp/rustup-init https://static.rust-lang.org/rustup/dist/$(uname -m)-unknown-linux-gnu/rustup-init && chmod +x /tmp/rustup-init && /tmp/rustup-init -y --profile minimal && rm /tmp/rustup-init
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/root/.cargo/registry --mount=type=cache,target=/src/target . /root/.cargo/env && cargo build --release --locked && cp target/release/kanguro /kanguro && /kanguro --version
CMD ["/kanguro", "--version"]
