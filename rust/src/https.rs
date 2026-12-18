use std::{fs, io, net::SocketAddr, path::Path, time::Duration};

use axum::serve::Listener;
use openssl::{
    pkey::PKey,
    ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslOptions, SslVersion},
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_openssl::SslStream;

pub struct HttpsListener {
    listener: TcpListener,
    context: SslContext,
    handshakes: JoinSet<Option<(SslStream<TcpStream>, SocketAddr)>>,
}

pub fn path_diagnostic(root: &Path, cert: &Path, key: &Path) -> Option<&'static str> {
    if cert.as_os_str().is_empty() {
        Some("Error: SSL certificate path is required when using HTTPS. Check your config")
    } else if key.as_os_str().is_empty() {
        Some("Error: SSL key path is required when using HTTPS. Check your config")
    } else if !root.join(cert).exists() {
        Some("Error: SSL certificate path does not exist")
    } else if !root.join(key).exists() {
        Some("Error: SSL key path does not exist")
    } else {
        None
    }
}

pub fn server_context(
    cert_path: &Path,
    key_path: &Path,
    passphrase: &str,
) -> io::Result<SslContext> {
    let mut context = SslContextBuilder::new(SslMethod::tls_server()).map_err(io::Error::other)?;
    // Match the Node baseline's default TLS versions and cipher preference.
    context
        .set_min_proto_version(Some(SslVersion::TLS1_2))
        .map_err(io::Error::other)?;
    context
        .set_max_proto_version(Some(SslVersion::TLS1_3))
        .map_err(io::Error::other)?;
    context.set_options(SslOptions::CIPHER_SERVER_PREFERENCE);
    context
        .set_ciphersuites(
            "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256",
        )
        .map_err(io::Error::other)?;
    context.set_cipher_list(concat!(
        "ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:",
        "ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:",
        "DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:",
        "ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:",
        "HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA",
    )).map_err(io::Error::other)?;
    context
        .set_certificate_chain_file(cert_path)
        .map_err(|error| {
            io::Error::other(format!("SSL certificate {}: {error}", cert_path.display()))
        })?;
    let key_pem = fs::read(key_path)?;
    let key = PKey::private_key_from_pem_callback(&key_pem, |buffer| {
        let passphrase = passphrase.as_bytes();
        let target = buffer
            .get_mut(..passphrase.len())
            .ok_or_else(openssl::error::ErrorStack::get)?;
        target.copy_from_slice(passphrase);
        Ok(target.len())
    })
    .map_err(|error| {
        io::Error::other(format!("SSL private key {}: {error}", key_path.display()))
    })?;
    context.set_private_key(&key).map_err(io::Error::other)?;
    context.check_private_key().map_err(io::Error::other)?;
    Ok(context.build())
}

impl HttpsListener {
    pub fn new(listener: TcpListener, context: SslContext) -> Self {
        Self {
            listener,
            context,
            handshakes: JoinSet::new(),
        }
    }
}

impl Listener for HttpsListener {
    type Io = SslStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            tokio::select! {
                finished = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    if let Some(Ok(Some(connection))) = finished {
                        return connection;
                    }
                }
                (tcp, address) = Listener::accept(&mut self.listener) => {
                    let Ok(ssl) = Ssl::new(&self.context) else { continue };
                    self.handshakes.spawn(async move {
                        let mut stream = SslStream::new(ssl, tcp).ok()?;
                        timeout(Duration::from_secs(120), Pin::new(&mut stream).accept())
                            .await.ok()?.ok()?;
                        Some((stream, address))
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}
