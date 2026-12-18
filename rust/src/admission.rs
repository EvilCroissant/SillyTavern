use std::{
    collections::{HashMap, HashSet},
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use base64::{
    Engine, alphabet,
    engine::{GeneralPurpose, general_purpose::NO_PAD},
};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Value, json};

use crate::{AppState, accounts, catalog, network::ConnectionInfo, storage};

pub struct Admission {
    basic: Option<Basic>,
    whitelist: Option<Vec<IpRule>>,
    forwarded_whitelist: bool,
    prefer_real_ip: bool,
    forwarded: Forwarded,
    host_enabled: bool,
    host_patterns: Vec<String>,
    scanned_hosts: Option<Mutex<HashSet<String>>>,
    whitelist_page: String,
    host_page: PathBuf,
    unauthorized_page: PathBuf,
}

struct Basic {
    verifier: hmac::Key,
    expected: Option<hmac::Tag>,
    attempts: Mutex<HashMap<String, Attempt>>,
    limit: Option<u64>,
}

struct Attempt {
    count: u64,
    expiry: Instant,
}

struct Forwarded {
    trusted: Option<TrustedPeers>,
    real: bool,
    cloudflare: bool,
    forwarded: bool,
}

pub struct TrustedPeers(Vec<IpRule>);

impl TrustedPeers {
    pub fn new(entries: &Value) -> Self {
        let entries = entries.as_array().map_or(&[][..], Vec::as_slice);
        Self(
            entries
                .iter()
                .filter_map(|entry| IpRule::parse(entry.as_str()?))
                .collect(),
        )
    }

    pub fn matches(&self, request: &Request) -> bool {
        peer_ip(request).is_some_and(|ip| self.contains(ip))
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|rule| rule.matches(ip))
    }
}

fn peer_ip(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<ConnectionInfo>>()
        .map(|ConnectInfo(connection)| connection.peer.ip().to_canonical())
}

fn rate_key(client: Option<IpAddr>, forwarded: Option<&str>) -> String {
    let mut key = client.map_or_else(|| "unknown".to_owned(), |ip| ip.to_string());
    if let Some(ip) = forwarded {
        key.push_str(&format!(" (forwarded: {ip})"));
    }
    key
}

async fn docker_address(hostname: &str) -> Option<IpAddr> {
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((hostname, 0)),
    )
    .await
    .ok()?
    .ok()?
    .next()
    .map(|address| address.ip().to_canonical())
}

fn bridge_gateway(routes: &str, interfaces: &Path) -> Option<Ipv4Addr> {
    // /proc/net/route stores IPv4 addresses as native-endian hexadecimal words.
    let (name, gateway, _) = routes
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let name = fields.next()?;
            let destination = fields.next()?;
            let gateway = fields.next()?;
            let flags = u16::from_str_radix(fields.next()?, 16).ok()?;
            let metric = fields.nth(2)?.parse::<u32>().ok()?;
            let mask = fields.next()?;
            if destination != "00000000" || mask != "00000000" || flags != 3 || gateway.len() != 8 {
                return None;
            }
            let gateway = Ipv4Addr::from(u32::from_str_radix(gateway, 16).ok()?.to_ne_bytes());
            Some((name, gateway, metric))
        })
        .min_by_key(|&(_, _, metric)| metric)?;

    // In host network mode the default route can lead to the LAN router.
    // Require Docker's virtual Ethernet device with its peer outside this namespace.
    if !gateway.is_private() || name.strip_prefix("eth")?.parse::<u32>().is_err() {
        return None;
    }
    let device = interfaces.join(name);
    if !fs::read_link(&device)
        .ok()?
        .ends_with(Path::new("virtual/net").join(name))
    {
        return None;
    }
    let peer = fs::read_to_string(device.join("iflink"))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if peer == 0 {
        return None;
    }
    for entry in fs::read_dir(interfaces).ok()? {
        let index = fs::read_to_string(entry.ok()?.path().join("ifindex")).ok()?;
        if index.trim().parse::<u32>().ok()? == peer {
            return None;
        }
    }
    Some(gateway)
}

