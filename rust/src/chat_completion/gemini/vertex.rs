use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    http::{HeaderMap, Method},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    model_compat::{headers, parse_failure},
    model_http::FetchError,
    storage,
};

use super::super::{copy_as, custom};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SERVICE_ACCOUNT: &str = "vertexai_service_account_json";

pub(super) enum Auth {
    Express(String),
    Service(String),
    Proxy(String),
}

pub(super) fn valid_region(body: &Value) -> bool {
    !storage::truthy(&body["vertexai_region"])
        || body["vertexai_region"]
            .as_str()
            .is_some_and(crate::model_compat::valid_host_label)
}

impl Auth {
    pub(super) async fn load(app: &AppState, body: &Value) -> Result<Self, FetchError> {
        if storage::truthy(&body["reverse_proxy"]) {
            return Ok(Self::Proxy(storage::string_coercion(
                body.get("proxy_password"),
            )));
        }
        let mode = body
            .get("vertexai_auth_mode")
            .filter(|mode| storage::truthy(mode));
        match mode {
            None | Some(Value::String(_)) if mode.is_none_or(|mode| mode == "express") => {
                let key = custom::secret(app, "api_key_vertexai", None).await?;
                key.filter(|key| !key.is_empty())
                    .map(Self::Express)
                    .ok_or_else(|| {
                        FetchError::unknown("API key is required for Vertex AI Express mode")
                    })
            }
            Some(mode) if mode == "full" => {
                let account = custom::secret(app, SERVICE_ACCOUNT, None)
                    .await?
                    .filter(|account| !account.is_empty())
                    .ok_or_else(|| {
                        FetchError::unknown(
                            "Service Account JSON is required for Vertex AI Full mode",
                        )
                    })?;
                oauth_token(app, account)
                    .await
                    .map(Self::Service)
                    .map_err(|error| {
                        FetchError::unknown(format!(
                            "Service account authentication failed: {}",
                            error.message
                        ))
                    })
            }
            _ => Err(FetchError::unknown(format!(
                "Unsupported Vertex AI authentication mode: {}",
                storage::string_coercion(mode),
            ))),
        }
    }

    pub(super) async fn endpoint(
        &self,
        app: &AppState,
        body: &Value,
        proxy_root: &str,
        action: &str,
        stream: bool,
        media: bool,
    ) -> Result<(String, HeaderMap), FetchError> {
        let model_path = format!("/publishers/google/models/{action}");
        let region = body
            .get("vertexai_region")
            .filter(|region| storage::truthy(region))
            .map(|region| storage::string_coercion(Some(region)))
            .unwrap_or_else(|| "us-central1".to_owned());
        let root = if region == "global" {
            "https://aiplatform.googleapis.com".to_owned()
        } else {
            format!("https://{region}-aiplatform.googleapis.com")
        };
        let sse = if stream { "?alt=sse" } else { "" };
        let mut headers = headers("application/json");
        let url = match self {
            Self::Proxy(key) => {
                custom::bearer(&mut headers, key)?;
                format!("{proxy_root}/v1{model_path}{sse}")
            }
            Self::Express(key) => {
                let project = body
                    .get("vertexai_express_project_id")
                    .filter(|project| storage::truthy(project))
                    .map(|project| storage::string_coercion(Some(project)));
                let mut url = if let Some(project) = project {
                    let hostname = if media {
                        &root
                    } else {
                        "https://aiplatform.googleapis.com"
                    };
                    format!("{hostname}/v1/projects/{project}/locations/{region}{model_path}")
                } else {
                    format!("{root}/v1{model_path}")
                };
                if media {
                    custom::insert_header(&mut headers, "x-goog-api-key", key, true)?;
                } else {
                    url.push_str("?key=");
                    url.push_str(key);
                    if stream {
                        url.push_str("&alt=sse");
                    }
                }
                url
            }
            Self::Service(token) => {
                let id = if media {
                    None
                } else {
                    body["secret_id"].as_str()
                };
                let project = project_id(app, id).await?;
                custom::bearer(&mut headers, token)?;
                format!("{root}/v1/projects/{project}/locations/{region}{model_path}{sse}")
            }
        };
        Ok((url, headers))
    }
}

