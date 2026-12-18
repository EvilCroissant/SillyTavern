use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{AppState, catalog, storage};

pub struct Cors {
    origins: Origins,
    methods: Option<HeaderValue>,
    allowed_headers: Option<HeaderValue>,
    exposed_headers: Option<HeaderValue>,
    credentials: bool,
    max_age: Option<HeaderValue>,
}

enum Origins {
    Any,
    Reflect,
    Fixed(HeaderValue),
    Listed(Vec<HeaderValue>),
}

impl Cors {
    pub fn from_config(config: &serde_yaml::Value) -> Option<Self> {
        if !catalog::config_bool(config, "cors.enabled", true) {
            return None;
        }
        let origin = std::env::var("SILLYTAVERN_CORS_ORIGIN").map_or_else(
            |_| catalog::config_json(config, "cors.origin", json!("null")),
            Value::String,
        );
        if !storage::truthy(&origin) {
            return None;
        }
        let origins = match origin {
            Value::String(value) if value == "*" => Origins::Any,
            Value::String(value) => Origins::Fixed(value.parse().ok()?),
            Value::Array(list) => Origins::Listed(
                list.iter()
                    .filter_map(|value| value.as_str()?.parse().ok())
                    .collect(),
            ),
            _ => Origins::Reflect,
        };
        let methods = catalog::config_json(config, "cors.methods", json!(["OPTIONS"]));
        let max_age = catalog::config_number(config, "cors.maxAge", f64::NAN);
        Some(Self {
            origins,
            methods: csv_header(&methods).or_else(|| methods.as_str()?.parse().ok()),
            allowed_headers: csv_header(&catalog::config_json(
                config,
                "cors.allowedHeaders",
                json!([]),
            )),
            exposed_headers: csv_header(&catalog::config_json(
                config,
                "cors.exposedHeaders",
                json!([]),
            )),
            credentials: catalog::config_bool(config, "cors.credentials", false),
            max_age: (max_age.is_finite() && max_age.fract() == 0.0)
                .then(|| max_age.to_string().parse().ok())
                .flatten(),
        })
    }

    fn allowed_origin(&self, origin: Option<&HeaderValue>) -> Option<HeaderValue> {
        match &self.origins {
            Origins::Any => Some(HeaderValue::from_static("*")),
            Origins::Fixed(value) => Some(value.clone()),
            Origins::Listed(origins) => origin.filter(|origin| origins.contains(origin)).cloned(),
            Origins::Reflect => origin.cloned(),
        }
    }
}

fn csv_header(value: &Value) -> Option<HeaderValue> {
    let values = value
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    (!values.is_empty())
        .then(|| values.join(",").parse().ok())
        .flatten()
}

pub async fn middleware(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let Some(cors) = &app.cors else {
        return next.run(request).await;
    };
    let origin = cors.allowed_origin(request.headers().get(header::ORIGIN));
    let preflight = request.method() == Method::OPTIONS;
    let requested_headers = preflight
        .then(|| {
            request
                .headers()
                .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
                .cloned()
        })
        .flatten();
    let mut response = if preflight {
        (StatusCode::NO_CONTENT, [(header::CONTENT_LENGTH, "0")]).into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    if cors.credentials {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    if let Some(exposed) = &cors.exposed_headers {
        headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, exposed.clone());
    }
    let vary_origin = !matches!(&cors.origins, Origins::Any);
    let mut vary = Vec::new();
    if vary_origin {
        vary.push("Origin");
    }
    if preflight {
        if let Some(methods) = &cors.methods {
            headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, methods.clone());
        }
        if cors.allowed_headers.is_none() {
            vary.push("Access-Control-Request-Headers");
        }
        if let Some(allowed) = cors.allowed_headers.clone().or(requested_headers) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allowed);
        }
        if let Some(max_age) = &cors.max_age {
            headers.insert(header::ACCESS_CONTROL_MAX_AGE, max_age.clone());
        }
    }
    merge_vary(headers, vary);
    response
}

fn merge_vary(headers: &mut HeaderMap, names: Vec<&str>) {
    if names.is_empty() {
        return;
    }
    let mut names: Vec<&str> = names;
    for value in headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for name in value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if name == "*" {
                return;
            }
            if !names.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                names.push(name);
            }
        }
    }
    let value = names.join(", ").parse();
    if let Ok(value) = value {
        headers.insert(header::VARY, value);
    }
}