impl Admission {
    pub async fn from_config(
        root: &Path,
        config: &serde_yaml::Value,
        errors: &Path,
        listen: bool,
        whitelist_enabled: bool,
        basic_auth_enabled: bool,
        account_auth_enabled: bool,
    ) -> io::Result<Self> {
        let bool_value = |key, fallback| catalog::config_bool(config, key, fallback);
        let basic_enabled = listen && basic_auth_enabled;
        if listen
            && !basic_enabled
            && !whitelist_enabled
            && !account_auth_enabled
            && !bool_value("securityOverride", false)
        {
            return Err(io::Error::other(
                "Your current SillyTavern configuration is insecure (listening to non-localhost). Enable whitelisting, basic authentication or user accounts.",
            ));
        }
        let basic = if basic_enabled {
            let username = catalog::config_text(config, "basicAuthUser.username");
            let password = catalog::config_text(config, "basicAuthUser.password");
            let mut key = [0; 32];
            SystemRandom::new()
                .fill(&mut key)
                .map_err(|_| io::Error::other("Could not initialize Basic authentication"))?;
            let verifier = hmac::Key::new(hmac::HMAC_SHA256, &key);
            let expected = username
                .filter(|name| !name.contains(':'))
                .zip(password)
                .map(|(name, password)| {
                    hmac::sign(&verifier, format!("{name}:{password}").as_bytes())
                });
            let limit = catalog::config_number(config, "rateLimiting.basicAuthMaxAttempts", 5.0);
            let limit = (limit > 0.0).then_some(limit as u64);
            Some(Basic {
                verifier,
                expected,
                attempts: Mutex::new(HashMap::new()),
                limit,
            })
        } else {
            None
        };
        let whitelist = if whitelist_enabled {
            let defaults = json!(["::1", "127.0.0.1"]);
            let entries = match fs::read_to_string(root.join("whitelist.txt")) {
                Ok(text) => json!(
                    text.lines()
                        .filter(|s| !s.is_empty())
                        .map(str::trim)
                        .collect::<Vec<_>>()
                ),
                Err(_) => catalog::config_json(config, "whitelist", defaults.clone()),
            };
            let mut rules: Vec<_> = entries
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| IpRule::parse(entry.as_str()?))
                .collect();
            if bool_value("whitelistDockerHosts", true)
                && (Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists())
            {
                // A custom allowlist can opt in to named Docker hosts, but must
                // never gain an additional, inferred route from the kernel.
                if entries == defaults
                    && let Ok(routes) = fs::read_to_string("/proc/net/route")
                    && let Some(gateway) = bridge_gateway(&routes, Path::new("/sys/class/net"))
                {
                    rules.push(IpRule::exact(gateway.into()));
                }
                let (host, gateway) = tokio::join!(
                    docker_address("host.docker.internal"),
                    docker_address("gateway.docker.internal"),
                );
                rules.extend([host, gateway].into_iter().flatten().map(IpRule::exact));
            }
            Some(rules)
        } else {
            None
        };
        let hosts = catalog::config_json(config, "hostWhitelist.hosts", json!([]));
        Ok(Self {
            basic,
            whitelist,
            forwarded_whitelist: bool_value("enableForwardedWhitelist", false),
            prefer_real_ip: bool_value("rateLimiting.preferRealIpHeader", false),
            forwarded: Forwarded {
                trusted: bool_value("forwardedHeaders.requireTrustedProxy", false).then(|| {
                    let entries = catalog::config_json(
                        config,
                        "forwardedHeaders.trustedProxies",
                        json!(["::1", "127.0.0.1"]),
                    );
                    if entries
                        .as_array()
                        .is_some_and(|values| values.iter().any(|v| v == "*"))
                    {
                        TrustedPeers::new(&json!(["0.0.0.0/0", "::/0"]))
                    } else {
                        TrustedPeers::new(&entries)
                    }
                }),
                real: bool_value("forwardedHeaders.xRealIp", true),
                cloudflare: bool_value("forwardedHeaders.cfConnectingIp", false),
                forwarded: bool_value("forwardedHeaders.xForwardedFor", true),
            },
            host_enabled: bool_value("hostWhitelist.enabled", false),
            host_patterns: hosts
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            scanned_hosts: bool_value("hostWhitelist.scan", false).then(Mutex::default),
            whitelist_page: fs::read_to_string(errors.join("forbidden-by-whitelist.html"))
                .unwrap_or_default(),
            host_page: errors.join("host-not-allowed.html"),
            unauthorized_page: errors.join("unauthorized.html"),
        })
    }
    pub fn rate_key(&self, request: &Request) -> String {
        let client = peer_ip(request);
        rate_key(
            client,
            self.forwarded
                .ip(request.headers(), client)
                .filter(|_| self.prefer_real_ip),
        )
    }
}

