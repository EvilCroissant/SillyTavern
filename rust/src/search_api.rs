use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};

use axum::{
    Json, Router,
    extract::Json as JsonBody,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{Value, json};
use url::{Host, Url};

use crate::{
    AppState,
    model_compat::{apply_request_overrides, headers, json_bytes, trim_v1},
    secrets, storage,
};

const VISIT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/search/serpapi", post(serpapi))
        .route("/api/search/transcript", post(transcript))
        .route("/api/search/searxng", post(searxng))
        .route("/api/search/tavily", post(tavily))
        .route("/api/search/koboldcpp", post(koboldcpp))
        .route("/api/search/serper", post(serper))
        .route("/api/search/zai", post(zai))
        .route("/api/search/visit", post(visit))
}

async fn secret(app: &AppState, key: &'static str) -> Option<String> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, key, None))
        .await
        .ok()
        .flatten()
}

fn status(code: StatusCode) -> Response {
    (code, code.canonical_reason().unwrap_or_default()).into_response()
}

fn body_value(body: Option<JsonBody<Value>>) -> Value {
    body.map(|JsonBody(value)| value).unwrap_or(Value::Null)
}

fn request_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(VISIT_USER_AGENT),
    );
    headers.insert(
        header::ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.5"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert("dnt", HeaderValue::from_static("1"));
    headers.insert("sec-fetch-dest", HeaderValue::from_static("document"));
    headers.insert("sec-fetch-mode", HeaderValue::from_static("navigate"));
    headers.insert("sec-fetch-site", HeaderValue::from_static("none"));
    headers.insert("sec-fetch-user", HeaderValue::from_static("?1"));
    headers
}

