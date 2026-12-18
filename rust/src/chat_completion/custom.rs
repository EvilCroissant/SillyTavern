use std::collections::HashSet;

use axum::{
    Json,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{AppState, model_http::FetchError, secrets, storage};

const CREDENTIALS: &[&str] = &[
    "openai",
    "claude",
    "openrouter",
    "ai21",
    "makersuite",
    "vertexai",
    "mistralai",
    "custom",
    "cohere",
    "perplexity",
    "groq",
    "chutes",
    "electronhub",
    "nanogpt",
    "deepseek",
    "aimlapi",
    "xai",
    "fireworks",
    "minimax",
    "moonshot",
    "cometapi",
    "azure_openai",
    "zai",
    "siliconflow",
    "pollinations",
    "workers_ai",
];
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "transfer-encoding",
    "connection",
    "accept",
    "accept-encoding",
    "user-agent",
    "cookie",
    "set-cookie",
    "proxy-authorization",
];
const CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "set-cookie",
];
const LOCAL_FIELDS: &[&str] = &[
    "custom_auth",
    "custom_provider_state",
    "custom-connection",
    "credential",
    "secret_id",
];

#[derive(Debug)]
pub struct AuthError(String);

impl AuthError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": self.0, "code": "CUSTOM_AUTH"}})),
        )
            .into_response()
    }
}

enum Policy<'a> {
    None,
    Bearer { required: bool },
    Header { name: &'a str, required: bool },
}

impl Policy<'_> {
    fn required(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bearer { required } | Self::Header { required, .. } => *required,
        }
    }
}

pub struct ManagedAuth {
    pub endpoint: String,
    key: String,
    header: Option<String>,
}

impl ManagedAuth {
    pub fn has_key(&self) -> bool {
        !self.key.is_empty()
    }

    pub fn insert(&self, headers: &mut HeaderMap) -> Result<(), FetchError> {
        if !self.has_key() {
            return Ok(());
        }
        if let Some(name) = &self.header {
            insert_header(headers, name, &self.key, true)
        } else {
            bearer(headers, &self.key)
        }
    }

    pub fn redact(&self, text: String) -> String {
        if self.has_key() {
            text.replace(&self.key, "[redacted key]")
        } else {
            text
        }
    }
}

enum Credential<'a> {
    None,
    Unbound,
    Legacy(Option<&'a str>),
    Reference {
        key: &'a str,
        id: &'a str,
        endpoint: String,
    },
}

fn map<'a>(
    value: &'a Value,
    name: &str,
    fields: &[&str],
) -> Result<&'a Map<String, Value>, AuthError> {
    let value = value
        .as_object()
        .ok_or_else(|| AuthError::new(format!("{name} must be an object.")))?;
    if let Some(unsupported) = value.keys().find(|key| !fields.contains(&key.as_str())) {
        return Err(AuthError::new(format!(
            r#"{name} contains an unsupported field "{unsupported}"."#
        )));
    }
    Ok(value)
}

fn nonempty<'a>(value: &'a Value, field: &str) -> Result<&'a str, AuthError> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| AuthError::new(format!("{field} must be nonempty text.")))
}

