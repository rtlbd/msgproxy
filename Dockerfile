# syntax=docker/dockerfile:1
#
# msgproxy: one static-ish binary on distroless (glibc, CA certificates, non-root, no shell).
# Base images are pinned by digest; bump tag and digest together.

FROM rust:1.100-slim-trixie@sha256:3b199fd6db7d709274df56565b8f4003f9e30d7bfcff9d53148c86053b7855e2 AS build
WORKDIR /src
# rust-toolchain.toml pins the exact toolchain; rustup installs it on first use.
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked \
    && install -D -m 0755 target/release/msgproxy /out/msgproxy

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2
LABEL org.opencontainers.image.title="msgproxy" \
      org.opencontainers.image.description="Routes WhatsApp messages to healthy wa-gateway sessions" \
      org.opencontainers.image.source="https://github.com/rtlbd/msgproxy"
COPY --from=build /out/msgproxy /usr/local/bin/msgproxy
ENV MSGPROXY_CONFIG=/etc/msgproxy/config.toml \
    MSGPROXY_LOG_FORMAT=json
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/msgproxy", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/msgproxy"]
CMD ["serve"]