async fn response_json_or_text(response: reqwest::Response) -> Response {
    match response.json::<Value>().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("Could not parse upstream JSON: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn serpapi(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let Some(key) = secret(&app, "api_key_serpapi")
        .await
        .filter(|key| !key.is_empty())
    else {
        eprintln!("No SerpApi key found");
        return status(StatusCode::BAD_REQUEST);
    };
    let body = body_value(body);
    let query = storage::string_coercion(body.get("query"));
    let url = format!(
        "https://serpapi.com/search.json?q={}&api_key={}",
        crate::model_compat::encode_uri_component(&query),
        crate::model_compat::encode_uri_component(&key)
    );
    eprintln!("SerpApi query {query}");
    match app
        .model_http
        .fetch(Method::GET, &url, HeaderMap::new(), None)
        .await
    {
        Ok(response) if response.status().is_success() => response_json_or_text(response).await,
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("SerpApi request failed {status_text} {text}");
            (StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn searxng(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let body = body_value(body);
    let base_value = &body["baseUrl"];
    let query_value = &body["query"];
    if !storage::truthy(base_value) || !storage::truthy(query_value) {
        eprintln!("Missing required parameters for /searxng");
        return status(StatusCode::BAD_REQUEST);
    }
    let base_url = storage::string_coercion(Some(base_value));
    let query = storage::string_coercion(Some(query_value));
    eprintln!("SearXNG query {base_url} {query}");
    let Ok(base) = Url::parse(&base_url) else {
        eprintln!("SearXNG request failed: invalid base URL");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let headers = request_headers();
    let main = match app
        .model_http
        .fetch(Method::GET, base.as_str(), headers.clone(), None)
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            eprintln!("SearXNG request failed {}", response.status());
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Err(error) => {
            eprintln!("SearXNG request failed {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let html = match main.text().await {
        Ok(html) => html,
        Err(error) => {
            eprintln!("SearXNG request failed {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if let Some(href) = extract_client_css(&html)
        && let Ok(client_url) = base.join(&href)
    {
        let _ = app
            .model_http
            .fetch(Method::GET, client_url.as_str(), headers.clone(), None)
            .await;
    }

    let Ok(mut search_url) = base.join("/search") else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    {
        let mut query_params = search_url.query_pairs_mut();
        query_params.append_pair("q", &query);
        if storage::truthy(&body["preferences"]) {
            query_params.append_pair(
                "preferences",
                &storage::string_coercion(Some(&body["preferences"])),
            );
        }
        if storage::truthy(&body["categories"]) {
            query_params.append_pair(
                "categories",
                &storage::string_coercion(Some(&body["categories"])),
            );
        }
    }
    match app
        .model_http
        .fetch(Method::GET, search_url.as_str(), headers, None)
        .await
    {
        Ok(response) if response.status().is_success() => match response.text().await {
            Ok(text) => {
                ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], text).into_response()
            }
            Err(error) => {
                eprintln!("SearXNG request failed {error}");
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        },
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("SearXNG request failed {status_text} {text}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(error) => {
            eprintln!("SearXNG request failed {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn extract_client_css(html: &str) -> Option<String> {
    html.match_indices("href=\"").find_map(|(index, _)| {
        let href = &html[index + "href=\"".len()..];
        let end = href.find('\"')?;
        let href = &href[..end];
        (href.starts_with("/client") && href.ends_with(".css")).then(|| href.to_owned())
    })
}

async fn tavily(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let Some(api_key) = secret(&app, "api_key_tavily")
        .await
        .filter(|key| !key.is_empty())
    else {
        eprintln!("No Tavily key found");
        return status(StatusCode::BAD_REQUEST);
    };
    let body = body_value(body);
    let payload = json!({
        "query": body.get("query").cloned().unwrap_or(Value::Null),
        "api_key": api_key,
        "search_depth": "basic",
        "topic": "general",
        "include_answer": true,
        "include_raw_content": false,
        "include_images": storage::truthy(&body["include_images"]),
        "include_image_descriptions": false,
        "include_domains": [],
        "max_results": 10,
    });
    eprintln!(
        "Tavily query {}",
        storage::string_coercion(body.get("query"))
    );
    let mut headers = headers("application/json");
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    match app
        .model_http
        .fetch(
            Method::POST,
            "https://api.tavily.com/search",
            headers,
            Some(json_bytes(&payload)),
        )
        .await
    {
        Ok(response) if response.status().is_success() => response_json_or_text(response).await,
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("Tavily request failed {status_text} {text}");
            (StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn koboldcpp(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let body = body_value(body);
    let Some(url) = body["url"].as_str().filter(|url| !url.is_empty()) else {
        eprintln!("No URL provided for KoboldCpp search");
        return status(StatusCode::BAD_REQUEST);
    };
    let query = body.get("query").cloned().unwrap_or(Value::Null);
    let base = trim_v1(url);
    let endpoint = format!("{base}/api/extra/websearch");
    let mut headers = headers("application/json");
    if let Err(error) = apply_search_headers(
        &app,
        body.get("api_type"),
        body.get("secret_id").and_then(Value::as_str),
        &endpoint,
        &mut headers,
    )
    .await
    {
        eprintln!("KoboldCpp search failed {error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    eprintln!(
        "KoboldCpp search query {}",
        storage::string_coercion(Some(&query))
    );
    match app
        .model_http
        .fetch(
            Method::POST,
            &endpoint,
            headers,
            Some(json_bytes(&json!({"q": query}))),
        )
        .await
    {
        Ok(response) if response.status().is_success() => response_json_or_text(response).await,
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("KoboldCpp request failed {status_text} {text}");
            (StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn apply_search_headers(
    app: &AppState,
    api_type: Option<&Value>,
    secret_id: Option<&str>,
    destination: &str,
    headers: &mut HeaderMap,
) -> Result<(), String> {
    let Some(api_type) = api_type.and_then(Value::as_str) else {
        return apply_request_overrides(app, destination, headers).map_err(|error| error.message);
    };
    let provider = match api_type {
        "mancer" | "vllm" | "aphrodite" | "tabby" | "togetherai" | "ooba" | "infermaticai"
        | "dreamgen" | "openrouter" | "koboldcpp" | "llamacpp" | "featherless" | "huggingface"
        | "generic" => api_type,
        _ => "",
    };
    if !provider.is_empty() {
        let updated = crate::model_compat::provider_headers(
            app,
            provider,
            destination,
            secret_id,
            headers.clone(),
        )
        .await
        .map_err(|error| error.message)?;
        *headers = updated;
    } else {
        apply_request_overrides(app, destination, headers).map_err(|error| error.message)?;
    }
    Ok(())
}

async fn serper(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let Some(key) = secret(&app, "api_key_serper")
        .await
        .filter(|key| !key.is_empty())
    else {
        eprintln!("No Serper key found");
        return status(StatusCode::BAD_REQUEST);
    };
    let body = body_value(body);
    let query = body.get("query").cloned().unwrap_or(Value::Null);
    let endpoint = if storage::truthy(&body["images"]) {
        "https://google.serper.dev/images"
    } else {
        "https://google.serper.dev/search"
    };
    let mut headers = headers("application/json");
    headers.insert(
        "x-api-key",
        match HeaderValue::from_str(&key) {
            Ok(value) => value,
            Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
        },
    );
    eprintln!("Serper query {}", storage::string_coercion(Some(&query)));
    match app
        .model_http
        .fetch(
            Method::POST,
            endpoint,
            headers,
            Some(json_bytes(&json!({"q": query}))),
        )
        .await
    {
        Ok(response) if response.status().is_success() => response_json_or_text(response).await,
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("Serper request failed {status_text} {text}");
            (StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn zai(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let Some(key) = secret(&app, "api_key_zai")
        .await
        .filter(|key| !key.is_empty())
    else {
        eprintln!("No Z.AI key found");
        return status(StatusCode::BAD_REQUEST);
    };
    let body = body_value(body);
    let Some(query) = body.get("query").filter(|value| storage::truthy(value)) else {
        eprintln!("No query provided for /zai");
        return status(StatusCode::BAD_REQUEST);
    };
    eprintln!(
        "Z.AI web search query {}",
        storage::string_coercion(Some(query))
    );
    let mut headers = headers("application/json");
    let auth = format!("Bearer {key}");
    let Ok(auth) = HeaderValue::from_str(&auth) else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    headers.insert(header::AUTHORIZATION, auth);
    match app
        .model_http
        .fetch(
            Method::POST,
            "https://api.z.ai/api/paas/v4/web_search",
            headers,
            Some(json_bytes(&json!({
                "search_engine": "search-prime",
                "search_query": query,
            }))),
        )
        .await
    {
        Ok(response) if response.status().is_success() => response_json_or_text(response).await,
        Ok(response) => {
            let status_text = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("Z.AI request failed {status_text} {text}");
            (StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Clone)]
struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str();
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, 0)).await?.collect();
            if addresses.is_empty() {
                return Err(std::io::Error::other("Host did not resolve").into());
            }
            if let Some(address) = addresses
                .iter()
                .find(|address| !is_public_address(address.ip()))
            {
                return Err(std::io::Error::other(format!(
                    "Blocked request to private IP address: {}",
                    address.ip()
                ))
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !address.is_private()
                && !address.is_loopback()
                && !address.is_link_local()
                && !address.is_broadcast()
                && !address.is_unspecified()
                && !address.is_multicast()
                && a != 0
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && (c == 0 || c == 2))
                && !(a == 192 && b == 88 && c == 99)
                && !(a == 198 && (b == 18 || b == 19 || b == 51 && c == 100))
                && !(a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            let mapped = address.to_ipv4_mapped();
            let nat64 = (segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2..6].iter().all(|segment| *segment == 0))
            .then(|| {
                Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                )
            });
            !address.is_loopback()
                && !address.is_unspecified()
                && !address.is_multicast()
                && (segments[0] & 0xe000) == 0x2000
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && !(segments[0] == 0x2001 && segments[1] == 0x0000)
                && segments[0] != 0x2002
                && (segments[0] & 0xfe00) != 0xfc00
                && (segments[0] & 0xffc0) != 0xfe80
                && mapped
                    .map(IpAddr::V4)
                    .or_else(|| nat64.map(IpAddr::V4))
                    .is_none_or(is_public_address)
        }
    }
}

fn validate_visit_url(raw_url: &str) -> Result<Url, ()> {
    let url = Url::parse(raw_url).map_err(|_| ())?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() || url.port().is_some() {
        return Err(());
    }
    let host = url.host().ok_or(())?;
    match host {
        Host::Ipv4(_) | Host::Ipv6(_) => return Err(()),
        Host::Domain(host) if host == "localhost" || host.ends_with(".localhost") => return Err(()),
        Host::Domain(_) => {}
    }
    Ok(url)
}

async fn visit(
    crate::accounts::Profile(_app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let body = body_value(body);
    let url_value = &body["url"];
    if !storage::truthy(url_value) {
        eprintln!("No url provided for /visit");
        return status(StatusCode::BAD_REQUEST);
    }
    let raw_url = storage::string_coercion(Some(url_value));
    if validate_visit_url(&raw_url).is_err() {
        eprintln!("Invalid url provided for /visit {raw_url}");
        return status(StatusCode::BAD_REQUEST);
    }
    eprintln!("Visiting web URL {raw_url}");
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if safe_redirect_target(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .user_agent(crate::USER_AGENT)
        .dns_resolver(Arc::new(PublicDns))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("Could not create visit client: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let result = match client.get(raw_url).headers(request_headers()).send().await {
        Ok(result) if result.status().is_success() => result,
        Ok(result) => {
            eprintln!("Visit failed {}", result.status());
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Err(error) => {
            eprintln!("Visit request failed {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let content_type = result
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("undefined")
        .to_owned();
    let html = body
        .get("html")
        .is_none_or(|value| value.is_null() || storage::truthy(value));
    if html {
        if !content_type.contains("text/html") {
            eprintln!("Visit failed, content-type is {content_type}, expected text/html");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        return match result.text().await {
            Ok(text) => {
                ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], text).into_response()
            }
            Err(error) => {
                eprintln!("{error}");
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
    }
    let bytes = match result.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let content_type = HeaderValue::from_str(&content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let mut response = (StatusCode::OK, bytes).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
}

fn safe_redirect_target(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host() {
        Some(Host::Domain(host)) => host != "localhost" && !host.ends_with(".localhost"),
        Some(Host::Ipv4(address)) => is_public_address(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => is_public_address(IpAddr::V6(address)),
        None => false,
    }
}

async fn transcript(
    crate::accounts::Profile(app): crate::accounts::Profile,
    body: Option<JsonBody<Value>>,
) -> Response {
    let body = body_value(body);
    let Some(id) = body.get("id").filter(|value| storage::truthy(value)) else {
        eprintln!("Id is required for /transcript");
        return status(StatusCode::BAD_REQUEST);
    };
    let id = storage::string_coercion(Some(id));
    let lang = body.get("lang").and_then(Value::as_str);
    let json_response = storage::truthy(&body["json"]);
    let url = format!(
        "https://www.youtube.com/watch?v={}",
        crate::model_compat::encode_uri_component(&id)
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(VISIT_USER_AGENT),
    );
    if let Some(lang) = lang
        && let Ok(value) = HeaderValue::from_str(lang)
    {
        headers.insert(header::ACCEPT_LANGUAGE, value);
    }
    let result = match app.model_http.fetch(Method::GET, &url, headers, None).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let page = match result.text().await {
        Ok(page) => page,
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    match extract_transcript(&page, lang, &app).await {
        Ok(transcript) if json_response => {
            Json(json!({"transcript": transcript, "html": page})).into_response()
        }
        Ok(transcript) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            transcript,
        )
            .into_response(),
        Err(_error) if json_response => {
            Json(json!({"html": page, "transcript": ""})).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn extract_transcript(
    page: &str,
    lang: Option<&str>,
    app: &AppState,
) -> Result<String, String> {
    let marker = "\"captions\":";
    let Some(captions_start) = page.find(marker).map(|index| index + marker.len()) else {
        if page.contains("class=\"g-recaptcha\"") {
            return Err("Too many requests".into());
        }
        if !page.contains("\"playabilityStatus\":") {
            return Err("Video is not available".into());
        }
        return Err("Transcript not available".into());
    };
    let tail = &page[captions_start..];
    let Some(details_start) = tail.find(",\"videoDetails\"") else {
        return Err("Transcript not available".into());
    };
    let captions_json = tail[..details_start].replace('\n', "");
    let captions_value = serde_json::from_str::<Value>(&captions_json)
        .map_err(|_| "Transcript not available".to_owned())?;
    let captions = &captions_value["playerCaptionsTracklistRenderer"];
    if captions.is_null() {
        return Err("Transcript disabled".into());
    }
    let tracks = captions["captionTracks"]
        .as_array()
        .ok_or_else(|| "Transcript not available".to_owned())?;
    let track = if let Some(lang) = lang {
        tracks
            .iter()
            .find(|track| track["languageCode"].as_str() == Some(lang))
            .ok_or_else(|| "Transcript not available in this language".to_owned())?
    } else {
        tracks
            .first()
            .ok_or_else(|| "Transcript not available".to_owned())?
    };
    let transcript_url = track["baseUrl"]
        .as_str()
        .ok_or_else(|| "Transcript not available".to_owned())?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(VISIT_USER_AGENT),
    );
    if let Some(lang) = lang
        && let Ok(value) = HeaderValue::from_str(lang)
    {
        headers.insert(header::ACCEPT_LANGUAGE, value);
    }
    let response = app
        .model_http
        .fetch(Method::GET, transcript_url, headers, None)
        .await
        .map_err(|_| "Transcript request failed".to_owned())?;
    if !response.status().is_success() {
        return Err("Transcript request failed".into());
    }
    let xml = response
        .text()
        .await
        .map_err(|_| "Transcript request failed".to_owned())?;
    let mut lines = Vec::new();
    static TRANSCRIPT_LINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let line_pattern = TRANSCRIPT_LINE.get_or_init(|| {
        regex::Regex::new(r#"<text start="([^"]*)" dur="([^"]*)">([^<]*)</text>"#)
            .expect("valid YouTube transcript pattern")
    });
    for capture in line_pattern.captures_iter(&xml) {
        let content = capture.get(3).map_or("", |value| value.as_str());
        lines.push(decode_html_entities(&decode_html_entities(content)));
    }
    Ok(lines.join(" "))
}

fn decode_html_entities(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut remainder = value;
    while let Some(start) = remainder.find('&') {
        result.push_str(&remainder[..start]);
        remainder = &remainder[start..];
        let Some(end) = remainder.find(';') else {
            result.push_str(remainder);
            return result;
        };
        let entity = &remainder[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some('\u{00a0}'),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(character) = decoded {
            result.push(character);
        } else {
            result.push_str(&remainder[..=end]);
        }
        remainder = &remainder[end + 1..];
    }
    result.push_str(remainder);
    result
}
