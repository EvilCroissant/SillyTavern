FROM rust:1-trixie AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends cmake libssl-dev pkg-config && rm -rf /var/lib/apt/lists/*
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY public/img/ai4.png public/img/ai4.png
COPY rust/src rust/src
COPY rust/vendor rust/vendor
ARG TARGETARCH
RUN --mount=type=cache,id=registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,target=/root/.cache \
    --mount=type=cache,id=server-${TARGETARCH},target=/build/rust/target,sharing=locked \
    touch rust/src/main.rs && \
    cargo build --locked --release --manifest-path rust/Cargo.toml && \
    cp rust/target/release/sillytavern-rebuild /build/

FROM denoland/deno:bin-2.9.9 AS deno

FROM node:24-trixie-slim AS plugin-deps
WORKDIR /build
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --ignore-scripts --omit=dev --omit=optional --no-audit --no-fund
COPY --from=deno /deno node_modules/deno/deno
RUN version=$(node -p "require('./node_modules/deno/package.json').version") && \
    node_modules/deno/deno --version | grep -F "deno $version "

FROM debian:trixie-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates git gosu libssl3t64 libstdc++6 tini && rm -rf /var/lib/apt/lists/* && \
    groupadd --gid 1000 node && useradd --uid 1000 --gid node --create-home node
WORKDIR /home/node/app
COPY --from=builder /build/sillytavern-rebuild /usr/local/bin/
ENV NODE_ENV=production \
    SILLYTAVERN_HEARTBEATINTERVAL=30 \
    SILLYTAVERN_BROWSERLAUNCH_ENABLED=false
COPY public public
COPY default default
COPY src/tokenizers src/tokenizers
COPY --from=plugin-deps /build/node_modules node_modules
COPY package.json ./
COPY src/plugin-loader.js src/constants.js src/server-events.js src/server-directory.js src/
COPY src/middleware/routeErrors.js src/middleware/
COPY plugins/package.json plugins/
COPY rust/vendor/frontend rust/vendor/frontend
COPY --chmod=755 docker/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
# Allow custom container UIDs to traverse the home directory to reach the app.
RUN chmod 0711 /home/node && \
    mkdir -p config data plugins backups public/scripts/extensions/third-party && \
    ln -s config/config.yaml config.yaml && \
    ln -s /home/node/app /app && \
    ln -s docker-entrypoint.sh /usr/local/bin/node && \
    chown node:node config data plugins backups public/scripts/extensions/third-party && \
    sillytavern-rebuild --version
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s CMD ["sillytavern-rebuild", "--config-path", "/home/node/app/config.yaml", "--healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