impl Forwarded {
    fn ip<'a>(&self, headers: &'a HeaderMap, client: Option<IpAddr>) -> Option<&'a str> {
        if let Some(trusted) = &self.trusted
            && !trusted.contains(client?)
        {
            return None;
        }
        for (enabled, name) in [
            (self.real, "x-real-ip"),
            (self.cloudflare, "cf-connecting-ip"),
            (self.forwarded, "x-forwarded-for"),
        ] {
            if enabled
                && let Some(value) = headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .filter(|value| !value.is_empty())
            {
                return if name == "x-forwarded-for" {
                    let mut chain = value.split(',').map(str::trim).filter(|ip| !ip.is_empty());
                    if let Some(trusted) = &self.trusted {
                        let first = chain.clone().next();
                        chain
                            .rfind(|ip| !parse_exact_ip(ip).is_some_and(|ip| trusted.contains(ip)))
                            .or(first)
                    } else {
                        chain.next()
                    }
                } else {
                    Some(value)
                };
            }
        }
        None
    }
}

pub async fn middleware(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let rules = &app.admission;
    let client = peer_ip(&request);
    let forwarded = rules.forwarded.ip(request.headers(), client);
    if let Some(basic) = &rules.basic {
        let result = if let Some((username, password)) = basic_credentials(request.headers()) {
            let key = rate_key(client, forwarded.filter(|_| rules.prefer_real_ip));
            if let Some(seconds) = basic.blocked(&key) {
                Err(seconds)
            } else {
                let valid = if app.accounts.uses_per_user_basic() {
                    let data_root = app.data_root.clone();
                    match storage::blocking(move || {
                        Ok(accounts::basic_user(&data_root, &username, &password)?.is_some())
                    })
                    .await
                    {
                        Ok(valid) => valid,
                        Err(_) => {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
                                .into_response();
                        }
                    }
                } else {
                    basic.verify(&username, &password)
                };
                basic.check(key, valid)
            }
        } else {
            Ok(false)
        };
        match result {
            Ok(true) => {}
            Ok(false) => {
                let page = tokio::fs::read_to_string(&rules.unauthorized_page)
                    .await
                    .unwrap_or_default();
                let mut response = (StatusCode::UNAUTHORIZED, Html(page)).into_response();
                response.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    "Basic realm=\"SillyTavern\", charset=\"UTF-8\""
                        .parse()
                        .expect("valid challenge"),
                );
                return response;
            }
            Err(seconds) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, seconds.to_string())],
                    "Too Many Requests",
                )
                    .into_response();
            }
        }
    }
    if let Some(list) = &rules.whitelist {
        let forwarded = forwarded.filter(|_| rules.forwarded_whitelist);
        let allowed = |ip| list.iter().any(|rule| rule.matches(ip));
        if !client.is_some_and(allowed)
            || forwarded.is_some_and(|ip| !parse_exact_ip(ip).is_some_and(allowed))
        {
            let ip = client.map_or_else(|| "unknown".to_owned(), |ip| ip.to_string());
            let details = forwarded.map_or(ip.clone(), |forwarded| {
                format!("{ip} (forwarded from {forwarded})")
            });
            if request.uri().path() != "/favicon.ico" {
                eprintln!("Blocked connection from {details}");
            }
            let html = rules
                .whitelist_page
                .replace("{{ipDetails}}", &escape_html(&details));
            return (StatusCode::FORBIDDEN, Html(html)).into_response();
        }
    }
    if let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        && !host_allowed(host, &rules.host_patterns)
    {
        if let Some(known) = &rules.scanned_hosts {
            let mut known = known.lock().unwrap_or_else(|error| error.into_inner());
            if known.len() < 1000 && known.insert(host.to_owned()) {
                eprintln!("Request from untrusted host: {host}");
            }
        }
        if rules.host_enabled {
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(tokio::fs::read(&rules.host_page).await.unwrap_or_default())
            };
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header(header::CONTENT_TYPE, "text/html")
                .extension(RawHostRejection)
                .body(body)
                .unwrap();
        }
    }
    if let Some(log) = &app.access_log {
        log.record(
            rate_key(client, forwarded),
            request.headers().get(header::USER_AGENT),
        )
        .await;
    }
    next.run(request).await
}

