# Insightfy as an image: one static binary (musl) on `scratch`, plus the root
# certificates for a ClickHouse reached over HTTPS.
#   docker build -t insightfy .
# It runs as an unprivileged user and writes only under /data (the spool and
# the live visits), so the root filesystem can be read-only.
FROM rust:1.100-alpine AS build
RUN apk add --no-cache musl-dev ca-certificates cmake make perl g++
WORKDIR /src
COPY . .
ARG JOBS=4
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -j "$JOBS" -p insightfy \
 && cp target/release/insightfy /insightfy
RUN mkdir -p /out/data && chown 65532:65532 /out/data

FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /insightfy /insightfy
COPY --from=build --chown=65532:65532 /out/data /data
ENV INSIGHTFY_LISTEN=0.0.0.0:7225 INSIGHTFY_SPOOL_DIR=/data/spool SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
WORKDIR /data
USER 65532:65532
EXPOSE 7225
VOLUME ["/data"]
# Healthy means the process answers. It stays healthy while ClickHouse is
# away, because it keeps collecting; `healthcheck --strict` is the check
# that also wants ClickHouse.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/insightfy", "healthcheck"]
ENTRYPOINT ["/insightfy"]
