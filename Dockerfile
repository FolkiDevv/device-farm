# syntax=docker/dockerfile:1
#
# The broker image: the `farm-broker` binary and the device templates from
# `jobs/`. Everything about a real installation (Nomad address, tokens,
# template variables) comes from the environment and mounted files at runtime;
# see README.md.

ARG RUST_VERSION=1.99.1
ARG DEBIAN_RELEASE=trixie

FROM rust:${RUST_VERSION}-slim-${DEBIAN_RELEASE} AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p farm-broker --bin farm-broker \
    && cp target/release/farm-broker /usr/local/bin/farm-broker

FROM debian:${DEBIAN_RELEASE}-slim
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
