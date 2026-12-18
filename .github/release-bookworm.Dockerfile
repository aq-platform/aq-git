FROM rust:1.96.1-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS rust-bookworm

# Git 2.56 builds libgitcore.a with Cargo.
FROM rust-bookworm AS git-clients
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates curl gettext libcurl4-openssl-dev libexpat1-dev libssl-dev xz-utils zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*
COPY install.sh /tmp/install-git-clients
RUN bash /tmp/install-git-clients /clients

FROM rust-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends python3 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=git-clients /clients/usr/local/ /usr/local/

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libcurl4 libexpat1 libssl3 python3 zlib1g \
    && rm -rf /var/lib/apt/lists/*
COPY --from=git-clients /clients/usr/local/ /usr/local/
