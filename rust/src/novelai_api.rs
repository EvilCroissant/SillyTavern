use std::io::{Cursor, Read};

use axum::{
    Json, Router,
    body::HttpBody,
    extract::{FromRequest, Request},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, header::ACCEPT};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use zip::ZipArchive;

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{forward_stream, headers, json_bytes, status},
    model_http::FetchError,
    secrets, storage,
};

const API_NOVELAI: &str = "https://api.novelai.net";
const TEXT_NOVELAI: &str = "https://text.novelai.net";
const IMAGE_NOVELAI: &str = "https://image.novelai.net";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/novelai/status", post(subscription_status))
        .route("/api/novelai/generate", post(generate))
        .route("/api/novelai/generate-image", post(generate_image))
        .route("/api/novelai/generate-voice", post(generate_voice))
}

async fn active_key(app: &AppState) -> Result<Option<String>, FetchError> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, "api_key_novel", None))
        .await
        .map_err(|error| FetchError::unknown(error.1))
}

fn auth_headers(key: &str) -> HeaderMap {
    let mut result = headers("application/json");
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {key}")) {
        result.insert(header::AUTHORIZATION, value);
    }
    result
}

async fn subscription_status(Profile(app): Profile) -> Response {
    let key = match active_key(&app).await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => return status(StatusCode::BAD_REQUEST),
        Err(error) => {
            eprintln!("Could not read NovelAI Access Token: {error}");
            return Json(json!({"error": true})).into_response();
        }
    };
    match app
        .model_http
        .fetch(
            Method::GET,
            "https://image.novelai.net/user/subscription",
            auth_headers(&key),
            None,
        )
        .await
    {
        Ok(response) if response.status().is_success() => {
            if let Ok(data) = response.json::<Value>().await {
                return Json(data).into_response();
            }
        }
        Ok(response) => eprintln!(
            "NovelAI subscription request returned {}",
            response.status()
        ),
        Err(error) => eprintln!("NovelAI subscription request failed: {error}"),
    }
    Json(json!({"error": true})).into_response()
}

async fn generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let key = match active_key(&app).await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => {
            eprintln!("NovelAI Access Token is missing.");
            return status(StatusCode::BAD_REQUEST);
        }
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let model = body["model"].as_str().unwrap_or_default();
    let payload = text_payload(&body);
    let base = if model.contains("kayra") || model.contains("erato") {
        TEXT_NOVELAI
    } else {
        API_NOVELAI
    };
    let streaming = storage::truthy(&body["streaming"]);
    let endpoint = if streaming {
        "generate-stream"
    } else {
        "generate"
    };
    let url = format!("{base}/ai/{endpoint}");
    let request_headers = auth_headers(&key);

    let result = app
        .model_http
        .fetch(
            Method::POST,
            &url,
            request_headers,
            Some(json_bytes(&payload)),
        )
        .await;
    match result {
        Ok(response) if streaming => forward_stream(response, None).await,
        Ok(response) if response.status().is_success() => match response.json::<Value>().await {
            Ok(data) => Json(data).into_response(),
            Err(error) => {
                eprintln!("NovelAI returned invalid JSON: {error}");
                Json(json!({"error": true})).into_response()
            }
        },
        Ok(response) => {
            let status_code = response.status();
            let text = response.text().await.unwrap_or_default();
            eprintln!("Novel API returned error: {status_code} {text}");
            let error = match serde_json::from_str::<Value>(&text) {
                Ok(value) => match value.get("message") {
                    Some(message) => json!({"message": message}),
                    None => json!({}),
                },
                Err(_) => json!({"message": text}),
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
                .into_response()
        }
        Err(error) => {
            eprintln!("NovelAI generation failed: {error}");
            Json(json!({"error": true})).into_response()
        }
    }
}

