# Native server plugins

Set `enableServerPlugins: true` in `config.yaml` and restart the server. Each
plugin runs as a child process with the server account's permissions and its
own directory as its working directory.

```sh
rust/target/release/sillytavern-rebuild plugins install <git-url>
rust/target/release/sillytavern-rebuild plugins update
```

Installation uses the lowercased repository name as the plugin ID. IDs accept
`a-z`, digits, `_` and `-`. Ship an executable at `plugins/<id>/plugin`
(`plugin.exe` on Windows) or a Cargo project with a binary target named
`plugin`. For source installs the manager runs `cargo build --release --bin
plugin --target-dir target` and launches `target/release/plugin`. You can also
place a prebuilt executable directly in the plugin directory.

Updates use system Git to fast-forward the current tracking branch and rebuild
changed sources. Restart after a manual update. Set
`enableServerPluginsAutoUpdate: false` to skip updates at startup.

## Process protocol

1. Read one line of JSON from stdin. The `init` event includes `id`, `mount`,
   `configPath`, `dataRoot`, `commandLineArgs` and a private `token`.
2. Bind HTTP on `127.0.0.1:0`. Within ten seconds print one JSON line containing
   the assigned port, for example `{"port":43210}`, and flush stdout. Send
   logs to stderr. Keep reading stdin for the `server-started` event with the
   server's public `url`.
3. Verify `X-SillyTavern-Plugin-Host-Token` against the startup token on every
   request. The host performs login and CSRF checks, then forwards the original
   `/api/plugins/<id>` path, query, method and body. Streaming responses and
   redirects pass through. The host replaces incoming `X-SillyTavern-Plugin-Host-*`
   headers and removes them from responses. `Profile` contains Base64-encoded
   JSON with `handle`, `name`, `admin`, `created` and `enabled`. `Secure` indicates
   TLS. `Peer` and `Session-Version` are supplied when available.
4. On stdin EOF, close the listener, finish cleanup and exit. The host waits up
   to three seconds before terminating the child.

Run `cargo test --locked --manifest-path rust/Cargo.toml --test native_plugins`
to exercise installation, updates and HTTP forwarding with the
[Rust fixture](tests/fixtures/plugin.rs).
