# syntax=docker/dockerfile:1
#
# One static switchman binary in a scratch image: no shell, no package
# manager, nothing to scan. The CA bundle is the only extra file, for HTTPS
# upstreams. Scratch has no shell, so the image carries no HEALTHCHECK; use
# an HTTP probe against /healthz from the orchestrator instead.
#
# @joestump-agent 12/25/2026 - Added with the metrics and health endpoints.

FROM --platform=$BUILDPLATFORM rust:1.96-alpine AS build
RUN apk add --no-cache musl git
WORKDIR /src
ARG TARGETARCH
RUN case "${TARGETARCH}" in \
      amd64) echo x86_64-unknown-linux-musl > /rust-target ;; \
      arm64) echo aarch64-unknown-linux-musl > /rust-target ;; \
      *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac
RUN rustup target add "$(cat /rust-target)"
COPY . .
RUN cargo build --release --locked -p switchman --target "$(cat /rust-target)"

FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/target/*/release/switchman /usr/local/bin/switchman
USER 65532:65532
# No RUST_LOG here: it overrides log.level, which would then do nothing.
ENV SWITCHMAN_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/switchman"]
