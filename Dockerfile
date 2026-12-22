# Cross-compiles on the build machine's architecture (no emulation): `docker build --platform linux/arm64 .` on an
# amd64 runner produces the Pi image. The runtime stage has no RUN steps, so it never executes target-arch code.
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS build
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /target ;; \
      arm64) echo aarch64-unknown-linux-gnu > /target \
             && apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
             && rm -rf /var/lib/apt/lists/* ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac && rustup target add "$(cat /target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked --target "$(cat /target)" && rm -rf src
COPY assets assets
COPY src src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked --target "$(cat /target)" \
    && mkdir -p /out/data && cp "target/$(cat /target)/release/uckprint" /out/uckprint

# CI: `docker build --target test .` runs formatting, lints and all tests natively.
FROM rust:1-bookworm AS test
RUN rustup component add clippy rustfmt
WORKDIR /src
COPY . .
RUN cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked

FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source=https://github.com/ruckc/uckprint \
      org.opencontainers.image.description="uckprint: 3D printer host with a job queue and API for uckslice"
COPY --from=build /out/uckprint /usr/local/bin/uckprint
COPY config.example.toml /etc/uckprint/config.example.toml
COPY --from=build --chown=10001:10001 /out/data /data
# Serial devices need the host's dialout group (compose: group_add).
USER 10001:10001
VOLUME /data
EXPOSE 8080
ENV UCKPRINT_CONFIG=/etc/uckprint/config.toml
ENTRYPOINT ["/usr/local/bin/uckprint"]
CMD ["serve"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/usr/local/bin/uckprint", "health"]