fn text_payload(body: &Value) -> Value {
    let model = body["model"].as_str().unwrap_or_default();
    let mut parameters = Map::new();
    parameters.insert(
        "use_string".into(),
        body.get("use_string")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(json!(true)),
    );
    for field in [
        "temperature",
        "max_length",
        "min_length",
        "tail_free_sampling",
        "repetition_penalty",
        "repetition_penalty_range",
        "repetition_penalty_slope",
        "repetition_penalty_frequency",
        "repetition_penalty_presence",
        "top_a",
        "top_p",
        "top_k",
        "typical_p",
        "mirostat_lr",
        "mirostat_tau",
        "phrase_rep_pen",
        "stop_sequences",
        "generate_until_sentence",
        "use_cache",
        "return_full_text",
        "prefix",
        "order",
        "num_logprobs",
        "min_p",
        "math1_temp",
        "math1_quad",
        "math1_quad_entropy_scale",
    ] {
        if let Some(value) = body.get(field) {
            parameters.insert(field.to_owned(), value.clone());
        }
    }
    parameters.insert(
        "repetition_penalty_whitelist".into(),
        model_whitelist(model),
    );
    parameters.insert(
        "bad_words_ids".into(),
        model_bad_words(model, &body["bad_words_ids"]),
    );
    parameters.insert(
        "logit_bias_exp".into(),
        model_logit_bias(model, &body["logit_bias_exp"]),
    );

    if body["prefix"] == "theme_textadventure" {
        if model.contains("clio") || model.contains("kayra") {
            parameters.insert("eos_token_id".into(), json!(49405));
        }
        if model.contains("erato") {
            parameters.insert("eos_token_id".into(), json!(29));
        }
    }

    let mut payload = Map::new();
    for field in ["input", "model"] {
        if let Some(value) = body.get(field) {
            payload.insert(field.to_owned(), value.clone());
        }
    }
    payload.insert("parameters".into(), Value::Object(parameters));
    Value::Object(payload)
}

fn model_bad_words(model: &str, custom: &Value) -> Value {
    let mut list: Vec<Value> = if model.contains("erato") {
        vec![
            json!([16067]),
            json!([933, 11144]),
            json!([25106, 11144]),
            json!([58, 106901, 16073, 33710, 25, 109933]),
            json!([933, 58, 11144]),
            json!([128030]),
            json!([58, 30591, 33503, 17663, 100204, 25, 11144]),
        ]
    } else if model.contains("clio") || model.contains("kayra") {
        vec![
            json!([3]),
            json!([49356]),
            json!([1431]),
            json!([31715]),
            json!([34387]),
            json!([20765]),
            json!([30702]),
            json!([10691]),
            json!([49333]),
            json!([1266]),
            json!([19438]),
            json!([43145]),
            json!([26523]),
            json!([41471]),
            json!([2936]),
            json!([85, 85]),
            json!([49332]),
            json!([7286]),
            json!([1115]),
            json!([24]),
        ]
    } else if model.contains("hypebot") {
        HYPEBOT_BAD_WORDS.iter().map(|word| json!(word)).collect()
    } else {
        Vec::new()
    };
    if let Some(custom) = custom.as_array() {
        list.extend(
            custom
                .iter()
                .filter(|word| {
                    word.as_array()
                        .is_some_and(|tokens| tokens.iter().all(|token| token.as_i64().is_some()))
                })
                .cloned(),
        );
    }
    if list.is_empty() {
        Value::Null
    } else {
        json!(list)
    }
}

fn model_logit_bias(model: &str, custom: &Value) -> Value {
    let mut list = if model.contains("erato") {
        vec![
            json!({"sequence":[12488],"bias":-0.08,"ensure_sequence_finish":false,"generate_once":false}),
            json!({"sequence":[128041],"bias":-0.08,"ensure_sequence_finish":false,"generate_once":false}),
        ]
    } else if model.contains("clio") || model.contains("kayra") {
        vec![
            json!({"sequence":[23],"bias":-0.08,"ensure_sequence_finish":false,"generate_once":false}),
            json!({"sequence":[21],"bias":-0.08,"ensure_sequence_finish":false,"generate_once":false}),
        ]
    } else {
        Vec::new()
    };
    if let Some(custom) = custom.as_array() {
        list.extend(custom.iter().cloned());
    }
    json!(list)
}

