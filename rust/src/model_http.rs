use std::{
    error::Error,
    fmt, io,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

use axum::body::Bytes;
use reqwest::{
    Method, Response, StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{self, HeaderMap},
};
use serde_json::{Value, json};
use url::Host;

use crate::{Args, admission::TrustedPeers, catalog};

#[derive(Clone)]
pub struct ModelHttp {
    direct: reqwest::Client,
    filter: Option<Arc<PrivateFilter>>,
    proxy: Option<Arc<Proxy>>,
    native: reqwest::Client,
}

enum Redirects<'a> {
    Follow,
    Reject,
    Whitelisted(&'a Value),
}

struct Proxy {
    http: Result<reqwest::Client, reqwest::Error>,
    https: Result<reqwest::Client, reqwest::Error>,
    bypass: Vec<String>,
}

struct PrivateFilter {
    allow: TrustedPeers,
    log_allowed: bool,
    log_blocked: bool,
    allow_unresolved: bool,
}

#[derive(Debug)]
pub struct FetchError {
    pub code: &'static str,
    pub message: String,
}

impl FetchError {
    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            code: "UNKNOWN",
            message: message.into(),
        }
    }

    fn system(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn transport(error: reqwest::Error, url: &Url) -> Self {
        let mut source: Option<&(dyn Error + 'static)> = Some(&error);
        while let Some(cause) = source {
            if let Some(guard) = cause.downcast_ref::<FetchError>() {
                return Self::system(guard.code, &guard.message);
            }
            if let Some(io) = cause.downcast_ref::<io::Error>() {
                let address = url.host_str().unwrap_or_default();
                let port = url.port_or_known_default().unwrap_or_default();
                match io.kind() {
                    io::ErrorKind::ConnectionRefused => {
                        return Self::system(
                            "ECONNREFUSED",
                            format!(
                                "request to {url} failed, reason: connect ECONNREFUSED {address}:{port}"
                            ),
                        );
                    }
                    io::ErrorKind::ConnectionReset => {
                        return Self::system(
                            "ECONNRESET",
                            format!("request to {url} failed, reason: socket hang up"),
                        );
                    }
                    _ => {}
                }
            }
            source = cause.source();
        }
        if error.is_timeout() {
            Self::system(
                "ETIMEDOUT",
                format!("request to {url} failed, reason: connection timed out"),
            )
        } else {
            Self::unknown(format!(
                "request to {url} failed, reason: {}",
                error.without_url()
            ))
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for FetchError {}

impl ModelHttp {
    pub fn new(config: &serde_yaml::Value, args: &Args) -> Result<Self, reqwest::Error> {
        let keep_alive = args
            .enable_keep_alive
            .unwrap_or_else(|| catalog::config_bool(config, "enableKeepAlive", false));
        let prefer_ipv6 = args
            .dns_prefer_ipv6
            .unwrap_or_else(|| catalog::config_bool(config, "dnsPreferIPv6", false));
        let mode = catalog::config_json(config, "privateAddressWhitelist.mode", Value::Null);
        let filter_enabled = match mode.as_str().map(str::trim) {
            _ if mode.is_null() => {
                catalog::config_bool(config, "privateAddressWhitelist.enabled", false)
            }
            Some(value) if value.is_empty() || value.eq_ignore_ascii_case("auto") => {
                args.listen
                    .unwrap_or_else(|| catalog::config_bool(config, "listen", false))
                    || catalog::config_bool(config, "enableUserAccounts", false)
            }
            _ => catalog::config_bool(config, "privateAddressWhitelist.mode", false),
        };
        let filter = filter_enabled.then(|| {
            Arc::new(PrivateFilter {
                allow: TrustedPeers::new(&catalog::config_json(
                    config,
                    "privateAddressWhitelist.allowedRanges",
                    json!(["127.0.0.0/8", "::1/128"]),
                )),
                log_allowed: catalog::config_bool(
                    config,
                    "privateAddressWhitelist.log.allowedRequests",
                    false,
                ),
                log_blocked: catalog::config_bool(
                    config,
                    "privateAddressWhitelist.log.blockedRequests",
                    true,
                ),
                allow_unresolved: catalog::config_bool(
                    config,
                    "privateAddressWhitelist.allowUnresolvedHosts",
                    false,
                ),
            })
        });
        let extra_roots = extra_root_certificates();
        let prefer_ipv6 = prefer_ipv6 && cfg!(target_os = "windows");
        let resolver = (filter.is_some() || prefer_ipv6).then(|| {
            Arc::new(ModelDns {
                filter: filter.clone(),
                prefer_ipv6,
            })
        });
        let mut direct = client_builder(keep_alive, &extra_roots);
        if filter.is_some() || prefer_ipv6 {
            direct = direct.dns_resolver(resolver.as_ref().expect("model DNS resolver").clone());
        }
        let mut native = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(20))
            .tls_certs_merge(extra_roots.iter().cloned())
            .user_agent(crate::USER_AGENT);
        if std::env::var("SILLYTAVERN_USE_ENV_PROXY").ok().as_deref() != Some("1") {
            native = native.no_proxy();
        }
        if let Some(resolver) = resolver {
            native = native.dns_resolver(resolver);
        }
        let proxy_enabled = args
            .request_proxy_enabled
            .unwrap_or_else(|| catalog::config_bool(config, "requestProxy.enabled", false));
        let proxy = if proxy_enabled {
            args.request_proxy_url
                .clone()
                .or_else(|| catalog::config_text(config, "requestProxy.url"))
                .and_then(|value| Url::parse(&value).ok())
                .map(|url| {
                    Arc::new(Proxy::new(
                        config,
                        url,
                        keep_alive,
                        args.request_proxy_bypass.as_deref(),
                        &extra_roots,
                    ))
                })
        } else {
            None
        };
        Ok(Self {
            direct: direct.build()?,
            native: native.build()?,
            filter,
            proxy,
        })
    }

    pub async fn fetch_native(
        &self,
        method: Method,
        destination: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<Response, FetchError> {
        let url = Url::parse(destination).map_err(|_| FetchError::unknown("Invalid URL"))?;
        let client = if let Some(proxy) = self.proxy.as_ref().filter(|proxy| !proxy.bypasses(&url))
        {
            proxy.client(&url)?
        } else {
            &self.native
        };
        client
            .request(method, url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| FetchError::transport(error, &url))
    }

    pub async fn fetch(
        &self,
        method: Method,
        destination: &str,
        headers: HeaderMap,
        body: Option<Bytes>,
    ) -> Result<Response, FetchError> {
        self.fetch_with_redirect(method, destination, headers, body, true)
            .await
    }

    pub async fn fetch_with_redirect(
        &self,
        method: Method,
        destination: &str,
        headers: HeaderMap,
        body: Option<Bytes>,
        follow: bool,
    ) -> Result<Response, FetchError> {
        let policy = if follow {
            Redirects::Follow
        } else {
            Redirects::Reject
        };
        self.fetch_inner(method, destination, headers, body, policy)
            .await
    }

    pub async fn fetch_whitelisted(
        &self,
        destination: &str,
        domains: &Value,
    ) -> Result<Response, FetchError> {
        self.fetch_inner(
            Method::GET,
            destination,
            HeaderMap::new(),
            None,
            Redirects::Whitelisted(domains),
        )
        .await
    }

    pub async fn fetch_untrusted(&self, destination: &str) -> Result<Response, FetchError> {
        let filter = Arc::new(PrivateFilter {
            allow: TrustedPeers::new(&json!([])),
            log_allowed: false,
            log_blocked: true,
            allow_unresolved: false,
        });
        let resolver = ModelDns {
            filter: Some(filter.clone()),
            prefer_ipv6: false,
        };
        let mut client = self.clone();
        client.direct = client_builder(false, &extra_root_certificates())
            .dns_resolver(Arc::new(resolver))
            .build()
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        client.filter = Some(filter);
        client
            .fetch(Method::GET, destination, HeaderMap::new(), None)
            .await
    }

    async fn fetch_inner(
        &self,
        mut method: Method,
        destination: &str,
        mut headers: HeaderMap,
        mut body: Option<Bytes>,
        policy: Redirects<'_>,
    ) -> Result<Response, FetchError> {
        let mut url = Url::parse(destination).map_err(|_| FetchError::unknown("Invalid URL"))?;
        for hops in 0..=20 {
            if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
                return Err(FetchError::unknown(format!(
                    "Unsupported URL scheme for {url}. Expected HTTP or HTTPS."
                )));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(FetchError::unknown(
                    "Request cannot be constructed from a URL that includes credentials",
                ));
            }
            if let Redirects::Whitelisted(domains) = policy {
                let host = url.host_str().unwrap_or_default();
                if hops > 5
                    || !domains
                        .as_array()
                        .is_some_and(|list| list.iter().any(|domain| domain == host))
                {
                    return Err(FetchError::unknown(
                        "Download redirect exceeds the import policy",
                    ));
                }
            }
            let client =
                if let Some(proxy) = self.proxy.as_ref().filter(|proxy| !proxy.bypasses(&url)) {
                    proxy.client(&url)?
                } else {
                    if let Some(filter) = &self.filter {
                        let ip = match url.host() {
                            Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
                            Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
                            _ => None,
                        };
                        if let Some(ip) = ip {
                            filter.check(ip).map_err(|error| {
                                FetchError::unknown(format!(
                                    "request to {url} failed, reason: {}",
                                    error.message
                                ))
                            })?;
                        }
                    }
                    &self.direct
                };
            let mut request = client
                .request(method.clone(), url.clone())
                .headers(headers.clone());
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let response = request
                .send()
                .await
                .map_err(|error| FetchError::transport(error, &url))?;
            let status = response.status();
            let redirect = match policy {
                Redirects::Whitelisted(_) => status.is_redirection(),
                _ => matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308),
            };
            if !redirect {
                return Ok(response);
            }
            if matches!(policy, Redirects::Reject) {
                return Err(FetchError::unknown(format!(
                    "uri requested responds with a redirect, redirect mode is set to error: {url}"
                )));
            }
            let Some(location) = response.headers().get(header::LOCATION) else {
                return Ok(response);
            };
            if hops == 20 {
                return Err(FetchError::unknown(format!(
                    "maximum redirect reached at: {url}"
                )));
            }
            let redirected = location
                .to_str()
                .ok()
                .and_then(|location| url.join(location).ok())
                .ok_or_else(|| FetchError::unknown(format!("invalid redirect URL at: {url}")))?;
            if !same_credential_domain(&url, &redirected) {
                for name in [
                    header::AUTHORIZATION,
                    header::WWW_AUTHENTICATE,
                    header::COOKIE,
                ] {
                    headers.remove(name);
                }
                headers.remove("cookie2");
                headers.remove("x-api-key");
            }
            if (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
                && method == Method::POST)
                || (status == StatusCode::SEE_OTHER && method != Method::HEAD)
            {
                method = Method::GET;
                body = None;
                headers.remove(header::CONTENT_LENGTH);
            }
            url = redirected;
        }
        Err(FetchError::unknown("maximum redirect reached"))
    }
}

fn extra_root_certificates() -> Vec<reqwest::Certificate> {
    let Some(path) = std::env::var_os("SILLYTAVERN_EXTRA_CA_CERTS").filter(|path| !path.is_empty())
    else {
        return Vec::new();
    };
    match std::fs::read(path)
        .and_then(|pem| reqwest::Certificate::from_pem_bundle(&pem).map_err(io::Error::other))
    {
        Ok(certificates) => certificates,
        Err(error) => {
            eprintln!("Ignoring extra TLS certificates from SILLYTAVERN_EXTRA_CA_CERTS: {error}");
            Vec::new()
        }
    }
}

fn client_builder(
    keep_alive: bool,
    extra_roots: &[reqwest::Certificate],
) -> reqwest::ClientBuilder {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_certs_merge(extra_roots.iter().cloned())
        .user_agent(crate::USER_AGENT)
        .connect_timeout(Duration::from_secs(15));
    if keep_alive {
        client
    } else {
        client.pool_max_idle_per_host(0)
    }
}

fn proxy_env(key: &str) -> Option<String> {
    [key.to_owned(), key.to_ascii_uppercase()]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
}

impl Proxy {
    fn new(
        config: &serde_yaml::Value,
        url: Url,
        keep_alive: bool,
        cli_bypass: Option<&[String]>,
        extra_roots: &[reqwest::Certificate],
    ) -> Self {
        let configured = catalog::config_json(config, "requestProxy.bypass", json!([]));
        let bypass_config = configured
            .as_array()
            .filter(|entries| !entries.is_empty())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            });
        let bypass = cli_bypass
            .map(|hosts| hosts.join(","))
            .or(bypass_config)
            .or_else(|| proxy_env("no_proxy"))
            .unwrap_or_default();
        let build = |scheme: &str| {
            let address = proxy_env(&format!("{scheme}_proxy")).unwrap_or_else(|| url.to_string());
            let address = if address.contains("://") {
                address
            } else {
                format!("{scheme}://{address}")
            };
            // Resolve SOCKS destinations remotely to keep DNS requests on the proxy.
            let address = address
                .strip_prefix("socks://")
                .or_else(|| address.strip_prefix("socks5://"))
                .map_or(address.clone(), |target| format!("socks5h://{target}"));
            client_builder(keep_alive, extra_roots)
                .proxy(reqwest::Proxy::all(address)?)
                .build()
        };
        Self {
            http: build("http"),
            https: build("https"),
            bypass: bypass
                .to_ascii_lowercase()
                .split(|ch: char| ch == ',' || ch.is_whitespace())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    fn client(&self, url: &Url) -> Result<&reqwest::Client, FetchError> {
        let configured = if url.scheme() == "https" {
            &self.https
        } else {
            &self.http
        };
        configured
            .as_ref()
            .map_err(|_| FetchError::unknown("Unsupported request proxy configuration"))
    }

    fn bypasses(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        self.bypass.iter().any(|entry| {
            let (pattern, port) = entry
                .rsplit_once(':')
                .and_then(|(pattern, port)| Some((pattern, port.parse::<u16>().ok()?)))
                .map_or((entry.as_str(), None), |(pattern, port)| {
                    (pattern, Some(port))
                });
            if port.is_some() && port != url.port_or_known_default() {
                return false;
            }
            match pattern.as_bytes().first() {
                Some(b'*') => host.ends_with(&pattern[1..]),
                Some(b'.') => host.ends_with(pattern),
                _ => host == pattern,
            }
        })
    }
}

fn same_credential_domain(from: &Url, to: &Url) -> bool {
    let (Some(from_host), Some(to_host)) = (from.host_str(), to.host_str()) else {
        return false;
    };
    from.scheme() == to.scheme()
        && (to_host == from_host
            || to_host
                .strip_suffix(from_host)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

fn effective(address: IpAddr) -> IpAddr {
    if let IpAddr::V6(ip) = address {
        let bytes = ip.octets();
        if bytes[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
            return IpAddr::V4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
        }
    }
    address.to_canonical()
}

fn private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || first == 0
                || (first == 100 && (64..=127).contains(&second))
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
        }
    }
}

impl PrivateFilter {
    fn check(&self, address: IpAddr) -> Result<(), FetchError> {
        let effective = effective(address);
        if !private(effective) {
            return Ok(());
        }
        if self.allow.contains(effective) || self.allow.contains(address) {
            if self.log_allowed {
                eprintln!("Allowed request to private IP address: {address}");
            }
            return Ok(());
        }
        let message = format!(
            "Blocked request to private IP address: {address}. To allow it, add the address or its range to privateAddressWhitelist.allowedRanges in config.yaml."
        );
        if self.log_blocked {
            eprintln!("{message}");
        }
        Err(FetchError::unknown(message))
    }
}

struct ModelDns {
    filter: Option<Arc<PrivateFilter>>,
    prefer_ipv6: bool,
}

impl Resolve for ModelDns {
    fn resolve(&self, name: Name) -> Resolving {
        let filter = self.filter.clone();
        let prefer_ipv6 = self.prefer_ipv6;
        Box::pin(async move {
            let host = name.as_str();
            let mut addresses: Vec<_> = match tokio::net::lookup_host((host, 0)).await {
                Ok(addresses) => addresses.collect(),
                Err(error) if filter.as_ref().is_none_or(|filter| filter.allow_unresolved) => {
                    return Err(Box::new(error) as _);
                }
                Err(_) => {
                    return Err(Box::new(FetchError::unknown(format!(
                        "Unable to resolve host: {host}. Set privateAddressWhitelist.allowUnresolvedHosts to true to bypass this check."
                    ))) as _);
                }
            };
            if prefer_ipv6 {
                addresses.sort_by_key(|address| address.is_ipv4());
            }
            // Only return the checked address to the connector. A later resolve
            // or Happy Eyeballs fallback cannot choose a different private host.
            if let Some(filter) = filter {
                if let Some(address) = addresses.into_iter().next() {
                    filter.check(address.ip())?;
                    return Ok(Box::new(std::iter::once(address)) as Addrs);
                }
                return Ok(Box::new(std::iter::empty()) as Addrs);
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}
