FROM rust:1.92-alpine3.23 AS builder
# No ALSA/JACK dev packages: the container build has no `live` feature, so
# cpal never compiles here (file + null sinks only).
RUN apk add --no-cache build-base
WORKDIR /build
COPY rx/ ./rx/
ENV CARGO_TARGET_DIR=/build/target
ARG BUILD_FLAGS=--release
ARG BUILD_TYPE=release
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/build/target \
    mkdir -p /out && cargo build --locked $BUILD_FLAGS --manifest-path rx/Cargo.toml && \
    cp target/$BUILD_TYPE/driftnet-rx /out/

FROM alpine:3.23
COPY --from=builder /out/driftnet-rx /usr/local/bin/driftnet-rx