#[derive(Clone)]
pub struct RawHostRejection;

pub fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let credentials = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?
        .split(' ')
        .next()
        .filter(|value| !value.is_empty())?;
    // Node's Buffer accepts both Base64 alphabets and skips unrelated bytes.
    let mut encoded: Vec<_> = credentials
        .bytes()
        .take_while(|byte| *byte != b'=')
        .filter_map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => Some(byte),
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            _ => None,
        })
        .collect();
    if encoded.len() % 4 == 1 {
        encoded.pop();
    }
    const BASIC_AUTH_BASE64: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        NO_PAD.with_decode_allow_trailing_bits(true),
    );
    let decoded = BASIC_AUTH_BASE64.decode(encoded).ok()?;
    let text = String::from_utf8_lossy(&decoded);
    let (username, password) = text.split_once(':').unwrap_or((&text, ""));
    Some((username.to_owned(), password.to_owned()))
}

impl Basic {
    fn verify(&self, username: &str, password: &str) -> bool {
        self.expected.as_ref().is_some_and(|expected| {
            let text = format!("{username}:{password}");
            hmac::verify(&self.verifier, text.as_bytes(), expected.as_ref()).is_ok()
        })
    }

    fn blocked(&self, key: &str) -> Option<u64> {
        let limit = self.limit?;
        let attempts = self.attempts.lock().unwrap();
        let entry = attempts.get(key)?;
        let now = Instant::now();
        (entry.expiry > now && entry.count > limit)
            .then(|| entry.expiry.duration_since(now).as_secs_f64().ceil() as u64)
    }