fn normalize_endpoint(value: &Value) -> Result<String, AuthError> {
    let value = nonempty(value, "API root")?;
    let url = Url::parse(value).map_err(|_| AuthError::new("Invalid URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
        || url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        return Err(AuthError::new(
            "Use an HTTP(S) API root without credentials, a query, or a fragment.",
        ));
    }
    let path = url.path();
    if path
        .strip_suffix('/')
        .unwrap_or(path)
        .to_ascii_lowercase()
        .ends_with("/chat/completions")
    {
        return Err(AuthError::new(
            "Use the API root, not the /chat/completions URL.",
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn policy(value: &Value) -> Result<Policy<'_>, AuthError> {
    let fields = map(value, "auth", &["mode", "required", "name"])?;
    let required = value["required"].as_bool();
    match value["mode"].as_str() {
        Some("none") if !fields.contains_key("required") && !fields.contains_key("name") => {
            Ok(Policy::None)
        }
        Some("bearer") if required.is_some() && !fields.contains_key("name") => {
            Ok(Policy::Bearer {
                required: required.unwrap_or_default(),
            })
        }
        Some("header") if required.is_some() => {
            let name = nonempty(&value["name"], "auth.name")?;
            let valid = name.len() <= 64
                && name.as_bytes()[0].is_ascii_alphabetic()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !RESERVED_HEADERS
                    .iter()
                    .any(|reserved| reserved.eq_ignore_ascii_case(name));
            if !valid {
                return Err(AuthError::new(
                    "auth.name must be a plain header name such as x-api-key.",
                ));
            }
            Ok(Policy::Header {
                name,
                required: required.unwrap_or_default(),
            })
        }
        _ => Err(AuthError::new(
            "Use auth.mode none, bearer with a boolean required flag, or header with a header name and a boolean required flag.",
        )),
    }
}

fn credential(value: &Value) -> Result<Credential<'_>, AuthError> {
    let fields = map(
        value,
        "Credential binding",
        &["mode", "key", "id", "endpoint"],
    )?;
    match value["mode"].as_str() {
        Some("reference") => {
            let key = value["key"]
                .as_str()
                .filter(|key| {
                    key.strip_prefix("api_key_")
                        .is_some_and(|key| CREDENTIALS.contains(&key))
                })
                .ok_or_else(|| AuthError::new("Choose an eligible Chat Completion key."))?;
            let id = nonempty(&value["id"], "Secret ID")?;
            let endpoint = normalize_endpoint(&value["endpoint"])?;
            Ok(Credential::Reference { key, id, endpoint })
        }
        Some("legacy-custom") => {
            if fields.contains_key("key") || fields.contains_key("endpoint") {
                return Err(AuthError::new("Invalid captured Manual binding."));
            }
            match fields.get("id") {
                Some(Value::Null) => Ok(Credential::Legacy(None)),
                Some(Value::String(id)) if !id.is_empty() => Ok(Credential::Legacy(Some(id))),
                _ => Err(AuthError::new(
                    "Legacy binding is only valid for a captured Manual connection.",
                )),
            }
        }
        Some(mode @ ("none" | "unbound")) if fields.len() == 1 => Ok(if mode == "none" {
            Credential::None
        } else {
            Credential::Unbound
        }),
        Some("none" | "unbound") => {
            Err(AuthError::new("A keyless binding cannot carry key fields."))
        }
        _ => Err(AuthError::new("Unsupported credential binding.")),
    }
}

pub async fn resolve(
    app: &AppState,
    body: &Value,
    endpoint: &Value,
) -> Result<Option<ManagedAuth>, AuthError> {
    let Some(envelope) = body.get("custom_auth") else {
        return Ok(None);
    };
    if !envelope["version"]
        .as_f64()
        .is_some_and(|version| version == 1.0)
        || !envelope.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|field| matches!(field.as_str(), "version" | "auth" | "credential"))
        })
    {
        return Err(AuthError::new(
            "Unsupported Custom authentication envelope.",
        ));
    }
    if !endpoint.is_null() && !endpoint.is_string() {
        return Err(AuthError::new("custom_url must be text."));
    }
    let policy = policy(&envelope["auth"])?;
    let credential = credential(&envelope["credential"])?;
    if matches!(policy, Policy::None) && !matches!(credential, Credential::None) {
        return Err(AuthError::new(
            "A no-auth connection cannot carry a credential.",
        ));
    }
    if policy.required() && matches!(credential, Credential::None) {
        return Err(AuthError::new(
            "Required authentication must be bound or unbound.",
        ));
    }
    let legacy = matches!(credential, Credential::Legacy(_));
    if legacy && !matches!(policy, Policy::Bearer { required: false }) {
        return Err(AuthError::new(
            "A captured Manual binding requires optional bearer authentication.",
        ));
    }
    let endpoint = normalize_endpoint(&json!(endpoint.as_str().unwrap_or_default()))?;
    if let Credential::Reference {
        endpoint: approved, ..
    } = &credential
        && approved != &endpoint
    {
        return Err(AuthError::new(
            "The key is not approved for this exact API root. Select it again.",
        ));
    }
    validate_parameters(body, !legacy, &policy)?;
    let key = match credential {
        Credential::Unbound => {
            return Err(AuthError::new(
                "Choose a stored key before making this request.",
            ));
        }
        Credential::Reference { key, id, .. } => secret(app, key, Some(id))
            .await
            .map_err(|error| AuthError::new(error.message))?
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                AuthError::new("The selected key no longer exists. Choose a stored key.")
            })?,
        Credential::Legacy(Some(id)) => secret(app, "api_key_custom", Some(id))
            .await
            .map_err(|error| AuthError::new(error.message))?
            .filter(|key| !key.is_empty())
            .ok_or_else(|| AuthError::new("The captured Custom key no longer exists."))?,
        Credential::Legacy(None) | Credential::None => String::new(),
    };
    let header = if let Policy::Header { name, .. } = policy {
        Some(name.to_owned())
    } else {
        None
    };
    Ok(Some(ManagedAuth {
        endpoint,
        key,
        header,
    }))
}