async fn project_id(app: &AppState, id: Option<&str>) -> Result<String, FetchError> {
    let account = custom::secret(app, SERVICE_ACCOUNT, id)
        .await?
        .unwrap_or_default();
    let account: Value = serde_json::from_str(&account).map_err(|_| {
        FetchError::unknown("Failed to extract project ID from Service Account JSON.")
    })?;
    account["project_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| FetchError::unknown("Project ID not found in service account JSON"))
}

async fn oauth_token(app: &AppState, account: String) -> Result<String, FetchError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| FetchError::unknown(error.to_string()))?
        .as_secs();
    let assertion = tokio::task::spawn_blocking(move || {
        let account: Value = serde_json::from_str(&account)
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        sign_assertion(&account, now)
    })
    .await
    .map_err(|error| FetchError::unknown(error.to_string()))??;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
        .append_pair("assertion", &assertion)
        .finish();
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            TOKEN_URL,
            headers("application/x-www-form-urlencoded"),
            Some(Bytes::from(form)),
        )
        .await?;
    if !reply.status().is_success() {
        let text = reply.text().await.map_err(parse_failure)?;
        return Err(FetchError::unknown(format!(
            "Failed to get access token: {text}"
        )));
    }
    let reply: Value = reply.json().await.map_err(parse_failure)?;
    Ok(storage::string_coercion(reply.get("access_token")))
}

fn sign_assertion(account: &Value, now: u64) -> Result<String, FetchError> {
    if account.is_null() {
        return Err(FetchError::unknown(
            "Cannot read properties of null (reading 'client_email')",
        ));
    }
    let pem = account["private_key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| FetchError::unknown("No key provided to sign"))?;
    let key = PKey::private_key_from_pem(pem.as_bytes()).map_err(|error| {
        let reason = error
            .errors()
            .first()
            .map(|error| {
                format!(
                    "error:{:08X}:{}::{}",
                    error.code(),
                    error.library().unwrap_or_default(),
                    error.reason().unwrap_or_default()
                )
            })
            .unwrap_or_else(|| error.to_string());
        FetchError::unknown(reason)
    })?;
    let header = json!({"alg": "RS256", "typ": "JWT"});
    let mut claims = Map::new();
    copy_as(&mut claims, "iss", account, "client_email");
    claims.extend([
        (
            "scope".into(),
            json!("https://www.googleapis.com/auth/cloud-platform"),
        ),
        ("aud".into(), json!(TOKEN_URL)),
        ("iat".into(), json!(now)),
        ("exp".into(), json!(now + 3600)),
    ]);
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(Value::Object(claims).to_string())
    );
    let mut signer = Signer::new(MessageDigest::sha256(), &key)
        .map_err(|error| FetchError::unknown(error.to_string()))?;
    let signature = signer
        .sign_oneshot_to_vec(signed.as_bytes())
        .map_err(|error| FetchError::unknown(error.to_string()))?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

#[cfg(test)]
mod tests {
    use openssl::{rsa::Rsa, sign::Verifier};

    use super::*;

    #[test]
    fn service_account_assertion_has_google_claims_and_rsa_signature() {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let pem = String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        let account = json!({"client_email": "fixture@example.invalid", "private_key": pem});
        let token = sign_assertion(&account, 1_700_000_000).unwrap();
        let (signed, signature) = token.rsplit_once('.').unwrap();
        let (header, claims) = signed.split_once('.').unwrap();
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!(header, json!({"alg": "RS256", "typ": "JWT"}));
        assert_eq!(
            claims,
            json!({
                "iss": "fixture@example.invalid", "scope": "https://www.googleapis.com/auth/cloud-platform",
                "aud": "https://oauth2.googleapis.com/token", "iat": 1_700_000_000, "exp": 1_700_003_600,
            })
        );
        let public = PKey::public_key_from_pem(&key.public_key_to_pem().unwrap()).unwrap();
        let mut verifier = Verifier::new(MessageDigest::sha256(), &public).unwrap();
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        assert!(
            verifier
                .verify_oneshot(&signature, signed.as_bytes())
                .unwrap()
        );
    }
}
