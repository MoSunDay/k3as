# init-pro — single multicall binary.
# Multi-stage: build a stripped release binary, then copy it into a small
# runtime image. argv[0] selects behavior (server | agent | kubectl | ctr |
# crictl | containerd | etcd | flannel), so one image serves every role.
#
# Build:  docker build -t init-pro .
# Run:    docker run --rm -p 6443:6443 init-pro server --bind-address 0.0.0.0
# (External exposure is ALWAYS an explicit operator override: authn/TLS are
#  opt-in (Q47/T5.5), so the default CMD binds loopback only -- the image
#  never silently serves an anonymous apiserver on 0.0.0.0.)
# (Bundled peers are NOT embedded by default; set --build-arg EMBED=1 to bake
#  containerd/runc/cni into the binary, which needs network during build.)
ARG EMBED=0

FROM rust:1.89-bookworm AS builder
ARG EMBED
# rust-toolchain.toml says `channel = "stable"`; RUSTUP_TOOLCHAIN overrides it
# so rustup uses the image's preinstalled 1.89.0 instead of downloading
# "stable" (which fails in an offline build and would silently track the
# latest stable online, defeating the pin). Keep in lock-step with FROM.
ENV RUSTUP_TOOLCHAIN=1.89.0
WORKDIR /src
# librocksdb-sys (rdb storage backend) runs bindgen in its build script,
# which needs libclang present at build time. Hoisted above every COPY so
# source or manifest edits never re-run the apt layer (review P2-3).
RUN apt-get update && apt-get install -y --no-install-recommends \
        clang libclang-dev && rm -rf /var/lib/apt/lists/*
# Copy the manifest + lock first for layer caching, then the sources.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
# Materialize the pinned link_repos path dependencies (T0.2b, Q38) before
# the workspace sources land, so source edits don't bust this layer.
COPY link_repos.lock ./
COPY scripts/bootstrap-link-repos.sh ./scripts/
# The lock's pin patches ride along (nfsserve-auth-identity, Q66: versioned
# in THIS repo; bootstrap applies them from $ROOT/scripts/patches during
# materialization). Without this COPY the cold build dies at apply_patch.
COPY scripts/patches/ ./scripts/patches/
RUN ./scripts/bootstrap-link-repos.sh
COPY crates/ ./crates/
COPY vendor/versions.toml ./vendor/versions.toml
# Replicate the gitignored vendor cache layout expected by build.rs when
# EMBED=1. Provide an empty cache when EMBED=0 (no network, fast build).
RUN mkdir -p vendor/bin vendor/cache
ENV INIT_PRO_VENDOR=${EMBED} \
    INIT_PRO_EMBED=${EMBED}
RUN cargo build --workspace --locked --release

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates iproute2 iptables nfs-common \
    && rm -rf /var/lib/apt/lists/*
# The binary is a multicall dispatcher; install it under every alias so
# `docker exec <ctr> kubectl ...` and symlink-style invocation both work.
# Also ship the dedicated hardened agent-runner binary (T7.7/Q63).
COPY --from=builder /src/target/release/init-pro /usr/local/bin/init-pro
COPY --from=builder /src/target/release/agent-runner /usr/local/bin/agent-runner
RUN for a in server agent kubectl ctr crictl containerd etcd flannel; do \
        ln -s init-pro /usr/local/bin/$a; \
    done
# apiserver (6443). The Router data plane and bundled CRI listen on other
# ports once those layers land; document 6443 now, the stable default.
EXPOSE 6443
ENTRYPOINT ["init-pro"]
CMD ["server", "--bind-address", "127.0.0.1", "--https-listen-port", "6443"]