fn model_whitelist(model: &str) -> Value {
    if model.contains("clio") || model.contains("kayra") {
        json!(REP_PEN_ALLOW_LIST)
    } else if model.contains("erato") {
        json!(ERATO_REP_PEN_WHITELIST)
    } else {
        Value::Null
    }
}

const HYPEBOT_BAD_WORDS: &[&[u32]] = &[
    &[58],
    &[60],
    &[90],
    &[92],
    &[685],
    &[1391],
    &[1782],
    &[2361],
    &[3693],
    &[4083],
    &[4357],
    &[4895],
    &[5512],
    &[5974],
    &[7131],
    &[8183],
    &[8351],
    &[8762],
    &[8964],
    &[8973],
    &[9063],
    &[11208],
    &[11709],
    &[11907],
    &[11919],
    &[12878],
    &[12962],
    &[13018],
    &[13412],
    &[14631],
    &[14692],
    &[14980],
    &[15090],
    &[15437],
    &[16151],
    &[16410],
    &[16589],
    &[17241],
    &[17414],
    &[17635],
    &[17816],
    &[17912],
    &[18083],
    &[18161],
    &[18477],
    &[19629],
    &[19779],
    &[19953],
    &[20520],
    &[20598],
    &[20662],
    &[20740],
    &[21476],
    &[21737],
    &[22133],
    &[22241],
    &[22345],
    &[22935],
    &[23330],
    &[23785],
    &[23834],
    &[23884],
    &[25295],
    &[25597],
    &[25719],
    &[25787],
    &[25915],
    &[26076],
    &[26358],
    &[26398],
    &[26894],
    &[26933],
    &[27007],
    &[27422],
    &[28013],
    &[29164],
    &[29225],
    &[29342],
    &[29565],
    &[29795],
    &[30072],
    &[30109],
    &[30138],
    &[30866],
    &[31161],
    &[31478],
    &[32092],
    &[32239],
    &[32509],
    &[33116],
    &[33250],
    &[33761],
    &[34171],
    &[34758],
    &[34949],
    &[35944],
    &[36338],
    &[36463],
    &[36563],
    &[36786],
    &[36796],
    &[36937],
    &[37250],
    &[37913],
    &[37981],
    &[38165],
    &[38362],
    &[38381],
    &[38430],
    &[38892],
    &[39850],
    &[39893],
    &[41832],
    &[41888],
    &[42535],
    &[42669],
    &[42785],
    &[42924],
    &[43839],
    &[44438],
    &[44587],
    &[44926],
    &[45144],
    &[45297],
    &[46110],
    &[46570],
    &[46581],
    &[46956],
    &[47175],
    &[47182],
    &[47527],
    &[47715],
    &[48600],
    &[48683],
    &[48688],
    &[48874],
    &[48999],
    &[49074],
    &[49082],
    &[49146],
    &[49946],
    &[10221],
    &[4841],
    &[1427],
    &[2602, 834],
    &[29343],
    &[37405],
    &[35780],
    &[2602],
    &[50256],
];

const REP_PEN_ALLOW_LIST: &[u32] = &[
    49256, 49264, 49231, 49230, 49287, 85, 49255, 49399, 49262, 336, 333, 432, 363, 468, 492, 745,
    401, 426, 623, 794, 1096, 2919, 2072, 7379, 1259, 2110, 620, 526, 487, 16562, 603, 805, 761,
    2681, 942, 8917, 653, 3513, 506, 5301, 562, 5010, 614, 10942, 539, 2976, 462, 5189, 567, 2032,
    123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 588, 803, 1040, 49209, 4, 5, 6, 7, 8, 9, 10,
    11, 12,
];

