# syntax=docker/dockerfile:1
#
# The broker image: the `farm-broker` binary and the device templates from
# `jobs/`. Everything about a real installation (Nomad address, tokens,
# template variables) comes from the environment and mounted files at runtime;
# see README.md.

# Base images, pinned by digest: update a tag and its digest together.
ARG RUST_IMAGE=rust:1.99.1-slim-trixie@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7
ARG DEBIAN_IMAGE=debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p farm-broker --bin farm-broker \
    && cp target/release/farm-broker /usr/local/bin/farm-broker

FROM ${DEBIAN_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/farm-broker /usr/local/bin/farm-broker
# Top-level templates only: `jobs/testing/` holds test devices.
COPY jobs/*.nomad.hcl /usr/share/farm-broker/jobs/
ENV FARM_TEMPLATES_DIR=/usr/share/farm-broker/jobs \
    FARM_LISTEN=0.0.0.0:8080
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/farm-broker"]