    fn check(&self, key: String, valid: bool) -> Result<bool, u64> {
        let Some(limit) = self.limit else {
            return Ok(valid);
        };
        let now = Instant::now();
        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if attempts.len() >= 1024 {
            attempts.retain(|_, entry| entry.expiry > now);
        }
        if attempts.get(&key).is_some_and(|entry| entry.expiry <= now) {
            attempts.remove(&key);
        }
        if let Some(entry) = attempts.get(&key).filter(|entry| entry.count > limit) {
            return Err(entry
                .expiry
                .saturating_duration_since(now)
                .as_secs_f64()
                .ceil()
                .max(1.0) as u64);
        }
        if valid {
            attempts.remove(&key);
            return Ok(true);
        }
        let entry = attempts.entry(key).or_insert(Attempt {
            count: 0,
            expiry: now + Duration::from_secs(60),
        });
        entry.count += 1;
        if entry.count > limit {
            Err(entry
                .expiry
                .saturating_duration_since(now)
                .as_secs_f64()
                .ceil()
                .max(1.0) as u64)
        } else {
            Ok(false)
        }
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
        .replace('`', "&#x60;")
        .replace('=', "&#x3D;")
}

fn host_allowed(host: &str, patterns: &[String]) -> bool {
    let host = host.trim();
    if let Some((prefix, _)) = host.split_once(':')
        && (prefix.eq_ignore_ascii_case("file")
            || prefix.to_ascii_lowercase().ends_with("-extension"))
    {
        return true;
    }
    if let Some(ip) = host.strip_prefix('[') {
        return ip
            .split_once(']')
            .is_some_and(|(ip, _)| ip.parse::<Ipv6Addr>().is_ok());
    }
    let host = host.split(':').next().unwrap_or_default();
    host.parse::<Ipv4Addr>().is_ok()
        || host == "localhost"
        || host.ends_with(".localhost")
        || patterns.iter().any(|pattern| {
            pattern == host
                || pattern
                    .strip_prefix('.')
                    .is_some_and(|suffix| host == suffix || host.ends_with(pattern))
        })
}

enum IpRule {
    Mask { v6: bool, pattern: u128, mask: u128 },
    Range { v6: bool, start: u128, end: u128 },
}

fn parts(ip: IpAddr) -> (bool, u128) {
    match ip {
        IpAddr::V4(ip) => (false, u32::from(ip) as u128),
        IpAddr::V6(ip) => (true, u128::from(ip)),
    }
}

fn parse_exact_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    if !value.contains('.') {
        return value.parse().ok();
    }
    let (prefix, octets) = value
        .rsplit_once(':')
        .map_or(("", value), |(prefix, octets)| (prefix, octets));
    let bytes: [u8; 4] = octets
        .split('.')
        .map(|octet| {
            if octet.len() > 3 || !octet.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            octet.parse().ok()
        })
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()?;
    let ipv4 = Ipv4Addr::from(bytes);
    if value.contains(':') {
        format!("{prefix}:{ipv4}").parse().ok()
    } else {
        Some(IpAddr::V4(ipv4))
    }
}

impl IpRule {
    fn exact(ip: IpAddr) -> Self {
        let (v6, pattern) = parts(ip);
        Self::Mask {
            v6,
            pattern,
            mask: u128::MAX,
        }
    }

    fn parse(rule: &str) -> Option<Self> {
        if let Some((start, end)) = rule.split_once('-') {
            let (v6, start) = parts(parse_exact_ip(start)?);
            let (end_v6, end) = parts(parse_exact_ip(end)?);
            return (v6 == end_v6 && start <= end).then_some(Self::Range { v6, start, end });
        }
        if let Some((ip, mask)) = rule.split_once('/') {
            let (v6, ip) = parts(parse_exact_ip(ip)?);
            let width = if v6 { 128 } else { 32 };
            let mask = if let Ok(prefix) = mask.parse::<u32>() {
                if prefix > width {
                    return None;
                }
                if prefix == 0 {
                    0
                } else {
                    (u128::MAX >> (128 - width)) << (width - prefix)
                }
            } else {
                let (mask_v6, mask) = parts(parse_exact_ip(mask)?);
                if mask_v6 != v6 {
                    return None;
                }
                mask
            };
            return Some(Self::Mask {
                v6,
                pattern: ip & mask,
                mask,
            });
        }
        if let Some(ip) = parse_exact_ip(rule) {
            return Some(Self::exact(ip));
        }
        let rule = rule.trim();
        if !rule.contains('*')
            || rule
                .split([':', '.'])
                .any(|part| part.contains('*') && part != "*")
        {
            return None;
        }
        let (v6, pattern) = parts(parse_exact_ip(&rule.replace('*', "0"))?);
        let wildcard_mask = |part: &str, wildcard| match part {
            "" => "",
            "*" => wildcard,
            _ => "0",
        };
        let mask = if v6 {
            let (prefix, suffix) = match rule.rsplit_once(':') {
                Some((_, suffix)) if suffix.contains('.') && suffix.contains('*') => return None,
                Some((prefix, suffix)) if suffix.contains('.') => (prefix, ":0.0.0.0"),
                _ => (rule, ""),
            };
            // Build the ignored bits first. IPv6 compression fills those bits
            // with zero, so the implicitly fixed parts stay fixed.
            let ignored = prefix
                .split(':')
                .map(|part| wildcard_mask(part, "ffff"))
                .collect::<Vec<_>>()
                .join(":")
                + suffix;
            !u128::from(ignored.parse::<Ipv6Addr>().ok()?)
        } else {
            rule.split('.').fold(0, |mask, part| {
                (mask << 8) | if part == "*" { 0 } else { 255 }
            })
        };
        Some(Self::Mask { v6, pattern, mask })
    }

