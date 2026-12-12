FROM rust:1.92-alpine3.23 AS builder
RUN apk add --no-cache build-base
WORKDIR /build
COPY rx/ ./rx/
ENV CARGO_TARGET_DIR=/build/target
ARG BUILD_FLAGS=--release
ARG BUILD_TYPE=release
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/build/target \
    mkdir -p /out && cargo build $BUILD_FLAGS --manifest-path rx/Cargo.toml && \
    cp target/$BUILD_TYPE/spante-rx /out/

FROM alpine:3.23
COPY --from=builder /out/spante-rx /usr/local/bin/spante-rx
