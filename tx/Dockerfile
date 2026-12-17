FROM alpine:3.23 AS builder
RUN apk add --no-cache build-base
WORKDIR /build
COPY tx/Makefile tx/driftnet-tx.c ./
RUN make

FROM alpine:3.23
COPY --from=builder /build/driftnet-tx /usr/local/bin/driftnet-tx
