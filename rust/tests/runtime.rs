//! Verify the installed server with only its runtime assets and an empty PATH.
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use std::{env, fs, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(root.join(format!("server{}", env::consts::EXE_SUFFIX)));
    cmd.current_dir(root)
        .kill_on_drop(true)
        .env("PATH", root.join("empty"));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("SILLYTAVERN_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(["--config-path", "settings/config.yaml"]);
    cmd
}

#[tokio::test]
async fn standalone_runtime() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::copy(
        env!("CARGO_BIN_EXE_sillytavern-rebuild"),
        root.join(format!("server{}", env::consts::EXE_SUFFIX)),
    )?;
    for name in [
        "public/index.html",
        "src/tokenizers/gemma.model",
        "rust/vendor/frontend/lib.js",
        "default/config.yaml",
    ] {
        let destination = root.join(name);
        fs::create_dir_all(destination.parent().unwrap())?;
        fs::copy(Path::new("..").join(name), destination)?;
    }
    fs::create_dir_all(root.join("default/content/errors"))?;
    fs::write(root.join("default/content/index.json"), "[]")?;
    for entry in fs::read_dir("../default/content/errors")? {
        let entry = entry?;
        fs::copy(
            entry.path(),
            root.join("default/content/errors").join(entry.file_name()),
        )?;
    }
    assert!(command(root).arg("init").status().await?.success());
    let config = root.join("settings/config.yaml");
    let mut settings: serde_yaml::Value = serde_yaml::from_str(&fs::read_to_string(&config)?)?;
    settings["dataRoot"] = "profiles".into();
    settings["heartbeatInterval"] = 30.into();
    settings["performance"]["lazyLoadCharacters"] = true.into();
    fs::write(config, serde_yaml::to_string(&settings)?)?;
    assert!(
        !command(root)
            .arg("--healthcheck")
            .output()
            .await?
            .status
            .success()
    );
    let mut child = command(root)
        .args([
            "--desktop",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--disable-csrf",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let base = timeout(Duration::from_secs(30), async {
        while let Some(line) = lines.next_line().await? {
            if let Some(url) = line.strip_prefix("SILLYTAVERN_READY=") {
                return Ok::<_, std::io::Error>(url.to_owned());
            }
        }
        Err(std::io::Error::other("Server exited before readiness"))
    })
    .await??;
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    assert!(command(root).arg("--healthcheck").status().await?.success());
    for path in ["", "lib.js"] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await?
            .error_for_status()?;
        assert!(!response.bytes().await?.is_empty());
    }
    let redirect = client.get(format!("{base}getcharacters")).send().await?;
    assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(redirect.headers()[header::LOCATION], "/api/characters/all");
    assert_eq!(
        client
            .get(format!("{base}api/characters/all"))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    check_character_refresh(&client, &base, &root.join("profiles/default-user")).await?;
    let messages = json!([{"role":"system","content":"你好 Hello 👋"},{"role":"user","content":"","name":""},{"content":"超大文本\n".repeat(1000)}]);
    for model in ["gpt-4", "gpt-3.5-turbo-0301", "gemini-4-carbon"] {
        let post = |route: &str, body: Value| {
            client
                .post(format!("{base}api/tokenizers/openai/{route}?model={model}"))
                .header(header::CONTENT_TYPE, "application/json")
                .json(&body)
                .send()
        };
        let batch: Value = post("count-batch", messages.clone())
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut counts = Vec::new();
        for message in messages.as_array().unwrap() {
            let response: Value = post("count", json!([message]))
                .await?
                .error_for_status()?
                .json()
                .await?;
            counts.push(response["token_count"].clone());
        }
        assert_eq!(batch["token_counts"], Value::Array(counts));
        assert_eq!(
            post("count-batch", json!([]))
                .await?
                .json::<Value>()
                .await?,
            json!({"token_counts":[]})
        );
        assert_eq!(
            post("count-batch", json!({})).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    drop(child.stdin.take());
    assert!(
        timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    let mut recovery = command(root)
        .args(["recover", "default-user"])
        .stdin(Stdio::piped())
        .spawn()?;
    recovery
        .stdin
        .take()
        .unwrap()
        .write_all(b"fixture-password\n")
        .await?;
    assert!(recovery.wait().await?.success());
    assert!(
        !command(root)
            .args(["recover", "missing"])
            .stdin(Stdio::null())
            .output()
            .await?
            .status
            .success()
    );
    Ok(())
}

async fn check_character_refresh(client: &Client, base: &str, profile: &Path) -> Result<()> {
    let file = profile.join("characters/test.png");
    fs::copy("../default/content/default_Seraphina.png", &file)?;
    let modified = file.metadata()?.modified()?;
    let list = || async {
        let cards: Vec<Value> = client
            .post(format!("{base}api/characters/all"))
            .json(&json!({}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok::<_, reqwest::Error>(cards.into_iter().find(|card| card["avatar"] == "test.png"))
    };
    let first = list().await?.expect("character summary");
    assert_eq!(first["shallow"], true);
    assert!(first.get("json_data").is_none());
    let chat = profile.join("chats/test");
    fs::create_dir_all(&chat)?;
    fs::write(chat.join("chat.jsonl"), b"{}\n")?;
    let warm = list().await?.expect("character with a chat");
    assert_eq!(warm["chat_size"], 3);
    // Replace the PNG and restore its modification time. A cached row must
    // still reflect the new file, including when a replacement is corrupt.
    let next = file.with_extension("next");
    let replacement = fs::File::create(&next)?;
    replacement.set_len(file.metadata()?.len())?;
    replacement.set_modified(modified)?;
    drop(replacement);
    fs::remove_file(&file)?;
    fs::rename(next, &file)?;
    assert!(list().await?.is_none());
    Ok(())
}
