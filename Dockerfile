# syntax=docker/dockerfile:1
#
# One static switchman binary in a scratch image: no shell, no package
# manager, nothing to scan. The CA bundle is the only extra file, for HTTPS
# upstreams. Scratch has no shell, so the image carries no HEALTHCHECK; use
# an HTTP probe against /healthz from the orchestrator instead.
#
# @joestump-agent 12/25/2026 - Added with the metrics and health endpoints.
# @joestump 12/28/2026 - Build amd64 only; the image is published for amd64.

FROM rust:1.96-alpine AS build
RUN apk add --no-cache musl git
WORKDIR /src
RUN rustup target add x86_64-unknown-linux-musl
COPY . .
RUN cargo build --release --locked -p switchman --target x86_64-unknown-linux-musl

FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/target/*/release/switchman /usr/local/bin/switchman
USER 65532:65532
# No RUST_LOG here: it overrides log.level, which would then do nothing.
ENV SWITCHMAN_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/switchman"]
