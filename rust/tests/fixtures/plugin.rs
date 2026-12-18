//! Native fixture built and launched in a temporary directory by native_plugins.rs.
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

fn main() -> io::Result<()> {
    let mut input = io::stdin().lock().lines();
    let init: Value = serde_json::from_str(&input.next().unwrap()?)?;
    assert_eq!(init["event"], "init");
    let id = init["id"].as_str().unwrap().to_owned();
    assert_eq!(init["mount"], format!("/api/plugins/{id}"));
    if id == "broken" {
        println!("{{\"port\":0}}");
        return Ok(());
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    println!("{}", json!({"port": listener.local_addr()?.port()}));
    let started: Value = serde_json::from_str(&input.next().unwrap()?)?;
    assert_eq!(started["event"], "server-started");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = respond(stream, &init, &started);
        }
    });
    for message in input {
        message?;
    }
    thread::sleep(Duration::from_millis(50));
    fs::write("stopped", id)
}

fn respond(mut stream: TcpStream, init: &Value, started: &Value) -> io::Result<()> {
    let mut reader = BufReader::new(&stream);
    let mut lines = reader.by_ref().lines();
    let request = lines.next().unwrap()?;
    let mut headers = HashMap::new();
    for line in &mut lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let token = headers
        .get("x-sillytavern-plugin-host-token")
        .map(String::as_str);
    if token != init["token"].as_str() {
        return stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
    }
    if request.contains("/events ") {
        stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: first\n\n",
        )?;
        // The client acknowledges receiving the first chunk before we send the second.
        while !Path::new("continue").exists() {
            thread::sleep(Duration::from_millis(10));
        }
        return stream.write_all(b"data: second\n\n");
    }
    if request.contains("/redirect ") {
        return stream.write_all(b"HTTP/1.1 307 Redirect\r\nLocation: /login\r\n\r\n");
    }
    let mut body = vec![
        0;
        headers
            .get("content-length")
            .map_or(0, |s| s.parse().unwrap())
    ];
    reader.read_exact(&mut body)?;
    stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nX-SillyTavern-Plugin-Host-Internal: private\r\n\r\n")?;
    let reply = json!({
        "request": request, "id": init["id"], "url": started["url"], "body": body,
        "profile": headers.get("x-sillytavern-plugin-host-profile"),
        "extra": headers.get("x-sillytavern-plugin-host-extra"),
        "revision": include_str!("../revision"),
    });
    stream.write_all(reply.to_string().as_bytes())
}
