mod decoder;
mod pixels;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use hf_tokenizers::Tokenizer;
use image::{ImageDecoder, RgbaImage};
use ort::{session::Session, value::Tensor};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    files::decode_base64,
    model_compat::status,
    vectors::transformers::{model_file, read_json},
};

const DEFAULT_MODEL: &str = "Xenova/vit-gpt2-image-captioning";
static MODEL: tokio::sync::Mutex<Option<Arc<Captioner>>> = tokio::sync::Mutex::const_new(None);

struct Captioner {
    encoder: Mutex<Session>,
    decoder: Mutex<Session>,
    generation: decoder::Generation,
    processor: Value,
    tokenizer: Tokenizer,
    tokenizer_config: Value,
    has_tokenizer_decoder: bool,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/extra/caption", post(caption))
        .route("/api/extra/caption/", post(caption))
}

async fn caption(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let image = match body.and_then(|Json(mut body)| body.get_mut("image").map(Value::take)) {
        Some(image) => image,
        None => return status(StatusCode::BAD_REQUEST),
    };
    let image = match tokio::task::spawn_blocking(move || decode_image(image)).await {
        Ok(Ok(image)) => image,
        Ok(Err(_)) => return status(StatusCode::BAD_REQUEST),
        Err(error) => return failure(error.to_string()),
    };

    let model = match load_model(&app).await {
        Ok(model) => model,
        Err(error) => return failure(error),
    };
    match tokio::task::spawn_blocking(move || model.describe(image)).await {
        Ok(Ok(caption)) => Json(json!({ "caption": caption })).into_response(),
        Ok(Err(error)) => failure(error),
        Err(error) => failure(error.to_string()),
    }
}

fn failure(error: String) -> Response {
    eprintln!("Local image captioning failed: {error}");
    status(StatusCode::INTERNAL_SERVER_ERROR)
}

fn decode_image(image: Value) -> Result<RgbaImage, String> {
    let bytes = match image {
        Value::String(text) => decode_base64(&text).map_err(|error| error.1)?,
        Value::Array(bytes) => image_bytes(&bytes),
        Value::Object(value) if value.get("type").and_then(Value::as_str) == Some("Buffer") => {
            image_bytes(
                value
                    .get("data")
                    .and_then(Value::as_array)
                    .ok_or("Expected Buffer data")?,
            )
        }
        _ => return Err("Expected image bytes".to_owned()),
    };
    let format = image::guess_format(&bytes).map_err(|error| error.to_string())?;
    if !matches!(
        format,
        image::ImageFormat::Bmp
            | image::ImageFormat::Gif
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Png
            | image::ImageFormat::Tiff
    ) {
        return Err("Unsupported image format".to_owned());
    }
    let mut decoder = image::ImageReader::with_format(std::io::Cursor::new(bytes), format)
        .into_decoder()
        .map_err(|error| error.to_string())?;
    let orientation = decoder.orientation().map_err(|error| error.to_string())?;
    let mut image =
        image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}

fn image_bytes(bytes: &[Value]) -> Vec<u8> {
    bytes
        .iter()
        .map(|value| {
            let number = match value {
                Value::Bool(value) => f64::from(*value),
                Value::String(value) => value.trim().parse().unwrap_or_default(),
                _ => value.as_f64().unwrap_or_default(),
            };
            number.trunc().rem_euclid(256.0) as u8
        })
        .collect()
}

