# SillyTavern Rust

Run these commands from the repository root with stable Rust, a C/C++ toolchain, CMake, pkg-config and OpenSSL development libraries installed. Cargo resolves dependencies from `rust/Cargo.lock`. The first build downloads the ONNX Runtime archive for the target architecture.

```sh
cargo build --locked --release --manifest-path rust/Cargo.toml
./rust/target/release/sillytavern-rebuild --help
./rust/target/release/sillytavern-rebuild --port 8000
```

`./start.sh` and `Start.bat` use the packaged executable beside the script when present. In a source checkout they use Cargo. The server discovers its assets by searching the directories above its executable and then the current directory. Copy `public/`, `default/`, `src/tokenizers/` and `rust/vendor/frontend/` with the binary when packaging it. Keep the directory structure intact.

## Configuration and data

`init` creates the configuration and data directory. Starting the server also initializes them. Relative data paths resolve against the application root. The default configuration path is `config.yaml` in the working directory. `--global` uses the platform application directory. CLI flags take precedence over `SILLYTAVERN_*` variables and YAML. Configuration names use uppercase letters with dots converted to underscores, for example `SILLYTAVERN_BROWSERLAUNCH_ENABLED=false`.

```sh
./rust/target/release/sillytavern-rebuild init --config-path config/config.yaml
./rust/target/release/sillytavern-rebuild --config-path config/config.yaml --data-root ./data
./rust/target/release/sillytavern-rebuild --config-path config/config.yaml --healthcheck
```

Pass the same configuration and data directory to the health check. A positive `heartbeatInterval` enables heartbeat checks. With the server stopped, `recover <handle>` enables an existing account and reads a new password from stdin. An empty line clears the password. An EOF with no input cancels the operation.

Profiles retain the existing PNG character cards, JSONL chats, account records, world books, presets, settings and vector indexes. Store local model files under `data/models/<model>` or configure an absolute model directory. Downloads use `data/_cache`. Use `SILLYTAVERN_EXTRA_CA_CERTS` for an additional PEM bundle and `SILLYTAVERN_USE_ENV_PROXY=1` for the translation speech client. Configure `requestProxy` for provider requests.

## Desktop

Build the server first. The optional desktop launcher uses the platform WebView. Linux builds require GTK 3 and WebKitGTK 4.1 development packages. Windows uses WebView2. Each desktop launch starts its own Rust server in global mode. Pass server options after `--`.

```sh
cargo run --locked --release --manifest-path rust/desktop/Cargo.toml -- --width 900 --height 640
```

For distribution, place `sillytavern-desktop` and `sillytavern-rebuild` in the same directory with the assets. Browser extensions continue to run in the page. Server plugins use the [native process protocol](PLUGINS.md).

## Containers

```sh
docker compose -f docker/docker-compose.yml up --build
```

For a standalone container, build the image at the repository root and bind the published port to the local machine.

```sh
docker build -t sillytavern:rebuild .
docker run --rm -p 127.0.0.1:8000:8000 -v tavern-config:/app/config -v tavern-data:/app/data sillytavern:rebuild
```

With `whitelistDockerHosts` enabled, the server resolves `host.docker.internal` and `gateway.docker.internal`. With the default loopback whitelist on a Linux Docker bridge, it also detects the private IPv4 gateway on the container's virtual Ethernet interface and allows that single address. A custom `whitelist` skips route detection. Set `whitelistDockerHosts: false` to use only the configured addresses. Configure these entries in `config.yaml`.

The image uses `/app` as its application root. The Compose file mounts configuration, data, server plugins and browser extensions from `docker/`. The entrypoint uses UID and GID 1000 by default and accepts `PUID` and `PGID`. Use precompiled server plugins in the runtime image. Building plugins from source requires Cargo and a native toolchain.

## Verification

```sh
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path rust/Cargo.toml
```

`runtime.rs` runs a copied binary with an empty executable search path and disposable user data. `native_plugins.rs` builds its fixture from local Rust sources. The optional HTTP comparison uses a temporary detached checkout of `develop`, Python 3, Git, Node, npm and OpenSSL. The reference dependencies are installed in the checkout. A preinstalled reference dependency tree can be supplied with `--node-modules PATH`.

```sh
python3 rust/tests/parity.py
python3 rust/tests/parity.py --lazy-characters
```

The server serves the checked-in browser bundle. To refresh that asset after changing browser dependencies, run `npm ci` and `npm run build:ui` at the repository root. Browser tests use the separate manifest in `tests/`. Set `ST_BASE_URL` to a running test instance and `ST_TEST_DATA_ROOT` to its disposable profile root for the custom provider scenarios.
