use std::{
    env,
    io::{IsTerminal, stderr, stdout},
    path::Path,
};

use tokio::net::TcpListener;
use url::Url;

pub fn green(message: impl AsRef<str>) -> String {
    color(message.as_ref(), 32, stdout().is_terminal())
}

pub fn red(message: impl AsRef<str>) -> String {
    color(message.as_ref(), 31, stderr().is_terminal())
}

pub fn yellow(message: impl AsRef<str>) -> String {
    color(message.as_ref(), 33, stdout().is_terminal())
}

fn color(message: &str, code: u8, terminal: bool) -> String {
    let enabled = match env::var("FORCE_COLOR") {
        Ok(value) if value.is_empty() || value == "true" => true,
        Ok(value) => value.parse::<u8>().is_ok_and(|level| level > 0),
        Err(_) => {
            terminal
                && env::var_os("NO_COLOR").is_none()
                && env::var("TERM").as_deref() != Ok("dumb")
        }
    };
    if enabled {
        format!("\x1b[{code}m{message}\x1b[39m")
    } else {
        message.to_owned()
    }
}

pub fn listeners(
    sockets: &[TcpListener],
    browser_url: Option<&Url>,
    port: u16,
    tls: bool,
    listen: bool,
    data_root: &Path,
) {
    let mut line = "SillyTavern is listening on".to_owned();
    for address in sockets
        .iter()
        .filter_map(|listener| listener.local_addr().ok())
    {
        let family = if address.is_ipv6() { "IPv6" } else { "IPv4" };
        let host = if address.is_ipv6() {
            format!("[{}]", address.ip())
        } else {
            address.ip().to_string()
        };
        let advertised = if port == if tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{port}")
        };
        line.push_str(&green(format!(" {family}: {advertised}")));
    }
    #[cfg(not(windows))]
    if stdout().is_terminal() {
        print!("\x1b]2;SillyTavern WebServer\x1b\\");
    }
    println!("{line}");
    if listen {
        println!(
            "\nTo limit connections to internal localhost only ([::1] or 127.0.0.1), change the setting in config.yaml to \"listen: false\"."
        );
        let path = data_root.join("access.log");
        println!(
            "Check the \"access.log\" file in the data directory to inspect incoming connections: {}",
            green(path.to_string_lossy())
        );
    }
    if let Some(url) = browser_url {
        let plain = format!("Go to: {url} to open SillyTavern");
        let separator = "=".repeat(plain.encode_utf16().count());
        println!(
            "\n{separator}\n\nGo to: {} to open SillyTavern\n\n{separator}\n",
            color(url.as_str(), 34, stdout().is_terminal())
        );
    }
}
