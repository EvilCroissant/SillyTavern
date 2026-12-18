//! Exercise the installed binary and real plugin processes entirely in a temporary tree.
use std::{env, fs, net::TcpListener, path::Path, process::Stdio, time::Duration};

use reqwest::{Client, Response, header, redirect};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn revision(source: &Path, version: &str) -> Result<()> {
    fs::write(source.join("revision"), version)?;
    let repo = git2::Repository::open(source)?;
    let mut index = repo.index()?;
    for file in ["package.json", "plugin.cjs", "revision"] {
        index.add_path(Path::new(file))?;
    }
    let tree = repo.find_tree(index.write_tree()?)?;
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid")?;
    let previous = repo
        .head()
        .ok()
        .map(|head| head.peel_to_commit())
        .transpose()?;
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        version,
        &tree,
        &previous.iter().collect::<Vec<_>>(),
    )?;
    Ok(())
}

fn server(root: &Path) -> Command {
    let mut cmd = Command::new(root.join(format!("server{}", env::consts::EXE_SUFFIX)));
    cmd.current_dir(root).kill_on_drop(true);
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("SILLYTAVERN_") {
            cmd.env_remove(key);
        }
    }
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../node_modules/deno");
    let path = env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(runtime).chain(env::split_paths(&path));
    cmd.env("PATH", env::join_paths(paths).unwrap());
    cmd
}

fn cookies(response: &Response) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|cookie| cookie.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ")
}