const ERATO_REP_PEN_WHITELIST: &[u32] = &[
    6, 1, 11, 13, 25, 198, 12, 9, 8, 279, 264, 459, 323, 477, 539, 912, 374, 574, 1051, 1550, 1587,
    4536, 5828, 15058, 3287, 3250, 1461, 1077, 813, 11074, 872, 1202, 1436, 7846, 1288, 13434,
    1053, 8434, 617, 9167, 1047, 19117, 706, 12775, 649, 4250, 527, 7784, 690, 2834, 15, 16, 17,
    18, 19, 20, 21, 22, 23, 24, 1210, 1359, 608, 220, 596, 956, 3077, 44886, 4265, 3358, 2351,
    2846, 311, 389, 315, 304, 520, 505, 430,
];

async fn generate_image(Profile(app): Profile, request: Request) -> Response {
    let body = if request.body().size_hint().exact() == Some(0) {
        Value::Null
    } else {
        match Option::<Json<Value>>::from_request(request, &()).await {
            Ok(body) => body.map_or(Value::Null, |Json(body)| body),
            Err(error) => return error.into_response(),
        }
    };
    let key = match active_key(&app).await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => return status(StatusCode::BAD_REQUEST),
        Err(error) => {
            eprintln!("Could not read NovelAI Access Token: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    match generate_image_with_key(&app, &body, &key).await {
        Ok(image) => Html(image).into_response(),
        Err(error) => {
            eprintln!("NovelAI image generation failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn generate_image_with_key(
    app: &AppState,
    body: &Value,
    key: &str,
) -> Result<String, FetchError> {
    let payload = image_payload(body)?;
    let original = request_image(app, IMAGE_NOVELAI, "/ai/generate-image", key, &payload).await?;
    let scale = storage::number_coercion(body.get("upscale_ratio"));
    if scale.is_nan() || scale <= 1.0 {
        return Ok(original);
    }

    let mut upscale = json!({"image": original, "scale": body["upscale_ratio"]});
    for field in ["height", "width"] {
        if let Some(value) = body.get(field) {
            upscale[field] = value.clone();
        }
    }
    match request_image(app, API_NOVELAI, "/ai/upscale", key, &upscale).await {
        Ok(image) => Ok(image),
        Err(error) => {
            eprintln!("NovelAI upscaling failed: {error}");
            Ok(original)
        }
    }
}

fn image_payload(body: &Value) -> Result<Value, FetchError> {
    let defaulted = |field: &str, fallback: Value| {
        body.get(field)
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(fallback)
    };
    let model = defaulted("model", json!("nai-diffusion"));
    let prompt = defaulted("prompt", json!(""));
    let negative = defaulted("negative_prompt", json!(""));
    let width = defaulted("width", json!(512));
    let height = defaulted("height", json!(512));
    let seed = if storage::number_coercion(body.get("seed")) >= 0.0 {
        body["seed"].clone()
    } else {
        let mut bytes = [0; 8];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| FetchError::unknown("Could not generate NovelAI image seed"))?;
        json!(u64::from_ne_bytes(bytes) % 9_999_999_999)
    };
    let sigma = if storage::truthy(&body["variety_boost"]) {
        let model = model
            .as_str()
            .ok_or_else(|| FetchError::unknown("Invalid NovelAI image model"))?;
        let multiplier = if model.contains("nai-diffusion-4-5") {
            58.0
        } else {
            19.0
        };
        let area = storage::number_coercion(Some(&width)) * storage::number_coercion(Some(&height));
        json!((area / 1_011_712.0).sqrt() * multiplier)
    } else {
        Value::Null
    };

    Ok(json!({
        "action": "generate",
        "input": prompt,
        "model": model,
        "parameters": {
            "params_version": 3,
            "prefer_brownian": true,
            "negative_prompt": negative,
            "height": height,
            "width": width,
            "scale": defaulted("scale", json!(9)),
            "seed": seed,
            "sampler": defaulted("sampler", json!("k_dpmpp_2m")),
            "noise_schedule": defaulted("scheduler", json!("karras")),
            "steps": defaulted("steps", json!(28)),
            "n_samples": 1,
            "ucPreset": 0,
            "qualityToggle": false,
            "add_original_image": false,
            "controlnet_strength": 1,
            "deliberate_euler_ancestral_bug": false,
            "dynamic_thresholding": defaulted("decrisper", json!(false)),
            "legacy": false,
            "legacy_v3_extend": false,
            "sm": defaulted("sm", json!(false)),
            "sm_dyn": defaulted("sm_dyn", json!(false)),
            "uncond_scale": 1,
            "skip_cfg_above_sigma": sigma,
            "use_coords": false,
            "characterPrompts": [],
            "reference_image_multiple": [],
            "reference_information_extracted_multiple": [],
            "reference_strength_multiple": [],
            "v4_negative_prompt": {"caption": {"base_caption": negative, "char_captions": []}},
            "v4_prompt": {
                "caption": {"base_caption": prompt, "char_captions": []},
                "use_coords": false,
                "use_order": true,
            },
        }
    }))
}

async fn request_image(
    app: &AppState,
    base: &str,
    endpoint: &str,
    key: &str,
    payload: &Value,
) -> Result<String, FetchError> {
    let response = app
        .model_http
        .fetch(
            Method::POST,
            &format!("{base}{endpoint}"),
            auth_headers(key),
            Some(json_bytes(payload)),
        )
        .await?;
    if !response.status().is_success() {
        return Err(FetchError::unknown(format!(
            "NovelAI returned {}",
            response.status()
        )));
    }
    let archive = response
        .bytes()
        .await
        .map_err(|error| FetchError::unknown(error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let mut zip = ZipArchive::new(Cursor::new(archive))
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        for index in 0..zip.len() {
            let Ok(mut entry) = zip.by_index(index) else {
                continue;
            };
            if entry
                .name()
                .is_ok_and(|name| !name.starts_with("__MACOSX") && name.ends_with(".png"))
            {
                let mut image = Vec::new();
                if entry.read_to_end(&mut image).is_ok() {
                    return Ok(STANDARD.encode(image));
                }
            }
        }
        Err(FetchError::unknown(
            "NovelAI image archive contains no readable PNG",
        ))
    })
    .await
    .map_err(|error| FetchError::unknown(error.to_string()))?
}

async fn generate_voice(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or(Value::Null);
    let key = match active_key(&app).await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => {
            eprintln!("NovelAI Access Token is missing.");
            return status(StatusCode::BAD_REQUEST);
        }
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let Some(text) = body.get("text").filter(|value| storage::truthy(value)) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(voice) = body.get("voice").filter(|value| storage::truthy(value)) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let mut url = match reqwest::Url::parse(&format!("{API_NOVELAI}/ai/generate-voice")) {
        Ok(url) => url,
        Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
    };
    url.query_pairs_mut()
        .append_pair("text", &storage::string_coercion(Some(text)))
        .append_pair("voice", "-1")
        .append_pair("seed", &storage::string_coercion(Some(voice)))
        .append_pair("opus", "false")
        .append_pair("version", "v2");
    let mut request_headers = HeaderMap::new();
    request_headers.insert(ACCEPT, HeaderValue::from_static("audio/mpeg"));
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {key}")) {
        request_headers.insert(header::AUTHORIZATION, value);
    }
    match app
        .model_http
        .fetch(Method::GET, url.as_str(), request_headers, None)
        .await
    {
        Ok(response) if response.status().is_success() => match response.bytes().await {
            Ok(bytes) => ([(header::CONTENT_TYPE, "audio/mpeg")], bytes).into_response(),
            Err(error) => {
                eprintln!("{error}");
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        },
        Ok(response) => {
            let text = response.text().await.unwrap_or_default();
            eprintln!("NovelAI returned an error: {text}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
