# syntax=docker/dockerfile:1.7
#
# Dev image: `arkiv-reth` + `arkiv-cli`, defaulting to an auto-sealing dev node
# (`arkiv-reth node --dev`) listening on 0.0.0.0 — for local development and
# testcontainers-based tests in other projects. Override CMD to change flags;
# `arkiv-cli` is on PATH for `docker exec`.

# ---- chef ----
# This stage, the planner stage and the cook step below are byte-identical
# across the arkiv-reth, arkiv-committer and arkiv-reth-dev Dockerfiles, so all
# builds resolve to the same layer digests and share one dependency
# compilation. Edit them in lockstep.
FROM rust:1.97-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS chef
WORKDIR /build

# Crates are fetched over TLS, so the trust store comes from the current
# Debian security release rather than the one baked into the base image.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Native deps for the reth/alloy stack: libclang for bindgen (reth-mdbx-sys),
# plus clang/cmake/git/build-essential (also covers zstd-sys' bundled libzstd).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config libclang-dev clang cmake git build-essential \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install cargo-chef --locked --version 0.1.77

# ---- planner ----
# `cargo chef prepare` distills the workspace manifests into recipe.json, which
# is byte-identical across source edits that leave Cargo.toml/Cargo.lock alone.
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# ---- builder ----
# Cooking the recipe compiles the whole workspace's third-party dependency tree
# into an ordinary layer; only manifest, lockfile or toolchain changes
# invalidate it. The workspace crates then build on top of that target/ dir.
FROM chef AS builder
# BuildKit fills TARGETARCH in from the platform being built for.
ARG TARGETARCH
COPY --from=planner /build/recipe.json recipe.json
# jemalloc, which reth links in, fixes its page size at compile time — and both
# the cook and the build step compile it. arm64 is built for 64 KiB pages: such
# a build also runs on hosts with 4 KiB and 16 KiB pages, while one built for
# 4 KiB pages aborts at startup on a larger-page host.
RUN if [ "$TARGETARCH" = "arm64" ]; then export JEMALLOC_SYS_WITH_LG_PAGE=16; fi; \
    cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN if [ "$TARGETARCH" = "arm64" ]; then export JEMALLOC_SYS_WITH_LG_PAGE=16; fi; \
    cargo build --release --locked --bin arkiv-reth --bin arkiv-cli

# ---- runtime ----
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime
# Upgrades the packages the base image ships, and installs the rest, from the
# current Debian security release. CI rebuilds this stage without cache, so a
# published image never keeps the package versions of an older build.
RUN apt-get update \
    && apt-get -y upgrade \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -u 714 -m -s /usr/sbin/nologin arkiv \
    && mkdir -p /data && chown arkiv:arkiv /data

COPY --from=builder /build/target/release/arkiv-reth /usr/local/bin/arkiv-reth
COPY --from=builder /build/target/release/arkiv-cli /usr/local/bin/arkiv-cli

USER arkiv
WORKDIR /home/arkiv
# EL JSON-RPC / WS, Engine API, p2p
EXPOSE 8545 8546 8551 30303 30303/udp
# The dev node runs on GolemDB, next to the datadir. The production images name
# no store: a node there must choose one.
ENV ARKIV_STORE_PATH=/data/golemdb
# How much history GolemDB keeps: `archive` (the default) for every block, or a
# number of past blocks besides the head, at least the genesis min_retention
# (256). Blocks, transactions and receipts older than that go with the state.
ENV ARKIV_STORE_HISTORY=archive
ENTRYPOINT ["arkiv-reth"]
# `arkiv` must NOT appear in --http.api/--ws.api: reth rejects unknown module
# names; the arkiv_* namespace is merged onto both transports at launch.
# 250ms block time matches the harness default so time-based behavior advances
# without traffic. --txpool.enforce-tracked-nonce rejects a transaction below
# the sender's tracked nonce, so a validation that predates a block cannot wedge
# that sender (paradigmxyz/reth#26980).
CMD ["node", "--dev", "--dev.block-time", "250ms", "--txpool.enforce-tracked-nonce", \
     "--http", "--http.addr", "0.0.0.0", "--http.api", "eth,net,web3,txpool", \
     "--ws", "--ws.addr", "0.0.0.0", "--ws.api", "eth,net,web3,txpool", \
     "--datadir", "/data"]
