FROM rust:1-trixie AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends cmake libssl-dev pkg-config && rm -rf /var/lib/apt/lists/*
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY public/img/ai4.png public/img/ai4.png
COPY rust/src rust/src
COPY rust/vendor rust/vendor
RUN cargo build --locked --release --manifest-path rust/Cargo.toml

FROM debian:trixie-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates git gosu libssl3t64 libstdc++6 tini && rm -rf /var/lib/apt/lists/* && \
    groupadd --gid 1000 tavern && useradd --uid 1000 --gid tavern --create-home tavern
WORKDIR /app
COPY --from=builder /build/rust/target/release/sillytavern-rebuild /usr/local/bin/
ENV SILLYTAVERN_HEARTBEATINTERVAL=30 \
    SILLYTAVERN_BROWSERLAUNCH_ENABLED=false
COPY public public
COPY default default
COPY src/tokenizers src/tokenizers
COPY rust/vendor/frontend rust/vendor/frontend
COPY --chmod=755 docker/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN mkdir -p config data plugins backups public/scripts/extensions/third-party && \
    chown tavern:tavern config data plugins backups public/scripts/extensions/third-party && \
    sillytavern-rebuild --version
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s CMD ["sillytavern-rebuild", "--config-path", "/app/config/config.yaml", "--healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
