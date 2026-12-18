use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use axum::{
    Router,
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use openssl::ssl::SslContext;
use socket2::{Domain, Socket, Type};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::watch,
    task::{JoinHandle, JoinSet},
};

use crate::{Args, catalog, https::HttpsListener, shutdown_signal, storage};

type CloseHandler = Box<dyn FnOnce() + Send>;

enum ConnectionState {
    Open(Option<CloseHandler>),
    Closed,
}

#[derive(Clone)]
pub struct ConnectionInfo {
    pub peer: SocketAddr,
    state: Arc<Mutex<ConnectionState>>,
}

impl std::fmt::Debug for ConnectionInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.peer.fmt(formatter)
    }
}

impl ConnectionInfo {
    fn new(peer: SocketAddr) -> Self {
        Self {
            peer,
            state: Arc::new(Mutex::new(ConnectionState::Open(None))),
        }
    }

    pub fn replace_close_handler(&self, handler: impl FnOnce() + Send + 'static) {
        {
            let mut state = self.state.lock().expect("connection lock poisoned");
            if let ConnectionState::Open(previous) = &mut *state {
                *previous = Some(Box::new(handler));
                return;
            }
        }
        handler();
    }
}

struct TrackedListener<L>(L);

impl<L: Listener<Addr = SocketAddr>> Listener for TrackedListener<L> {
    type Io = TrackedConnection<L::Io>;
    type Addr = ConnectionInfo;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, peer) = self.0.accept().await;
        let info = ConnectionInfo::new(peer);
        let connection = TrackedConnection {
            io,
            info: info.clone(),
        };
        (connection, info)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr().map(ConnectionInfo::new)
    }
}

impl<L: Listener<Addr = SocketAddr>> Connected<IncomingStream<'_, TrackedListener<L>>>
    for ConnectionInfo
{
    fn connect_info(stream: IncomingStream<'_, TrackedListener<L>>) -> Self {
        stream.remote_addr().clone()
    }
}

struct TrackedConnection<T> {
    io: T,
    info: ConnectionInfo,
}

impl<T> Drop for TrackedConnection<T> {
    fn drop(&mut self) {
        let state = {
            let mut state = self.info.state.lock().expect("connection lock poisoned");
            std::mem::replace(&mut *state, ConnectionState::Closed)
        };
        if let ConnectionState::Open(Some(handler)) = state {
            handler();
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for TrackedConnection<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TrackedConnection<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buffer)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

pub struct Listeners {
    pub sockets: Vec<TcpListener>,
    pub ipv4: bool,
    pub ipv6: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    On,
    Off,
    Auto,
}

pub fn bind(
    args: &Args,
    config: &serde_yaml::Value,
    listen: bool,
    port: u16,
) -> io::Result<Listeners> {
    if let Some(host) = args.host {
        return Ok(Listeners {
            sockets: vec![bind_address(SocketAddr::new(host, port))?],
            ipv4: host.is_ipv4(),
            ipv6: host.is_ipv6(),
        });
    }

    let ipv6 = protocol(args.enable_ipv6.as_deref(), config, "ipv6", false);
    let ipv4 = protocol(args.enable_ipv4.as_deref(), config, "ipv4", true);
    if ipv6 == Protocol::Off && ipv4 == Protocol::Off {
        return Err(io::Error::other(
            "error: You can't disable all internet protocols: at least IPv6 or IPv4 must be enabled.",
        ));
    }
    let v6_address = if listen {
        args.listen_address_ipv6
            .clone()
            .or_else(|| catalog::config_text(config, "listenAddress.ipv6"))
            .and_then(|value| {
                value
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse()
                    .ok()
            })
            .unwrap_or(Ipv6Addr::UNSPECIFIED)
    } else {
        Ipv6Addr::LOCALHOST
    };
    let v4_address = if listen {
        args.listen_address_ipv4
            .clone()
            .or_else(|| catalog::config_text(config, "listenAddress.ipv4"))
            .and_then(|value| value.parse().ok())
            .unwrap_or(Ipv4Addr::UNSPECIFIED)
    } else {
        Ipv4Addr::LOCALHOST
    };
    let mut use_v6 = ipv6 == Protocol::On;
    let mut use_v4 = ipv4 == Protocol::On;
    if ipv6 == Protocol::Auto || ipv4 == Protocol::Auto {
        let interfaces = if_addrs::get_if_addrs()?;
        let available = |loopback: IpAddr| {
            interfaces.iter().any(|interface| {
                let ip = interface.ip();
                ip == loopback || (listen && ip.is_ipv6() == loopback.is_ipv6())
            })
        };
        use_v6 = report_detection(ipv6, available(Ipv6Addr::LOCALHOST.into()), "IPv6");
        use_v4 = report_detection(ipv4, available(Ipv4Addr::LOCALHOST.into()), "IPv4");
        if ipv6 == Protocol::Auto && ipv4 == Protocol::Auto && !use_v6 && !use_v4 {
            return Err(io::Error::other("Both IPv6 and IPv4 are not detected"));
        }
    }
    if !use_v6 && !use_v4 {
        return Err(io::Error::other(
            "Both IPv6 and IPv4 are disabled or not detected",
        ));
    }

    let v6 = use_v6.then(|| bind_protocol(v6_address.into(), port, "IPv6"));
    let bound_port = v6
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .and_then(|socket| socket.local_addr().ok())
        .map_or(port, |addr| addr.port());
    let v4 = use_v4.then(|| bind_protocol(v4_address.into(), bound_port, "IPv4"));
    let conflict = |result: &Option<io::Result<TcpListener>>| {
        result.as_ref().is_some_and(|result| {
            result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::AddrInUse)
        })
    };
    let occupied_v6 = conflict(&v6);
    let occupied_v4 = conflict(&v4);
    let sockets: Vec<_> = [v6, v4]
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect();
    if sockets.is_empty() {
        let message = match (use_v6, use_v4) {
            (true, true) if occupied_v6 && occupied_v4 => {
                "Error: Failed to start server because the configured IPv6 and IPv4 listen ports are already in use."
            }
            (true, true) => "Error: Failed to start server on both IPv6 and IPv4",
            (true, false) if occupied_v6 => {
                "Error: Startup aborted because IPv6 is the only enabled protocol and its listen port is already in use."
            }
            (true, false) => "Error: Failed to start server on IPv6 and IPv4 disabled",
            (false, true) if occupied_v4 => {
                "Error: Startup aborted because IPv4 is the only enabled protocol and its listen port is already in use."
            }
            _ => "Error: Failed to start server on IPv4 and IPv6 disabled",
        };
        return Err(io::Error::other(crate::startup_report::red(message)));
    }
    Ok(Listeners {
        sockets,
        ipv4: use_v4,
        ipv6: use_v6,
    })
}

fn protocol(
    cli: Option<&str>,
    config: &serde_yaml::Value,
    family: &str,
    default: bool,
) -> Protocol {
    let default_mode = if default { Protocol::On } else { Protocol::Off };
    let configured = catalog::config_json(
        config,
        &format!("protocol.{family}"),
        serde_json::Value::Null,
    );
    let value = match cli {
        Some(value) => Some(value),
        None if configured.is_null() => return default_mode,
        None if configured.is_boolean() => {
            return if configured.as_bool() == Some(true) {
                Protocol::On
            } else {
                Protocol::Off
            };
        }
        None => configured.as_str(),
    };
    match value {
        Some("auto") => Protocol::Auto,
        Some(value) if value.trim().eq_ignore_ascii_case("true") => Protocol::On,
        Some(value) if value.trim().eq_ignore_ascii_case("false") => Protocol::Off,
        _ => {
            eprintln!(
                "{} \n use: [ true, false, 'auto' ] \n setting to: {default}",
                crate::startup_report::red(format!("`protocol: {family}` option invalid"))
            );
            default_mode
        }
    }
}

fn report_detection(mode: Protocol, available: bool, family: &str) -> bool {
    let enabled = mode == Protocol::On || (mode == Protocol::Auto && available);
    if available {
        if enabled {
            println!(
                "{}",
                crate::startup_report::green(format!("{family} support detected"))
            );
        } else {
            println!("{family} support detected (but disabled)");
        }
    }
    enabled
}

fn bind_protocol(ip: IpAddr, port: u16, family: &str) -> io::Result<TcpListener> {
    bind_address(SocketAddr::new(ip, port)).inspect_err(|error| {
        eprintln!("Warning: failed to start server on {family}");
        if error.kind() == io::ErrorKind::AddrInUse {
            eprintln!("Address {ip}:{port} is already in use. Another SillyTavern instance may already be running. Stop the other process or change \"port\" in config.yaml.");
        } else {
            eprintln!("{error}");
        }
    })
}

fn bind_address(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(511)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

// A detached reader also detects an unexpected desktop launcher exit. Blocking
// on the runtime thread pool would hang shutdown while the parent is still alive.
async fn wait_for_launcher() {
    let (closed, done) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        let _ = closed.send(());
    });
    let _ = done.await;
}

