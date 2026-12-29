# syntax=docker/dockerfile:1

# zeta-gate image. Every stage runs on the build host's own architecture
# (arm64 on the Dokploy host, amd64 elsewhere); nothing is cross-compiled.
#
#   docker build -t zeta-gate .
#   docker run --env-file .env -v zeta-gate-data:/data -p 127.0.0.1:8080:8080 zeta-gate

# cargo-chef on top of rust:1.99.1-slim-trixie, used by every build stage.
# Keep the Rust version equal to rust-toolchain.toml. That file stays out of
# the build context (.dockerignore): this tag already pins the compiler, and
# the file may make rustup download the extra components it lists.
ARG CHEF_IMAGE=lukemathwalker/cargo-chef:0.1.78-rust-1.99.1-slim-trixie
# glibc, libgcc and CA certificates; no shell or package manager.
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot

FROM ${CHEF_IMAGE} AS chef
WORKDIR /app
ENV CARGO_TERM_COLOR=never

# The recipe lists only manifests and target names, so it changes when the
# dependencies change, not when the source does.
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
# Two rustc jobs keep peak memory low enough for a small ARM64 VPS; a bigger
# machine can pass --build-arg CARGO_BUILD_JOBS=8. Cargo reads it from the
# environment, and an ARG is visible to RUN only while this stage builds.
ARG CARGO_BUILD_JOBS=2
COPY --from=planner /app/recipe.json recipe.json
# Dependencies only, with the same profile, lockfile and target as the real
# build below; this layer is reused until the recipe changes.
RUN cargo chef cook --release --locked --bin zeta-gate --recipe-path recipe.json
COPY . .
# --bin zeta-gate builds only the production binary: the lab binary (feature
# "lab") is neither built nor shipped. /out/data becomes the empty /data
# mount point, owned by uid 10001 like the production volume.
RUN cargo build --release --locked --bin zeta-gate \
 && install -D -m 0755 target/release/zeta-gate /out/zeta-gate \
 && install -d -o 10001 -g 10001 /out/data

FROM ${RUNTIME_IMAGE}
COPY --from=builder /out/zeta-gate /usr/local/bin/zeta-gate
# Docker copies this owner into a new named volume on its first mount, so
# SQLite can create gate.db there without root.
COPY --from=builder --chown=10001:10001 /out/data /data
# Override the :nonroot default (65532): existing volumes belong to 10001.
USER 10001:10001
# Fewer glibc malloc arenas keep the resident set small on a mostly
# single-threaded runtime (measured better than mimalloc for this bot).
ENV MALLOC_ARENA_MAX=2
# Bound local thumbnail inference independently of the host CPU count.
ENV RTEN_NUM_THREADS=1
VOLUME ["/data"]
EXPOSE 8080
# There is no shell or curl here: the binary's own subcommand GETs
# http://127.0.0.1:$WEB_PORT/healthz (8080 by default) and exits non-zero on failure.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD ["/usr/local/bin/zeta-gate", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/zeta-gate"]
CMD ["run"]
