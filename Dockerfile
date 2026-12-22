# Native build per architecture (CI runs amd64 and arm64 on matching runners).
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && echo '' > src/lib.rs && cargo build --release --locked && rm -rf src
COPY assets assets
COPY src src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked && strip target/release/uckprint

FROM debian:bookworm-slim
ARG UPGRADE_EPOCH=0
RUN apt-get update && apt-get -y upgrade && apt-get install -y --no-install-recommends ca-certificates tini ustreamer \
    && rm -rf /var/lib/apt/lists/*
# ustreamer is included so the same image can run the USB camera sidecar (entrypoint override).
COPY --from=build /src/target/release/uckprint /usr/local/bin/uckprint
COPY config.example.toml /etc/uckprint/config.example.toml
# uid 10001; serial devices need the host's dialout group (compose: group_add).
RUN useradd --system --uid 10001 --no-create-home --home-dir /data uckprint && mkdir -p /data && chown uckprint /data
USER 10001
VOLUME /data
EXPOSE 8080
ENV UCKPRINT_CONFIG=/etc/uckprint/config.toml
ENTRYPOINT ["tini", "--", "uckprint"]
CMD ["serve"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["uckprint", "health"]
