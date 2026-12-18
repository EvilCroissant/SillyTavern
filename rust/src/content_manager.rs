use axum::{
    Json, Router,
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    App, AppState, accounts::Profile, catalog, characters, model_compat::status,
    model_http::ModelHttp, storage,
};

const USER_AGENT: &str = "SillyTavern";
const CHUB_API: &str = "https://api.chub.ai";

struct ImportedFile {
    bytes: Vec<u8>,
    filename: String,
    content_type: String,
    content_kind: &'static str,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/content/importURL", post(import_url))
        .route("/api/content/importUUID", post(import_uuid))
}

async fn import_url(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(url) = body
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
    else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(parsed) = url::Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
    else {
        return status(StatusCode::NOT_FOUND);
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let provider = if host == "chub.ai"
        || host.ends_with(".chub.ai")
        || host == "characterhub.org"
        || host.ends_with(".characterhub.org")
    {
        "chub"
    } else if host == "pygmalion.chat" || host.ends_with(".pygmalion.chat") {
        "pygmalion"
    } else if host == "realm.risuai.net" {
        "risu"
    } else if host == "perchance.org" || host.ends_with(".perchance.org") {
        "perchance"
    } else if host.contains("janitorai") {
        "janitor"
    } else if host == "aicharactercards.com" || host.ends_with(".aicharactercards.com") {
        "aicc"
    } else if allowed_import_domain(&app, &host) {
        "generic"
    } else {
        eprintln!("Received an import for \"{host}\", but site is not whitelisted.");
        return status(StatusCode::NOT_FOUND);
    };

    let result = match provider {
        "chub" => {
            let Some((id, kind)) = parse_chub_url(&parsed) else {
                return status(StatusCode::NOT_FOUND);
            };
            download_chub(&app.model_http, &id, kind).await.map(|file| {
                file.map(|mut file| {
                    file.content_kind = kind;
                    file
                })
            })
        }
        "pygmalion" => {
            let Some(id) = find_uuid(url) else {
                return status(StatusCode::NOT_FOUND);
            };
            download_pygmalion(&app.model_http, &id).await
        }
        "risu" => {
            let Some(id) = parse_risu_url(&parsed) else {
                return status(StatusCode::NOT_FOUND);
            };
            download_risu(&app.model_http, &id).await
        }
        "perchance" => {
            let Some(data) = parsed
                .query_pairs()
                .find(|(key, _)| key == "data")
                .map(|(_, value)| value.into_owned())
            else {
                return status(StatusCode::NOT_FOUND);
            };
            let Some(slug) = data
                .split('~')
                .nth(1)
                .filter(|slug| is_perchance_uuid(&format!("x~{slug}")))
            else {
                return status(StatusCode::NOT_FOUND);
            };
            download_perchance(&app.model_http, slug).await
        }
        "janitor" => {
            let Some(id) = find_uuid(url) else {
                return status(StatusCode::NOT_FOUND);
            };
            download_janitor(&app.model_http, &id).await
        }
        "aicc" => {
            let Some(id) = parse_aicc(&parsed) else {
                return status(StatusCode::NOT_FOUND);
            };
            download_aicc(&app.model_http, &id).await
        }
        _ => download_generic(&app, url).await,
    };
    match result {
        Ok(Some(file)) => file_response(file, true),
        Ok(None) => status(StatusCode::NOT_FOUND),
        Err(error) => {
            eprintln!("Importing custom content failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn import_uuid(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(id) = body
        .get("url")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return status(StatusCode::BAD_REQUEST);
    };
    let is_janitor = id.contains("_character");
    let is_pygmalion = !is_janitor && id.len() == 36;
    let is_aicc = id.starts_with("AICC/");
    let is_perchance = is_perchance_uuid(id);
    let kind = if id.contains("lorebook") {
        "lorebook"
    } else {
        "character"
    };
    let result = if is_pygmalion {
        download_pygmalion(&app.model_http, id).await
    } else if is_janitor {
        download_janitor(&app.model_http, id.split('_').next().unwrap_or(id)).await
    } else if is_aicc {
        let parts = id.split('/').collect::<Vec<_>>();
        if parts.len() != 3 {
            return status(StatusCode::NOT_FOUND);
        }
        download_aicc(&app.model_http, &format!("{}/{}", parts[1], parts[2])).await
    } else if is_perchance {
        download_perchance(&app.model_http, id.split('~').nth(1).unwrap_or_default()).await
    } else {
        download_chub(&app.model_http, id, kind).await
    };
    match result {
        Ok(Some(mut file)) => {
            file.content_kind = kind;
            file_response(file, false)
        }
        Ok(None) => status(StatusCode::INTERNAL_SERVER_ERROR),
        Err(error) => {
            eprintln!("Importing custom content failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn file_response(file: ImportedFile, encode_filename: bool) -> Response {
    let filename = if encode_filename {
        encode_uri_component(&file.filename)
    } else {
        file.filename.clone()
    };
    let mut response = Response::new(Body::from(file.bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&file.content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(file.content_kind) {
        response
            .headers_mut()
            .insert("x-custom-content-type", value);
    }
    response
}

fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn allowed_import_domain(app: &App, host: &str) -> bool {
    catalog::config_json(&app.config, "whitelistImportDomains", json!([]))
        .as_array()
        .is_some_and(|domains| domains.iter().any(|domain| domain.as_str() == Some(host)))
}

fn parse_chub_url(url: &url::Url) -> Option<(String, &'static str)> {
    let parts = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let domain = url.host_str()?;
    if !(domain == "chub.ai"
        || domain.ends_with(".chub.ai")
        || domain == "characterhub.org"
        || domain.ends_with(".characterhub.org"))
    {
        return None;
    }
    if parts.len() < 2 {
        return None;
    }
    let first = parts[0].to_ascii_lowercase();
    if first == "characters" {
        return (parts.len() >= 2).then(|| (parts[1..].join("/"), "character"));
    }
    if first == "lorebooks" {
        return Some((parts.join("/"), "lorebook"));
    }
    if parts.len() == 2 {
        return Some((parts.join("/"), "character"));
    }
    None
}

fn find_uuid(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    bytes.windows(36).find_map(|window| {
        let text = std::str::from_utf8(window).ok()?;
        (text.as_bytes().iter().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }))
        .then(|| text.to_owned())
    })
}

fn parse_risu_url(url: &url::Url) -> Option<String> {
    if url.host_str()? != "realm.risuai.net" {
        return None;
    }
    let parts = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    (parts.len() == 2
        && parts[0] == "character"
        && parts[1]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then(|| parts[1].to_owned())
}

fn parse_aicc(url: &url::Url) -> Option<String> {
    let parts = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    (parts.len() >= 2).then(|| format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]))
}

fn is_perchance_uuid(value: &str) -> bool {
    let Some((name, uuid)) = value.split_once('~') else {
        return false;
    };
    let Some(uuid) = uuid.strip_suffix(".gz") else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && uuid.len() == 32
        && uuid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn get_bytes(
    http: &ModelHttp,
    url: &str,
    headers: reqwest::header::HeaderMap,
) -> Result<(Vec<u8>, Option<String>), String> {
    let response = http
        .fetch(Method::GET, url, headers, None)
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "Unexpected response {} from {url}",
            response.status()
        ));
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .bytes()
        .await
        .map_err(|error| error.to_string())?
        .to_vec();
    Ok((bytes, content_type))
}

async fn get_json(http: &ModelHttp, url: &str) -> Result<Value, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
    let (bytes, _) = get_bytes(http, url, headers).await?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

fn card_png(image: &[u8], card: &Value) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    characters::write_card_png(&mut std::io::Cursor::new(image), &mut output, card)
        .map_err(|error| error.to_string())?;
    Ok(output)
}

fn json_file(name: &str, value: &Value, kind: &'static str) -> Result<ImportedFile, String> {
    let safe = storage::sanitize_filename(name);
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    Ok(ImportedFile {
        bytes,
        filename: format!("{safe}.json"),
        content_type: "application/json".to_owned(),
        content_kind: kind,
    })
}

fn png_file(image: &[u8], name: &str, card: &Value) -> Result<ImportedFile, String> {
    let safe = storage::sanitize_filename(name);
    Ok(ImportedFile {
        bytes: card_png(image, card)?,
        filename: format!("{safe}.png"),
        content_type: "image/png".to_owned(),
        content_kind: "character",
    })
}

async fn download_chub(
    http: &ModelHttp,
    id: &str,
    kind: &str,
) -> Result<Option<ImportedFile>, String> {
    let metadata_url = if kind == "lorebook" {
        let parts = id.split('/').collect::<Vec<_>>();
        if parts.len() != 3 {
            return Ok(None);
        }
        format!("{CHUB_API}/api/{}/{}/{}", parts[0], parts[1], parts[2])
    } else {
        let parts = id.split('/').collect::<Vec<_>>();
        if parts.len() != 2 {
            return Ok(None);
        }
        format!(
            "{CHUB_API}/api/characters/{}/{}?full=true",
            parts[0], parts[1]
        )
    };
    let metadata = get_json(http, &metadata_url).await?;
    if kind == "lorebook" {
        let project_id = metadata
            .pointer("/node/id")
            .and_then(Value::as_i64)
            .ok_or("Project ID not found")?;
        let url = format!(
            "{CHUB_API}/api/v4/projects/{project_id}/repository/files/raw%252Fsillytavern_raw.json/raw"
        );
        let (bytes, content_type) = get_bytes(http, &url, Default::default()).await?;
        let file_type = content_type.as_deref().unwrap_or("application/json");
        return Ok(Some(ImportedFile {
            bytes,
            filename: format!(
                "{}.json",
                storage::sanitize_filename(id.split('/').nth(2).unwrap_or("lorebook"))
            ),
            content_type: file_type.to_owned(),
            content_kind: "lorebook",
        }));
    }
    let node = &metadata["node"];
    let definition = &node["definition"];
    let card = json!({
        "data": {
            "name": definition["name"], "description": definition["personality"],
            "personality": definition["tavern_personality"], "scenario": definition["scenario"],
            "first_mes": definition["first_message"], "mes_example": definition["example_dialogs"],
            "creator_notes": definition["description"], "system_prompt": definition["system_prompt"],
            "post_history_instructions": definition["post_history_instructions"],
            "alternate_greetings": definition["alternate_greetings"], "tags": node["topics"],
            "creator": id.split('/').next().unwrap_or_default(), "character_version": "",
            "character_book": definition["embedded_lorebook"], "extensions": definition["extensions"]
        }, "spec": "chara_card_v2", "spec_version": "2.0"
    });
    let image_url = node.get("max_res_url").and_then(Value::as_str);
    let image = if let Some(image_url) = image_url {
        get_bytes(http, image_url, Default::default())
            .await
            .and_then(|(bytes, _)| to_png(&bytes))
            .unwrap_or_else(|_| include_bytes!("../../public/img/ai4.png").to_vec())
    } else {
        include_bytes!("../../public/img/ai4.png").to_vec()
    };
    let name = definition["name"].as_str().unwrap_or("character");
    Ok(Some(png_file(&image, name, &card)?))
}

async fn card_avatar(http: &ModelHttp, url: &str) -> Result<Vec<u8>, String> {
    let response = http
        .fetch_untrusted(url)
        .await
        .map_err(|error| error.to_string())?;
    let bytes = response
        .error_for_status()
        .map_err(|error| error.to_string())?
        .bytes()
        .await
        .map_err(|error| error.to_string())?;
    to_png(&bytes)
}

async fn download_pygmalion(http: &ModelHttp, id: &str) -> Result<Option<ImportedFile>, String> {
    let url = format!("https://server.pygmalion.chat/api/export/character/{id}/v2");
    let result = get_json(http, &url).await?;
    let Some(card) = result.get("character").filter(|value| value.is_object()) else {
        return Err("Invalid character data".into());
    };
    let avatar = if let Some(url) = card.pointer("/data/avatar").and_then(Value::as_str) {
        card_avatar(http, url).await
    } else {
        Err("Character avatar missing".to_owned())
    };
    match avatar.and_then(|avatar| png_file(&avatar, id, card)) {
        Ok(file) => Ok(Some(file)),
        Err(_) => Ok(Some(json_file(id, &result, "character")?)),
    }
}

async fn download_risu(http: &ModelHttp, id: &str) -> Result<Option<ImportedFile>, String> {
    let url = format!("https://realm.risuai.net/api/v1/download/png-v3/{id}?non_commercial=true");
    let (bytes, _) = get_bytes(http, &url, Default::default()).await?;
    Ok(Some(ImportedFile {
        bytes,
        filename: format!("{}.png", storage::sanitize_filename(id)),
        content_type: "image/png".to_owned(),
        content_kind: "character",
    }))
}

async fn download_aicc(http: &ModelHttp, id: &str) -> Result<Option<ImportedFile>, String> {
    let url = format!("https://aicharactercards.com/wp-json/pngapi/v1/image/{id}");
    let (bytes, content_type) = get_bytes(http, &url, Default::default()).await?;
    Ok(Some(ImportedFile {
        bytes,
        filename: format!("{}.png", storage::sanitize_filename(id)),
        content_type: content_type.unwrap_or_else(|| "image/png".to_owned()),
        content_kind: "character",
    }))
}

async fn download_janitor(http: &ModelHttp, id: &str) -> Result<Option<ImportedFile>, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let response = http
        .fetch(
            Method::POST,
            "https://api.jannyai.com/api/v1/download",
            headers,
            Some(axum::body::Bytes::from(
                json!({"characterId": id}).to_string(),
            )),
        )
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("Janitor returned {}", response.status()));
    }
    let result: Value = response.json().await.map_err(|error| error.to_string())?;
    if result["status"] != "ok" {
        return Err("Janitor download failed".into());
    }
    let url = result["downloadUrl"]
        .as_str()
        .ok_or("Missing download URL")?;
    let (bytes, content_type) = get_bytes(http, url, Default::default()).await?;
    Ok(Some(ImportedFile {
        bytes,
        filename: format!("{}.png", storage::sanitize_filename(id)),
        content_type: content_type.unwrap_or_else(|| "image/png".to_owned()),
        content_kind: "character",
    }))
}