fn validate_parameters(body: &Value, managed: bool, policy: &Policy<'_>) -> Result<(), AuthError> {
    for field in [
        "custom_include_headers",
        "custom_include_body",
        "custom_exclude_body",
    ] {
        let Some(value) = body.get(field) else {
            continue;
        };
        if value == "" {
            continue;
        }
        let value = value
            .as_str()
            .ok_or_else(|| AuthError::new(format!("{field} must be YAML text.")))?;
        let parsed = serde_yaml::from_str::<Value>(value)
            .map_err(|_| AuthError::new(format!("Invalid YAML in {field}.")))?;
        if parsed.is_null() {
            continue;
        }
        if field == "custom_exclude_body" {
            if !matches!(
                parsed,
                Value::String(_) | Value::Object(_) | Value::Array(_)
            ) {
                return Err(AuthError::new(format!("{field} must contain field names.")));
            }
            continue;
        }
        let mappings = parsed
            .as_array()
            .map_or(std::slice::from_ref(&parsed), Vec::as_slice);
        if mappings.iter().any(|item| !item.is_object()) {
            return Err(AuthError::new(format!(
                "{field} must be a YAML mapping or an array of mappings."
            )));
        }
        let keys = mappings
            .iter()
            .filter_map(Value::as_object)
            .flat_map(|object| object.keys());
        for key in keys {
            if managed && field == "custom_include_headers" {
                if CREDENTIAL_HEADERS
                    .iter()
                    .any(|reserved| reserved.eq_ignore_ascii_case(key))
                {
                    return Err(AuthError::new(
                        "Credential headers are reserved for the core key picker.",
                    ));
                }
                if let Policy::Header { name, .. } = policy
                    && name.eq_ignore_ascii_case(key)
                {
                    return Err(AuthError::new(
                        "The key header of this connection is reserved for the core key picker.",
                    ));
                }
            }
            if field == "custom_include_body" && LOCAL_FIELDS.contains(&key.as_str()) {
                return Err(AuthError::new(
                    "Local connection metadata cannot be included in the upstream body.",
                ));
            }
        }
    }
    Ok(())
}

pub async fn secret(
    app: &AppState,
    key: &str,
    id: Option<&str>,
) -> Result<Option<String>, FetchError> {
    let (app, key, id) = (app.clone(), key.to_owned(), id.map(str::to_owned));
    storage::blocking(move || secrets::active_secret(&app, &key, id.as_deref()))
        .await
        .map_err(|error| FetchError::unknown(error.1))
}

pub fn bearer(headers: &mut HeaderMap, key: &str) -> Result<(), FetchError> {
    insert_header(
        headers,
        header::AUTHORIZATION.as_str(),
        &format!("Bearer {key}"),
        true,
    )
}

pub(super) fn insert_header(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
    sensitive: bool,
) -> Result<(), FetchError> {
    let key = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| FetchError::unknown("Invalid header name"))?;
    let mut value =
        HeaderValue::from_str(value).map_err(|_| FetchError::unknown("Invalid header value"))?;
    value.set_sensitive(sensitive);
    headers.insert(key, value);
    Ok(())
}

pub fn merge_headers(headers: &mut HeaderMap, value: &Value) -> Result<(), FetchError> {
    let mut values = Map::new();
    merge(&mut values, value);
    for (key, value) in values {
        let sensitive = CREDENTIAL_HEADERS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&key));
        insert_header(
            headers,
            &key,
            &storage::string_coercion(Some(&value)),
            sensitive,
        )?;
    }
    Ok(())
}

pub fn merge(target: &mut Map<String, Value>, yaml: &Value) {
    let Some(parsed) = yaml
        .as_str()
        .and_then(|text| serde_yaml::from_str::<Value>(text).ok())
    else {
        return;
    };
    match parsed {
        Value::Object(map) => target.extend(map),
        Value::Array(items) => {
            for map in items.into_iter().filter_map(|item| match item {
                Value::Object(map) => Some(map),
                _ => None,
            }) {
                target.extend(map);
            }
        }
        _ => {}
    }
}

pub fn exclude(target: &mut Map<String, Value>, yaml: &Value) {
    let Some(parsed) = yaml
        .as_str()
        .and_then(|text| serde_yaml::from_str::<Value>(text).ok())
    else {
        return;
    };
    let fields: HashSet<String> = match parsed {
        Value::Object(map) => map.into_iter().map(|(key, _)| key).collect(),
        Value::Array(values) => values
            .iter()
            .map(|value| storage::string_coercion(Some(value)))
            .collect(),
        Value::String(key) => HashSet::from([key]),
        _ => return,
    };
    target.retain(|key, _| !fields.contains(key));
}
