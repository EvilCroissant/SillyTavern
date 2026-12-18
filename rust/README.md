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

The desktop entry point uses Electron with a Rust server in global mode. Build the server first, install the frontend shell, and pass additional server arguments after `--`.

```sh
cargo build --locked --release --manifest-path rust/Cargo.toml
npm ci --prefix src/electron
npm run start:electron -- --width 900 --height 640
```

The optional Rust launcher locates the same Electron application under `src/electron/`. Install the desktop and server executables alongside each other when packaging. See [server plugins](PLUGINS.md) for plugin dependencies.

```sh
cargo run --locked --release --manifest-path rust/desktop/Cargo.toml -- --width 900 --height 640
```

## Containers

```sh
docker compose -f docker/docker-compose.yml up --build
```

For a standalone container, build the image at the repository root and bind the published port to the local machine.

```sh
docker build -t sillytavern:rebuild .
docker run --rm -p 127.0.0.1:8000:8000 -v tavern-config:/home/node/app/config -v tavern-data:/home/node/app/data sillytavern:rebuild
```

With `whitelistDockerHosts` enabled, the server resolves `host.docker.internal` and `gateway.docker.internal`. With the default loopback whitelist on a Linux Docker bridge, it also detects the private IPv4 gateway on the container's virtual Ethernet interface and allows that single address. A custom `whitelist` skips route detection. Set `whitelistDockerHosts: false` to use only the configured addresses. Configure these entries in `config.yaml`.

### Switching an existing develop installation

Keep the same Compose project, hostname, ports, environment and volume sources. Once the rebuild image is published, change the image tag from `develop` to `rebuild` and recreate the service with `docker compose up -d --no-build --pull always sillytavern`. Run one server at a time on the data directory. Switch the tag back to `develop` and recreate the service to roll back.

The image uses `/home/node/app` as its working directory. The existing `config`, `data`, `plugins`, `backups` and `public/scripts/extensions/third-party` mounts remain at their original paths. `/app` also points to this directory. The server reads existing YAML in place and fills missing defaults in memory. The data volume contains the account store, browser login signing key and user profiles. A stable hostname preserves the cookie name. Expired logins still require authentication.

The entrypoint honors Docker `--user` and `PUID`/`PGID`. By default it uses the owner of `data/_storage` or, for a new installation, `data`. This includes UID 0 for root-owned installations. The old Compose command `node src/healthcheck.js` invokes the Rust heartbeat check through a dedicated shell entry point. Browser extensions use the original folders. The image bundles Deno and Express for [JavaScript server plugins](PLUGINS.md). The Rust server starts the plugin runtime only when server plugins are enabled and installed.

Test both directions with disposable volumes and two locally available images.

```sh
python3 docker/test-image-switch.py --develop ghcr.io/evilcroissant/sillytavern:develop --rebuild sillytavern:rebuild
```

## Verification

```sh
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path rust/Cargo.toml
```

`runtime.rs` runs a copied binary with an empty executable search path and disposable user data. `server_plugins.rs` exercises CommonJS and ES module plugins. Install the [plugin dependencies](PLUGINS.md) before running it. The optional HTTP comparison uses a temporary detached checkout of `origin/develop`, Python 3, Git, Node, npm and OpenSSL. The reference dependencies are installed in the checkout. A preinstalled reference dependency tree can be supplied with `--node-modules PATH`.

```sh
python3 rust/tests/parity.py
python3 rust/tests/parity.py --lazy-characters
```

The server serves the checked-in browser bundle. To refresh that asset after changing browser dependencies, run `npm ci` and `npm run build:ui` at the repository root. Browser tests use the separate manifest in `tests/`. Set `ST_BASE_URL` to a running test instance and `ST_TEST_DATA_ROOT` to its disposable profile root for the custom provider scenarios.
