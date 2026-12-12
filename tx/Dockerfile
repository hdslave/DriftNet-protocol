FROM alpine:3.23 AS builder
RUN apk add --no-cache build-base
WORKDIR /build
COPY tx/Makefile tx/spante-tx.c ./
RUN make

FROM alpine:3.23
COPY --from=builder /build/spante-tx /usr/local/bin/spante-tx