pub async fn serve(
    listeners: Vec<TcpListener>,
    router: Router,
    tls: Option<SslContext>,
    before_drain: impl Future<Output = ()>,
    desktop: bool,
) -> io::Result<()> {
    let (stopping, _) = watch::channel(false);
    let mut servers = JoinSet::new();
    for listener in listeners {
        let service = router
            .clone()
            .into_make_service_with_connect_info::<ConnectionInfo>();
        let tls = tls.clone();
        let mut stopping = stopping.subscribe();
        let until_stopped = async move {
            let _ = stopping.wait_for(|stop| *stop).await;
        };
        servers.spawn(async move {
            if let Some(tls) = tls {
                axum::serve(TrackedListener(HttpsListener::new(listener, tls)), service)
                    .with_graceful_shutdown(until_stopped)
                    .await
            } else {
                axum::serve(TrackedListener(listener), service)
                    .with_graceful_shutdown(until_stopped)
                    .await
            }
        });
    }
    let first = tokio::select! {
        _ = shutdown_signal() => None,
        _ = wait_for_launcher(), if desktop => None,
        result = servers.join_next() => result,
    };
    stopping.send_replace(true);
    before_drain.await;
    let mut outcome = first.map_or(Ok(()), |result| {
        result.map_err(io::Error::other).and_then(|inner| inner)
    });
    while let Some(result) = servers.join_next().await {
        outcome = outcome.and(result.map_err(io::Error::other).and_then(|inner| inner));
    }
    outcome
}

pub async fn heartbeat(path: PathBuf, seconds: f64) -> Option<JoinHandle<()>> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let millis = seconds * 1000.0;
    let millis = if (1.0..=f64::from(i32::MAX)).contains(&millis) {
        millis as u64
    } else {
        1
    };
    write_heartbeat(&path).await;
    Some(tokio::spawn(async move {
        let delay = Duration::from_millis(millis);
        loop {
            tokio::time::sleep(delay).await;
            write_heartbeat(&path).await;
        }
    }))
}

async fn write_heartbeat(path: &std::path::Path) {
    let timestamp = storage::millis(SystemTime::now());
    if let Err(error) = tokio::fs::write(path, format!("{{\"timestamp\":{timestamp}}}")).await {
        eprintln!(
            "Failed to write heartbeat file at {}: {error}",
            path.display()
        );
    }
}
