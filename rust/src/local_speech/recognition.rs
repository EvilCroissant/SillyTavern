use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use hf_tokenizers::Tokenizer;
use ort::{session::Session, value::DynValue};
use serde_json::{Value, json};

use super::{
    dimension, load_session, load_tokenizer, mel::Mel, model_name, tensor, update_past, wav,
};
use crate::{
    AppState,
    accounts::Profile,
    model_compat::status,
    storage,
    vectors::transformers::{model_file, read_json},
};

const DEFAULT_MODEL: &str = "Xenova/whisper-small";

static RECOGNIZER: tokio::sync::Mutex<Option<(String, Arc<Recognizer>)>> =
    tokio::sync::Mutex::const_new(None);

struct Recognizer {
    tokenizer: Tokenizer,
    network: Mutex<RecognitionNetwork>,
}

enum RecognitionNetwork {
    Ctc { model: Session, normalize: bool },
    Whisper(Box<Whisper>),
}

struct Whisper {
    encoder: Session,
    decoder: Session,
    features: Mel,
    config: Value,
    start: i64,
    end: Vec<i64>,
    max_length: usize,
    width: usize,
    encoder_heads: usize,
    decoder_heads: usize,
}

pub(super) async fn recognize(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(value)| value).unwrap_or_default();
    match recognize_audio(&app, body).await {
        Ok(text) => Json(json!({ "text": text })).into_response(),
        Err(error) => {
            eprintln!("Local speech recognition failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn recognize_audio(app: &AppState, body: Value) -> Result<String, String> {
    let recognizer = load_recognizer(app, body.get("model")).await?;
    tokio::task::spawn_blocking(move || {
        let audio = body["audio"].as_str().ok_or("WAV audio must be a string")?;
        let samples = wav::decode(audio)?;
        let mut network = recognizer
            .network
            .lock()
            .map_err(|error| error.to_string())?;
        match &mut *network {
            RecognitionNetwork::Ctc { model, normalize } => {
                ctc(model, &recognizer.tokenizer, samples, *normalize)
            }
            RecognitionNetwork::Whisper(model) => {
                model.transcribe(&recognizer.tokenizer, samples, &body["lang"])
            }
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn load_recognizer(app: &AppState, model: Option<&Value>) -> Result<Arc<Recognizer>, String> {
    let mut cached = RECOGNIZER.lock().await;
    let name = model_name(
        app,
        model,
        cached.as_ref().map(|(name, _)| name.as_str()),
        "extensions.models.speechToText",
        DEFAULT_MODEL,
    )?;
    if let Some((current, recognizer)) = cached.as_ref()
        && name == *current
    {
        return Ok(recognizer.clone());
    }
    let config = read_json(&model_file(app, &name, "config.json").await?).await?;
    let processor = read_json(&model_file(app, &name, "preprocessor_config.json").await?).await?;
    let tokenizer_config =
        read_json(&model_file(app, &name, "tokenizer_config.json").await?).await?;
    let tokenizer = read_json(&model_file(app, &name, "tokenizer.json").await?).await?;
    let whisper = config["model_type"] == "whisper";
    let (weights, decoder) = if whisper {
        (
            model_file(app, &name, "onnx/encoder_model_quantized.onnx").await?,
            Some(model_file(app, &name, "onnx/decoder_model_merged_quantized.onnx").await?),
        )
    } else if matches!(
        config["model_type"].as_str(),
        Some("wav2vec2" | "wav2vec2-bert" | "hubert")
    ) {
        (
            model_file(app, &name, "onnx/model_quantized.onnx").await?,
            None,
        )
    } else {
        return Err("Unsupported local speech recognition model".to_owned());
    };
    let generation = if whisper {
        match model_file(app, &name, "generation_config.json").await {
            Ok(path) => read_json(&path).await?,
            Err(_) => Value::Null,
        }
    } else {
        Value::Null
    };
    let recognizer = tokio::task::spawn_blocking(move || {
        let (tokenizer, _) = load_tokenizer(tokenizer, &tokenizer_config)?;
        let session = load_session(&weights)?;
        let network = if let Some(decoder) = decoder {
            let mut config = config;
            if let Some(generation) = generation.as_object() {
                for (key, value) in generation {
                    config[key] = value.clone();
                }
            }
            let start = config["decoder_start_token_id"]
                .as_i64()
                .or_else(|| config["bos_token_id"].as_i64())
                .or_else(|| config["eos_token_id"].as_i64())
                .ok_or("Missing Whisper decoder start token")?;
            let end = token_ids(&config["eos_token_id"]);
            let max_length = config["max_new_tokens"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .or_else(|| config["max_length"].as_u64())
                .unwrap_or(20) as usize;
            RecognitionNetwork::Whisper(Box::new(Whisper {
                encoder: session,
                decoder: load_session(&decoder)?,
                features: Mel::load(&processor)?,
                start,
                end,
                max_length,
                width: dimension(&config, "d_model")?,
                encoder_heads: dimension(&config, "encoder_attention_heads")?,
                decoder_heads: dimension(&config, "decoder_attention_heads")?,
                config,
            }))
        } else {
            RecognitionNetwork::Ctc {
                model: session,
                normalize: storage::truthy(&processor["do_normalize"]),
            }
        };
        Ok::<_, String>(Arc::new(Recognizer {
            tokenizer,
            network: Mutex::new(network),
        }))
    })
    .await
    .map_err(|error| error.to_string())??;
    *cached = Some((name, recognizer.clone()));
    Ok(recognizer)
}

fn token_ids(value: &Value) -> Vec<i64> {
    match value {
        Value::Number(value) => value.as_i64().into_iter().collect(),
        Value::Array(values) => values.iter().filter_map(Value::as_i64).collect(),
        _ => Vec::new(),
    }
}

fn ctc(
    session: &mut Session,
    tokenizer: &Tokenizer,
    samples: Vec<f64>,
    normalize: bool,
) -> Result<String, String> {
    let mut data = samples
        .into_iter()
        .map(|value| value as f32)
        .collect::<Vec<_>>();
    if normalize && !data.is_empty() {
        let mean = data.iter().map(|&value| f64::from(value)).sum::<f64>() / data.len() as f64;
        let variance = data
            .iter()
            .map(|&value| (f64::from(value) - mean).powi(2))
            .sum::<f64>()
            / data.len() as f64;
        for value in &mut data {
            *value = ((f64::from(*value) - mean) / (variance + 1.0e-7).sqrt()) as f32;
        }
    }
    let length = data.len();
    let samples = tensor([1, length], data)?;
    let mask = session
        .inputs()
        .iter()
        .any(|input| input.name() == "attention_mask")
        .then(|| tensor([1, length], vec![1_i64; length]))
        .transpose()?;
    let mut inputs = vec![("input_values", &samples)];
    if let Some(mask) = &mask {
        inputs.push(("attention_mask", mask));
    }
    let outputs = session.run(inputs).map_err(|error| error.to_string())?;
    let logits = outputs.get("logits").ok_or("Missing CTC logits")?;
    let (shape, logits) = logits
        .try_extract_tensor::<f32>()
        .map_err(|error| error.to_string())?;
    let vocab = shape
        .last()
        .copied()
        .filter(|size| *size > 0)
        .ok_or("Invalid CTC logits dimensions")? as usize;
    let tokens = logits
        .chunks_exact(vocab)
        .map(|logits| argmax(logits, |_| true).map(|token| token as u32))
        .collect::<Result<Vec<_>, _>>()?;
    tokenizer
        .decode(&tokens, false)
        .map_err(|error| error.to_string())
}

impl Whisper {
    fn transcribe(
        &mut self,
        tokenizer: &Tokenizer,
        samples: Vec<f64>,
        lang: &Value,
    ) -> Result<String, String> {
        let forced = whisper_prompt(tokenizer, &self.config, lang)?;
        let no_timestamps = *forced
            .get(&3)
            .ok_or("Missing Whisper no-timestamps token")?;
        let suppress = token_ids(&self.config["begin_suppress_tokens"]);
        let forced_bos = self.config["forced_bos_token_id"].as_i64();
        let forced_eos = token_ids(&self.config["forced_eos_token_id"])
            .first()
            .copied();
        let min_length = self.config["min_length"]
            .as_u64()
            .unwrap_or(0)
            .max(self.config["min_new_tokens"].as_u64().unwrap_or(0))
            as usize;
        let features = self.features.features(samples)?;
        let encoded = self
            .encoder
            .run(vec![("input_features", features)])
            .map_err(|error| error.to_string())?;
        let hidden = encoded
            .get("last_hidden_state")
            .ok_or("Missing Whisper encoder state")?;
        let mut cache = super::initial_cache(
            &self.decoder,
            self.width,
            self.encoder_heads,
            self.decoder_heads,
        )?;
        let accepts_cache = self
            .decoder
            .inputs()
            .iter()
            .any(|input| input.name() == "use_cache_branch");
        let mut tokens = vec![self.start];
        while tokens.len() < self.max_length {
            let step = tokens.len();
            let input_tokens = if step == 1 || !accepts_cache {
                &tokens[..]
            } else {
                &tokens[step - 1..]
            };
            let ids = tensor([1, input_tokens.len()], input_tokens.to_vec())?;
            let cache_enabled = tensor([1], vec![step > 1])?;
            let mut inputs = vec![("input_ids", &ids), ("encoder_hidden_states", hidden)];
            if accepts_cache {
                inputs.push(("use_cache_branch", &cache_enabled));
            }
            inputs.extend(cache.iter().map(|(name, tensor)| (name.as_str(), tensor)));
            let outputs = self
                .decoder
                .run(inputs)
                .map_err(|error| error.to_string())?;
            let next = forced
                .get(&step)
                .copied()
                .or_else(|| (step == 1).then_some(forced_bos).flatten())
                .or_else(|| {
                    (step + 1 == self.max_length)
                        .then_some(forced_eos)
                        .flatten()
                });
            let token = if let Some(token) = next {
                token
            } else {
                let logits = outputs
                    .get("logits")
                    .ok_or("Missing Whisper decoder logits")?;
                predict(logits, |id| {
                    (step >= min_length || !self.end.contains(&id))
                        && (step != 3 + usize::from(forced_bos.is_some())
                            || !suppress.contains(&id))
                })?
            };
            tokens.push(token);
            if self.end.contains(&token) {
                break;
            }
            for (name, value) in outputs {
                update_past(&mut cache, step == 1, name, value);
            }
        }
        let tokens = tokens
            .into_iter()
            .filter(|&token| token <= no_timestamps)
            .filter_map(|token| u32::try_from(token).ok())
            .collect::<Vec<_>>();
        tokenizer
            .decode(&tokens, true)
            .map_err(|error| error.to_string())
    }
}

fn whisper_prompt(
    tokenizer: &Tokenizer,
    config: &Value,
    lang: &Value,
) -> Result<HashMap<usize, i64>, String> {
    let lookup = |token| {
        tokenizer
            .token_to_id(token)
            .map(i64::from)
            .ok_or_else(|| format!("Missing Whisper token {token}"))
    };
    let mut tokens = HashMap::from([
        (2, lookup("<|transcribe|>")?),
        (3, lookup("<|notimestamps|>")?),
    ]);
    if storage::truthy(lang) {
        let name = lang
            .as_str()
            .ok_or("Whisper language must be a string")?
            .to_lowercase();
        let languages = include_str!("whisper_languages.txt");
        let code = languages
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find_map(|(code, alias)| (code == name || alias == name).then_some(code))
            .ok_or("Unsupported Whisper language")?;
        let token = format!("<|{code}|>");
        let id = config["lang_to_id"][&token]
            .as_i64()
            .or_else(|| tokenizer.token_to_id(&token).map(i64::from))
            .ok_or("Whisper language token does not exist")?;
        tokens.insert(1, id);
    }
    Ok(tokens)
}

fn argmax(values: &[f32], allowed: impl Fn(i64) -> bool) -> Result<i64, String> {
    let mut best = None;
    for (id, &score) in values.iter().enumerate() {
        let id = id as i64;
        if allowed(id) && best.is_none_or(|(_, previous)| score > previous) {
            best = Some((id, score));
        }
    }
    best.map(|(id, _)| id)
        .ok_or_else(|| "Recognition returned no selectable tokens".to_owned())
}

fn predict(value: &DynValue, allowed: impl Fn(i64) -> bool) -> Result<i64, String> {
    let (shape, logits) = value
        .try_extract_tensor::<f32>()
        .map_err(|error| error.to_string())?;
    let width = shape
        .last()
        .copied()
        .filter(|size| *size > 0)
        .ok_or("Invalid Whisper logits dimensions")? as usize;
    let start = logits
        .len()
        .checked_sub(width)
        .ok_or("Missing Whisper logits")?;
    argmax(&logits[start..], allowed)
}