    fn matches(&self, address: IpAddr) -> bool {
        let (ipv6, value) = parts(address);
        match self {
            Self::Mask { v6, pattern, mask } => *v6 == ipv6 && value & mask == *pattern,
            Self::Range { v6, start, end } => *v6 == ipv6 && (*start..=*end).contains(&value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IpRule;

    #[cfg(unix)]
    #[test]
    fn docker_gateway_requires_an_active_private_bridge_route() -> std::io::Result<()> {
        use std::{fs, net::Ipv4Addr, os::unix::fs::symlink};

        let root = tempfile::tempdir()?;
        let interfaces = root.path().join("class/net");
        let device = root.path().join("devices/virtual/net/eth0");
        fs::create_dir_all(&interfaces)?;
        fs::create_dir_all(&device)?;
        symlink(&device, interfaces.join("eth0"))?;
        fs::write(device.join("ifindex"), "2\n")?;
        fs::write(device.join("iflink"), "7\n")?;
        let gateway = Ipv4Addr::new(172, 17, 0, 1);
        let word = u32::from_ne_bytes(gateway.octets());
        let route = format!("eth0 00000000 {word:08X} 0003 0 0 0 00000000 0 0 0");
        let detect = |routes: &str| super::bridge_gateway(routes, &interfaces);
        assert_eq!(detect(&route), Some(gateway));
        assert_eq!(detect(""), None);
        assert_eq!(detect("eth0 00000000 010011AC 0003"), None);
        assert_eq!(detect(&route.replace("0003", "0001")), None);
        assert_eq!(detect(&route.replace("00000000", "FFFFFFFF")), None);
        assert_eq!(
            detect(&route.replace(&format!("{word:08X}"), "08080808")),
            None
        );
        assert_eq!(detect(&route.replace("eth0", "ens3")), None);
        assert_eq!(detect(&route.replace("eth0", "eth1")), None);
        let other = route.replace("eth0", "eth1").replace(" 0 0 0 ", " 0 0 20 ");
        assert_eq!(detect(&format!("{other}\n{route}")), Some(gateway));
        fs::write(device.join("iflink"), "2\n")?;
        assert_eq!(detect(&route), None);
        fs::remove_file(device.join("iflink"))?;
        assert_eq!(detect(&route), None);
        Ok(())
    }

    #[test]
    fn ip_whitelist_matches_configured_patterns() {
        for (rule, accepted, rejected) in [
            ("192.0.2.0/24", "192.0.2.254", "192.0.3.1"),
            ("192.0.2.1/255.255.255.0", "192.0.2.255", "192.0.3.1"),
            (
                "198.51.100.10-198.51.100.20",
                "198.51.100.20",
                "198.51.100.21",
            ),
            ("203.0.113.*", "203.0.113.43", "203.0.112.43"),
            ("*::", "f000::", "f000::1"),
            ("::*", "::1", "2001::1"),
            (
                "2001::*:192.0.2.5",
                "2001::abcd:192.0.2.5",
                "2001:1::abcd:192.0.2.5",
            ),
        ] {
            let pattern = IpRule::parse(rule).expect(rule);
            assert!(
                pattern.matches(accepted.parse().unwrap()),
                "{rule} rejects {accepted}"
            );
            assert!(
                !pattern.matches(rejected.parse().unwrap()),
                "{rule} accepts {rejected}"
            );
        }
        assert!(IpRule::parse("10.0.0.1*").is_none());
        assert!(IpRule::parse("::ffff:192.0.2.*").is_none());
    }
}
