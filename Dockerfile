# syntax=docker/dockerfile:1
#
# One static switchman binary in a scratch image: no shell, no package
# manager, nothing to scan. The CA bundle is the only extra file, for HTTPS
# upstreams. Scratch has no shell, so the image carries no HEALTHCHECK; use
# an HTTP probe against /healthz from the orchestrator instead.
#
# @joestump-agent 12/25/2026 - Added with the metrics and health endpoints.
# @joestump 12/28/2026 - Build amd64 only; the image is published for amd64.

FROM --platform=$BUILDPLATFORM rust:1.96-alpine AS build
# @review-agent 12/29/2026 - zig rides along as the cross toolchain for the
# arm64 half: Alpine has no aarch64 musl gcc (gcc-cross-embedded is
# bare-metal only), and zig carries a per-target musl sysroot, so
# `zig cc -target aarch64-linux-musl` is a drop-in cross compiler.
RUN apk add --no-cache musl git zig
WORKDIR /src
ARG TARGETARCH
RUN case "${TARGETARCH}" in \
      amd64) echo x86_64-unknown-linux-musl > /rust-target ;; \
      arm64) echo aarch64-unknown-linux-musl > /rust-target ;; \
      *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac
RUN rustup target add "$(cat /rust-target)"
# cc-rs reads CC_<triple-with-underscores> and cargo reads the matching
# CARGO_TARGET_*_LINKER; on amd64 these sit inert and the host gcc is used.
ENV CC_aarch64_unknown_linux_musl="zig cc -target aarch64-linux-musl" \
    CXX_aarch64_unknown_linux_musl="zig c++ -target aarch64-linux-musl" \
    AR_aarch64_unknown_linux_musl="zig ar" \
    RANLIB_aarch64_unknown_linux_musl="zig ranlib" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="zig cc -target aarch64-linux-musl"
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
