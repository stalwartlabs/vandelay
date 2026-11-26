FROM --platform=$BUILDPLATFORM alpine:3.24 AS rootfs
RUN apk add --no-cache ca-certificates \
    && echo "nobody:x:65534:65534:nobody:/:/sbin/nologin" > /etc/passwd.minimal

FROM rust:1.100-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /usr/src/vandelay
COPY . .
RUN cargo build --release --locked

FROM scratch AS runtime
COPY --from=rootfs /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=rootfs /etc/passwd.minimal /etc/passwd
USER nobody
WORKDIR /data
ENTRYPOINT ["/vandelay"]

FROM runtime AS release
ARG TARGETARCH
COPY --from=dist ${TARGETARCH}/vandelay /vandelay

FROM runtime AS source
COPY --from=builder /usr/src/vandelay/target/release/vandelay /vandelay