#[tokio::test]
async fn javascript_plugin_install_update_and_lifecycle() -> Result<()> {
    // Resolve Express from the same dependency tree as the packaged server.
    let temp = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")))?;
    let root = temp.path();
    let binary = env!("CARGO_BIN_EXE_sillytavern-rebuild");
    fs::copy(
        binary,
        root.join(format!("server{}", env::consts::EXE_SUFFIX)),
    )?;
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("public/index.html"), "")?;
    fs::create_dir_all(root.join("default/content/errors"))?;
    fs::copy("../default/config.yaml", root.join("default/config.yaml"))?;
    fs::write(root.join("default/content/index.json"), "[]")?;
    for entry in fs::read_dir("../default/content/errors")? {
        let entry = entry?;
        fs::copy(
            entry.path(),
            root.join("default/content/errors").join(entry.file_name()),
        )?;
    }
    fs::create_dir_all(root.join("src/middleware"))?;
    fs::copy(
        "../src/middleware/routeErrors.js",
        root.join("src/middleware/routeErrors.js"),
    )?;
    for file in ["plugin-loader.js", "constants.js", "server-events.js"] {
        fs::copy(Path::new("../src").join(file), root.join("src").join(file))?;
    }
    fs::copy("../package.json", root.join("package.json"))?;
    let source = root.join("Plugin-Example");
    git2::Repository::init(&source)?;
    fs::write(source.join("package.json"), r#"{"main":"plugin.cjs"}"#)?;
    fs::write(
        source.join("plugin.cjs"),
        include_str!("fixtures/plugin.cjs"),
    )?;
    revision(&source, "first")?;
    let install = || {
        let mut cmd = server(root);
        cmd.args(["plugins", "install"]).arg(&source);
        cmd
    };
    assert!(install().status().await?.success());
    assert!(!install().output().await?.status.success());
    revision(&source, "second")?;
    assert!(
        server(root)
            .args(["plugins", "update"])
            .status()
            .await?
            .success()
    );
    let plugin = root.join("plugins/Plugin-Example");
    fs::write(
        root.join("plugins/broken.cjs"),
        "throw new Error('broken plugin')",
    )?;
    fs::write(
        root.join("plugins/other.mjs"),
        r#"
        export default {
            info: {id:'other',name:'other',description:''},
            init(router) { router.get('/', (_req, res) => res.json({id:'other'})); }
        };
    "#,
    )?;
    let fallback = root.join("plugins/fallback");
    fs::create_dir(&fallback)?;
    fs::write(
        fallback.join("package.json"),
        r#"{"main":"missing.js","type":"commonjs"}"#,
    )?;
    fs::write(
        fallback.join("index.js"),
        r#"
        module.exports = {
            info: {id:'fallback',name:'fallback',description:''},
            init(router) { router.get('/', (_req, res) => res.sendStatus(204)); }
        };
    "#,
    )?;
    revision(&source, "third")?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let mut child = server(root)
        .args([
            "--desktop",
            "--host",
            "127.0.0.1",
            "--bundle",
            "public/index.html",
            "--port",
        ])
        .arg(port.to_string())
        .env("SILLYTAVERN_ENABLESERVERPLUGINS", "true")
        .env("SILLYTAVERN_ENABLESERVERPLUGINSAUTOUPDATE", "true")
        .env("SILLYTAVERN_ENABLEUSERACCOUNTS", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut log = BufReader::new(child.stdout.take().unwrap()).lines();
    let url = timeout(Duration::from_secs(20), async {
        while let Some(line) = log.next_line().await? {
            if let Some(url) = line.strip_prefix("SILLYTAVERN_READY=") {
                return Ok::<_, std::io::Error>(url.trim_end_matches('/').to_owned());
            }
        }
        Err(std::io::Error::other("Server exited before ready"))
    })
    .await??;
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    let base = format!("{url}/api/plugins");
    let echo = format!("{base}/fixture/echo/caf%C3%A9?x=1&x=2");
    assert_eq!(client.get(&echo).send().await?.status(), 403);
    let token = client.get(format!("{url}/csrf-token")).send().await?;
    let anonymous = cookies(&token);
    let token: Value = token.json().await?;
    let csrf = token["token"].as_str().unwrap();
    let login = client
        .post(format!("{url}/api/users/login"))
        .header(header::COOKIE, anonymous)
        .header("x-csrf-token", csrf)
        .json(&json!({"handle":"default-user", "password":""}))
        .send()
        .await?
        .error_for_status()?;
    let cookie = cookies(&login);
    let get = |path: &str| {
        client
            .get(format!("{base}/{path}"))
            .header(header::COOKIE, &cookie)
    };
    let post = || client.post(&echo).header(header::COOKIE, &cookie);
    assert_eq!(post().send().await?.status(), 403);
    let response = post()
        .header("x-csrf-token", csrf)
        .header("x-sillytavern-plugin-host-token", "spoofed")
        .header("x-sillytavern-plugin-host-profile", "spoofed")
        .header("x-sillytavern-plugin-host-extra", "spoofed")
        .json(&json!({"text":"测试"}))
        .send()
        .await?;
    assert_eq!(response.status(), 201);
    assert!(
        !response
            .headers()
            .contains_key("x-sillytavern-plugin-host-internal")
    );
    let updated = cookies(&response);
    let reply: Value = response.json().await?;
    assert_eq!(reply["word"], "café");
    assert_eq!(reply["query"]["x"], json!(["1", "2"]));
    assert_eq!(reply["body"], json!({"text":"测试"}));
    assert_eq!(reply["base"], "/api/plugins/fixture");
    assert_eq!(reply["handle"], "default-user");
    assert_eq!(reply["chats"], "chats");
    assert_eq!(reply["revision"], "third");
    assert_eq!(reply["url"], format!("{url}/"));
    assert!(reply["extra"].is_null());
    let session = client
        .get(format!("{base}/fixture/session"))
        .header(header::COOKIE, updated)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(session["marker"], "written");
    assert_eq!(get("fallback").send().await?.status(), 204);
    let other = get("other").send().await?.json::<Value>().await?;
    assert_eq!(other["id"], "other");
    for path in ["broken", "missing", "fixture-prefix"] {
        assert_eq!(get(path).send().await?.status(), 404);
    }
    let rejected = get("fixture/rejected").send().await?;
    assert_eq!(rejected.status(), 500);
    assert_eq!(rejected.text().await?, "Internal Server Error");
    let redirect = get("fixture/redirect").send().await?;
    assert_eq!(redirect.status(), 307);
    assert_eq!(redirect.headers()[header::LOCATION], "/login");
    let mut stream = get("fixture/events").send().await?;
    assert_eq!(stream.chunk().await?.unwrap(), "data: first\n\n");
    fs::write(plugin.join("continue"), "")?;
    assert_eq!(stream.text().await?, "data: second\n\n");
    drop(child.stdin.take());
    assert!(
        timeout(Duration::from_secs(6), child.wait())
            .await??
            .success()
    );
    assert_eq!(fs::read_to_string(plugin.join("stopped"))?, "fixture");
    Ok(())
}
