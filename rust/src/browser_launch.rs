use std::{io, process::Stdio};

use tokio::process::Command;
use url::Url;

use crate::{Args, catalog, network::Listeners};

pub fn launch(args: &Args, config: &serde_yaml::Value, url: Option<&Url>) {
    let enabled = args
        .browser_launch_enabled
        .unwrap_or_else(|| catalog::config_bool(config, "browserLaunch.enabled", false));
    if !enabled {
        return;
    }
    let Some(url) = url else {
        eprintln!("Failed to launch the browser. Check the browser hostname and port.");
        return;
    };
    let browser = catalog::config_text(config, "browserLaunch.browser")
        .unwrap_or_else(|| "default".to_owned());
    println!("Launching in a browser: {browser}...");
    if let Err(error) = open(url.as_str(), browser.trim().to_ascii_lowercase().as_str()) {
        eprintln!("Failed to launch the browser. Open the URL manually. {error}");
    }
}

pub fn launch_url(
    args: &Args,
    config: &serde_yaml::Value,
    listeners: &Listeners,
    port: u16,
    tls: bool,
) -> Option<Url> {
    let avoid_localhost = args
        .browser_launch_avoid_localhost
        .unwrap_or_else(|| catalog::config_bool(config, "browserLaunch.avoidLocalhost", false));
    let hostname = args
        .browser_launch_hostname
        .clone()
        .or_else(|| catalog::config_text(config, "browserLaunch.hostname"))
        .unwrap_or_else(|| "auto".to_owned());
    let hostname = if hostname == "auto" {
        match (listeners.ipv4, listeners.ipv6, avoid_localhost) {
            (true, true, false) => "localhost",
            (_, true, _) => "[::1]",
            _ => "127.0.0.1",
        }
    } else {
        hostname.as_str()
    };
    let override_port = args
        .browser_launch_port
        .unwrap_or_else(|| catalog::config_number(config, "browserLaunch.port", -1.0));
    let port = if override_port >= 0.0 {
        if override_port.fract() != 0.0 || override_port > f64::from(u16::MAX) {
            return None;
        }
        override_port as u16
    } else {
        port
    };
    let scheme = if tls { "https" } else { "http" };
    let mut url = Url::parse(&format!("{scheme}://127.0.0.1")).ok()?;
    url.set_host(Some(hostname)).ok()?;
    url.set_port(Some(port)).ok()?;
    Some(url)
}

fn spawn(program: &str, args: &[&str]) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn open(url: &str, browser: &str) -> io::Result<()> {
    let app = match browser {
        "firefox" => "firefox",
        "chrome" => "google chrome",
        "edge" => "microsoft edge",
        "brave" => "brave browser",
        _ => return spawn("open", &[url]),
    };
    spawn("open", &["-a", app, url])
}

#[cfg(windows)]
fn open(url: &str, browser: &str) -> io::Result<()> {
    let app = match browser {
        "chrome" => "chrome.exe",
        "firefox" => "firefox.exe",
        "edge" => "msedge.exe",
        "brave" => "brave.exe",
        _ => return spawn("rundll32.exe", &["url.dll,FileProtocolHandler", url]),
    };
    spawn(app, &[url])
}

#[cfg(not(any(windows, target_os = "macos")))]
fn open(url: &str, browser: &str) -> io::Result<()> {
    let browsers: &[&str] = if cfg!(target_os = "android") {
        &["termux-open", "xdg-open"]
    } else {
        match browser {
            "firefox" => &["firefox"],
            "chrome" => &["google-chrome", "google-chrome-stable", "chromium"],
            "edge" => &["microsoft-edge", "microsoft-edge-dev"],
            "brave" => &["brave-browser", "brave"],
            _ => &["xdg-open"],
        }
    };
    let mut result = Ok(());
    for app in browsers {
        result = spawn(app, &[url]);
        if result.is_ok() {
            break;
        }
    }
    result
}
