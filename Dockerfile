# Klipper MCU firmware, one build per deploy/klipper/firmware/<name>.config, served at /api/v1/firmware. The Klipper
# version must match the klippy host. `docker buildx build --target firmware-out --output type=local,dest=out .`
# writes the files locally.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim AS firmware
ARG KLIPPER_REF=v0.14.0
ARG KLIPPER_COMMIT=c9559fa04ec6b11fb1a9a1610903546319fcf310
RUN apt-get update && apt-get install -y --no-install-recommends \
      git ca-certificates make cpp python3 gcc-arm-none-eabi libnewlib-arm-none-eabi binutils-arm-none-eabi \
    && rm -rf /var/lib/apt/lists/*
RUN git clone --depth 1 --branch "$KLIPPER_REF" https://github.com/Klipper3d/klipper.git /klipper \
    && test "$(git -C /klipper rev-parse HEAD)" = "$KLIPPER_COMMIT"
COPY deploy/klipper/firmware /firmware-configs
RUN set -e; cd /klipper; version="$(git describe --tags --always)"; \
    for cfg in /firmware-configs/*.config; do \
      name="$(basename "$cfg" .config)"; out="/firmware/$name"; mkdir -p "$out"; \
      make clean >/dev/null; cp "$cfg" .config; make olddefconfig >/dev/null; make -j"$(nproc)" >/dev/null; \
      cp out/klipper.bin "$out/firmware.bin"; cp .config "$out/firmware.config"; \
      sha="$(sha256sum "$out/firmware.bin" | cut -d" " -f1)"; size="$(stat -c %s "$out/firmware.bin")"; \
      desc="$(head -n1 "$cfg" | sed "s/^# *//")"; \
      printf '{"name":"%s","description":"%s","klipper_version":"%s","sha256":"%s","size_bytes":%s}\n' \
        "$name" "$desc" "$version" "$sha" "$size" > "$out/info.json"; \
      cat "$out/info.json"; \
    done

FROM scratch AS firmware-out
COPY --from=firmware /firmware /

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
COPY assets assets
COPY src src
# Release version from CI (scripts/next-version.sh); empty for local builds, which report <Cargo.toml version>-dev.
ARG UCKPRINT_VERSION=
ENV UCKPRINT_VERSION=$UCKPRINT_VERSION
# Cache mounts keep cargo's registry and build directory in the (persistent) BuildKit builder between builds, so
# only what changed is recompiled. They are not part of any layer, hence the copy to /out.
ARG TARGETARCH
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-target-release-$TARGETARCH,target=/src/target,sharing=locked \
    cargo build --release --locked --target "$(cat /target)" \
    && mkdir -p /out/data && cp "target/$(cat /target)/release/uckprint" /out/uckprint

# CI: `docker build --target test .` runs formatting, lints and all tests natively.
FROM rust:1-bookworm AS test
RUN rustup component add clippy rustfmt
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-target-test,target=/src/target,sharing=locked \
    cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked

FROM gcr.io/distroless/cc-debian12:nonroot
ARG UCKPRINT_VERSION=
LABEL org.opencontainers.image.source=https://github.com/ruckc/uckprint \
      org.opencontainers.image.description="uckprint: 3D printer host with a job queue and API for uckslice" \
      org.opencontainers.image.version=$UCKPRINT_VERSION
COPY --from=build /out/uckprint /usr/local/bin/uckprint
COPY config.example.toml /etc/uckprint/config.example.toml
COPY --from=firmware /firmware /usr/share/uckprint/firmware
COPY --from=build --chown=10001:10001 /out/data /data
# Serial devices need the host's dialout group (compose: group_add).
USER 10001:10001
VOLUME /data
EXPOSE 8080
ENV UCKPRINT_CONFIG=/etc/uckprint/config.toml
ENTRYPOINT ["/usr/local/bin/uckprint"]
CMD ["serve"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/usr/local/bin/uckprint", "health"]
