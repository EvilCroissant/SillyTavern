# Server plugins

Keep the existing `plugins/` directory and `enableServerPlugins` setting when switching images. The Docker mount is `/home/node/app/plugins`. The Rust server starts one Deno process when plugins are enabled and installed. Plugins run with the server account's permissions.

For a source checkout, install the pinned dependencies from the repository root. Docker builds already include these files.

```sh
npm ci --ignore-scripts
node node_modules/deno/install.cjs
```

For a packaged installation include `package.json`, the target platform's production `node_modules/`, `plugins/package.json`, `src/plugin-loader.js`, `src/constants.js`, `src/server-directory.js`, `src/server-events.js` and `src/middleware/routeErrors.js` alongside the regular assets. Node.js is used during dependency installation. The running image uses the bundled Deno executable.

```sh
rust/target/release/sillytavern-rebuild plugins install <git-url>
rust/target/release/sillytavern-rebuild plugins update
```

Restart after a manual installation or update. `enableServerPluginsAutoUpdate` controls Git updates during startup.

## Plugin interface

The loader accepts `.js`, `.cjs`, `.mjs` files and packages. In each directory it tries `package.json`'s `main`, then `index.js`, `index.cjs` and `index.mjs`. The plugin exports `info` with `id`, `name` and `description`, an `init(router)` function and an optional `exit()` function. The ID determines the route under `/api/plugins/<id>`. The router is an Express 4 router. Plugins can subscribe to `process.serverEvents` for `server-started`.

Plugins that import internal files from the former server, use native Node add-ons, or rely on additional unbundled npm dependencies require individual verification. The router receives the authenticated profile, user directories and session.

Run `cargo test --locked --manifest-path rust/Cargo.toml --test server_plugins` to check installation, updates, route registration, sessions, streaming and shutdown.