async fn download_generic(app: &App, url: &str) -> Result<Option<ImportedFile>, String> {
    let domains = catalog::config_json(&app.config, "whitelistImportDomains", json!([]));
    let response = app
        .model_http
        .fetch_whitelisted(url, &domains)
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let basename = response
        .url()
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or_default();
    let mut filename = storage::sanitize_filename(basename);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/png")
        .to_owned();
    let has_extension = filename.rsplit_once('.').is_some_and(|(_, suffix)| {
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    });
    if content_type == "image/png" && !has_extension {
        filename.push_str(".png");
    }
    let bytes = response.bytes().await.map_err(|error| error.to_string())?;
    Ok(Some(ImportedFile {
        bytes: bytes.to_vec(),
        filename,
        content_type,
        content_kind: "character",
    }))
}

async fn download_perchance(http: &ModelHttp, slug: &str) -> Result<Option<ImportedFile>, String> {
    let url = format!("https://user.uploads.dev/file/{slug}");
    let (compressed, _) = get_bytes(http, &url, Default::default()).await?;
    let mut decoder = flate2::read::GzDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).map_err(|error| error.to_string())?;
    let source: Value = serde_json::from_slice(&decoded).map_err(|error| error.to_string())?;
    let perchance = source
        .get("addCharacter")
        .ok_or("Invalid Perchance character data")?;
    let name = perchance["name"]
        .as_str()
        .unwrap_or("Unnamed Perchance Character");
    let avatar_url = perchance.pointer("/avatar/url").and_then(Value::as_str);
    let is_base64 = avatar_url.is_some_and(|url| url.starts_with("data:image/"));
    let avatar = if let Some((_, data)) = avatar_url
        .filter(|url| url.starts_with("data:image/"))
        .and_then(|url| url.split_once(","))
    {
        STANDARD
            .decode(data)
            .ok()
            .and_then(|bytes| to_png(&bytes).ok())
            .unwrap_or_else(|| include_bytes!("../../public/img/ai4.png").to_vec())
    } else if let Some(url) =
        avatar_url.filter(|url| url.starts_with("https://") || url.starts_with("http://"))
    {
        card_avatar(http, url)
            .await
            .unwrap_or_else(|_| include_bytes!("../../public/img/ai4.png").to_vec())
    } else {
        include_bytes!("../../public/img/ai4.png").to_vec()
    };
    let data = json!({
        "name": name, "first_mes": "", "tags": [],
        "description": perchance["roleInstruction"], "creator": perchance["metaTitle"],
        "creator_notes": perchance["metaDescription"], "alternate_greetings": [],
        "character_version": "", "mes_example": "", "post_history_instructions": "",
        "system_prompt": "", "scenario": "", "personality": perchance["reminderMessage"],
        "extensions": { "perchance_data": { "slug": slug, "char_url": format!("https://user.uploads.dev/file/{slug}"), "uuid": perchance["uuid"], "avatar_url": if is_base64 { Value::Null } else { avatar_url.map(Value::from).unwrap_or(Value::Null) }, "folder_path": perchance["folderPath"], "folder_name": perchance["folderName"], "custom_data": perchance["customData"] } }
    });
    let card = json!({"spec":"chara_card_v2", "spec_version":"2.0", "data":data});
    Ok(Some(png_file(&avatar, name, &card)?))
}

fn to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let image = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .decode()
        .map_err(|error| error.to_string())?;
    let mut output = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(output.into_inner())
}