async fn load_model(app: &AppState) -> Result<Arc<Captioner>, String> {
    let mut model = MODEL.lock().await;
    if let Some(model) = model.as_ref() {
        return Ok(Arc::clone(model));
    }

    let name = catalog::config_text(&app.config, "extensions.models.captioning")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let config = read_json(&model_file(app, &name, "config.json").await?).await?;
    if config["model_type"] != "vision-encoder-decoder" {
        return Err("Unsupported image captioning model type".to_owned());
    }
    let generation = match model_file(app, &name, "generation_config.json").await {
        Ok(path) => read_json(&path).await?,
        Err(_) => Value::Null,
    };
    let generation = decoder::Generation::new(config, generation);
    let processor = read_json(&model_file(app, &name, "preprocessor_config.json").await?).await?;
    let tokenizer_config =
        read_json(&model_file(app, &name, "tokenizer_config.json").await?).await?;
    let tokenizer = model_file(app, &name, "tokenizer.json").await?;
    let encoder = model_file(app, &name, "onnx/encoder_model_quantized.onnx").await?;
    let decoder = model_file(app, &name, "onnx/decoder_model_merged_quantized.onnx").await?;
    let loaded = tokio::task::spawn_blocking(move || {
        let tokenizer_data = std::fs::read(tokenizer).map_err(|error| error.to_string())?;
        let tokenizer_json: Value =
            serde_json::from_slice(&tokenizer_data).map_err(|error| error.to_string())?;
        let tokenizer = Tokenizer::from_bytes(tokenizer_data).map_err(|error| error.to_string())?;
        Ok::<_, String>(Arc::new(Captioner {
            encoder: Mutex::new(open_session(encoder)?),
            decoder: Mutex::new(open_session(decoder)?),
            generation,
            processor,
            tokenizer,
            tokenizer_config,
            has_tokenizer_decoder: !tokenizer_json["decoder"].is_null(),
        }))
    })
    .await
    .map_err(|error| error.to_string())??;
    *model = Some(Arc::clone(&loaded));
    Ok(loaded)
}

fn open_session(path: PathBuf) -> Result<Session, String> {
    Session::builder()
        .map_err(|error| error.to_string())?
        .with_intra_threads(1)
        .map_err(|error| error.to_string())?
        .with_inter_threads(1)
        .map_err(|error| error.to_string())?
        .commit_from_file(path)
        .map_err(|error| error.to_string())
}

impl Captioner {
    fn describe(&self, image: RgbaImage) -> Result<String, String> {
        let (shape, pixels) = pixels::preprocess(image, &self.processor)?;
        let encoded = {
            let pixels = Tensor::from_array((shape, pixels)).map_err(|error| error.to_string())?;
            let mut encoder = self.encoder.lock().map_err(|error| error.to_string())?;
            let mut outputs = encoder
                .run(ort::inputs!["pixel_values" => pixels])
                .map_err(|error| error.to_string())?;
            outputs
                .remove("last_hidden_state")
                .ok_or("Caption encoder did not return last_hidden_state")?
        };

        let tokens = {
            let mut decoder = self.decoder.lock().map_err(|error| error.to_string())?;
            self.generation.generate(&mut decoder, &encoded, shape)?
        };
        let text = if self.has_tokenizer_decoder {
            self.tokenizer
                .decode(&tokens, true)
                .map_err(|error| error.to_string())?
        } else {
            tokens
                .iter()
                .filter(|token| {
                    !self
                        .tokenizer
                        .get_added_vocabulary()
                        .is_special_token(&self.tokenizer.id_to_token(**token).unwrap_or_default())
                })
                .map(|token| self.tokenizer.id_to_token(*token).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let text = if self.tokenizer_config["clean_up_tokenization_spaces"]
            .as_bool()
            .unwrap_or(true)
        {
            cleanup_tokenization(text)
        } else {
            text
        };
        Ok(text
            .trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
            .to_owned())
    }
}

fn cleanup_tokenization(mut text: String) -> String {
    for (from, to) in [
        (" .", "."),
        (" ?", "?"),
        (" !", "!"),
        (" ,", ","),
        (" ' ", "'"),
        (" n't", "n't"),
        (" 'm", "'m"),
        (" 's", "'s"),
        (" 've", "'ve"),
        (" 're", "'re"),
    ] {
        text = text.replace(from, to);
    }
    text
}
