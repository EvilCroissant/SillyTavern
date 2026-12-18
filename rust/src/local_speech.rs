mod mel;
mod recognition;
mod wav;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use hf_tokenizers::Tokenizer;
use ort::{
    memory::Allocator,
    session::{Session, SessionOutputs},
    value::{DynValue, PrimitiveTensorElementType, Tensor},
};
use reqwest::Method;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    files::decode_base64,
    model_compat::status,
    storage,
    vectors::transformers::{model_file, read_json},
};

const DEFAULT_TTS: &str = "Xenova/speecht5_tts";
const VOCODER: &str = "Xenova/speecht5_hifigan";

static SYNTHESIZER: tokio::sync::Mutex<Option<(String, Arc<Synthesizer>)>> =
    tokio::sync::Mutex::const_new(None);

struct Synthesizer {
    tokenizer: Tokenizer,
    max_length: usize,
    pad_id: Option<i64>,
    normalize_speech_text: bool,
    sampling_rate: u32,
    network: Mutex<SynthesisNetwork>,
}

enum SynthesisNetwork {
    Waveform(Session),
    SpeechT5(Box<SpeechT5>),
}

struct SpeechT5 {
    encoder: Session,
    decoder: Session,
    vocoder: Option<Session>,
    mel_bins: usize,
    reduction: usize,
    encoder_heads: usize,
    decoder_heads: usize,
    hidden_size: usize,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/speech/synthesize", post(synthesize))
        .route("/api/speech/recognize", post(recognition::recognize))
}

async fn synthesize(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(value)| value).unwrap_or_default();
    match synthesize_audio(&app, body).await {
        Ok(wav) => {
            let tag = format!(
                "W/\"{:x}-{}\"",
                wav.len(),
                STANDARD_NO_PAD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, &wav))
            );
            let mut response = ([(header::CONTENT_TYPE, "audio/wav")], wav).into_response();
            if let Ok(value) = HeaderValue::from_str(&tag) {
                response.headers_mut().insert(header::ETAG, value);
            }
            response
        }
        Err(error) => {
            eprintln!("Local speech synthesis failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn synthesize_audio(app: &AppState, body: Value) -> Result<Vec<u8>, String> {
    let synthesizer = load_synthesizer(app, body.get("model")).await?;
    let speaker = decode_speaker(&body["speaker"])?;
    let needs_vocoder = {
        let network = synthesizer
            .network
            .lock()
            .map_err(|error| error.to_string())?;
        matches!(&*network, SynthesisNetwork::SpeechT5(model) if model.vocoder.is_none())
    };
    let vocoder = if needs_vocoder {
        Some(vocoder_weights(app).await?)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let mut network = synthesizer
            .network
            .lock()
            .map_err(|error| error.to_string())?;
        let ids = synthesizer.tokenize(&body["text"])?;
        let audio = match &mut *network {
            SynthesisNetwork::Waveform(session) => waveform(session, ids, synthesizer.pad_id)?,
            SynthesisNetwork::SpeechT5(model) => model.synthesize(ids, speaker, vocoder)?,
        };
        encode_wav(synthesizer.sampling_rate, &audio)
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn load_synthesizer(
    app: &AppState,
    model: Option<&Value>,
) -> Result<Arc<Synthesizer>, String> {
    let mut cached = SYNTHESIZER.lock().await;
    let name = model_name(
        app,
        model,
        cached.as_ref().map(|(name, _)| name.as_str()),
        "extensions.models.textToSpeech",
        DEFAULT_TTS,
    )?;
    if let Some((current, synthesizer)) = cached.as_ref()
        && name == *current
    {
        return Ok(synthesizer.clone());
    }
    let config = read_json(&model_file(app, &name, "config.json").await?).await?;
    let tokenizer_config =
        read_json(&model_file(app, &name, "tokenizer_config.json").await?).await?;
    let tokenizer = read_json(&model_file(app, &name, "tokenizer.json").await?).await?;
    let max_length = tokenizer_config["model_max_length"]
        .as_u64()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(usize::MAX);
    let spectrogram = config["model_type"] == "speecht5";
    let (weights, decoder, rate) = if spectrogram {
        let processor =
            read_json(&model_file(app, &name, "preprocessor_config.json").await?).await?;
        (
            model_file(app, &name, "onnx/encoder_model.onnx").await?,
            Some(model_file(app, &name, "onnx/decoder_model_merged.onnx").await?),
            processor["sampling_rate"].as_u64(),
        )
    } else {
        (
            model_file(app, &name, "onnx/model.onnx").await?,
            None,
            config["sampling_rate"].as_u64(),
        )
    };
    let sampling_rate = rate
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| *rate > 0)
        .ok_or("Missing speech model sampling rate")?;
    let synthesizer = tokio::task::spawn_blocking(move || {
        let (tokenizer, normalize_speech_text) = load_tokenizer(tokenizer, &tokenizer_config)?;
        let pad_id = tokenizer_config["pad_token"]
            .as_str()
            .or_else(|| tokenizer_config["eos_token"].as_str())
            .and_then(|token| tokenizer.token_to_id(token))
            .map(i64::from);
        let session = load_session(&weights)?;
        let network = if let Some(decoder) = decoder {
            SynthesisNetwork::SpeechT5(Box::new(SpeechT5 {
                encoder: session,
                decoder: load_session(&decoder)?,
                vocoder: None,
                mel_bins: dimension(&config, "num_mel_bins")?,
                reduction: dimension(&config, "reduction_factor")?,
                encoder_heads: dimension(&config, "encoder_attention_heads")?,
                decoder_heads: dimension(&config, "decoder_attention_heads")?,
                hidden_size: dimension(&config, "hidden_size")?,
            }))
        } else {
            SynthesisNetwork::Waveform(session)
        };
        Ok::<_, String>(Arc::new(Synthesizer {
            tokenizer,
            max_length,
            pad_id,
            normalize_speech_text,
            sampling_rate,
            network: Mutex::new(network),
        }))
    })
    .await
    .map_err(|error| error.to_string())??;
    *cached = Some((name, synthesizer.clone()));
    Ok(synthesizer)
}

fn model_name(
    app: &AppState,
    force: Option<&Value>,
    cached: Option<&str>,
    key: &str,
    default: &str,
) -> Result<String, String> {
    if let Some(force) = force.filter(|value| storage::truthy(value)) {
        return force
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "Model name must be a string".to_owned());
    }
    if force.is_none_or(|value| value == "")
        && let Some(cached) = cached
    {
        return Ok(cached.to_owned());
    }
    Ok(catalog::config_text(&app.config, key)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned()))
}

fn load_session(path: &Path) -> Result<Session, String> {
    (|| {
        Session::builder()?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .commit_from_file(path)
    })()
    .map_err(|error| error.to_string())
}

async fn vocoder_weights(app: &AppState) -> Result<PathBuf, String> {
    let filename = "onnx/model.onnx";
    let local = app.data_root.join("models").join(VOCODER).join(filename);
    if local.is_file() {
        return Ok(local);
    }
    let file = app.data_root.join("_cache").join(VOCODER).join(filename);
    if file.is_file() {
        return Ok(file);
    }
    let address = format!("https://huggingface.co/{VOCODER}/resolve/main/{filename}");
    let mut response = app
        .model_http
        .fetch(Method::GET, &address, HeaderMap::new(), None)
        .await
        .map_err(|error| error.message)?;
    if !response.status().is_success() {
        return Err(format!(
            "Speech vocoder download failed: {}",
            response.status()
        ));
    }
    let parent = file.parent().ok_or("Missing vocoder model directory")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    let mut writer =
        tokio::fs::File::from_std(temporary.reopen().map_err(|error| error.to_string())?);
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        tokio::io::AsyncWriteExt::write_all(&mut writer, &chunk)
            .await
            .map_err(|error| error.to_string())?;
    }
    tokio::io::AsyncWriteExt::flush(&mut writer)
        .await
        .map_err(|error| error.to_string())?;
    drop(writer);
    temporary
        .persist(&file)
        .map_err(|error| error.to_string())?;
    Ok(file)
}

fn dimension(config: &Value, field: &str) -> Result<usize, String> {
    config[field]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("Invalid speech model config field {field}"))
}

fn decode_speaker(speaker: &Value) -> Result<Option<Vec<f32>>, String> {
    if !storage::truthy(speaker) {
        return Ok(None);
    }
    let speaker = speaker
        .as_str()
        .ok_or("Speaker embedding must be a string")?;
    let content = if speaker.starts_with("data:") {
        speaker
            .split(',')
            .nth(1)
            .ok_or("Invalid speaker data URI")?
    } else {
        speaker
    };
    let decoded = decode_base64(content).map_err(|_| "Invalid speaker base64")?;
    let (samples, remainder) = decoded.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err("Speaker embedding must contain complete Float32 values".to_owned());
    }
    Ok(Some(
        samples.iter().copied().map(f32::from_le_bytes).collect(),
    ))
}

fn load_tokenizer(mut tokenizer: Value, config: &Value) -> Result<(Tokenizer, bool), String> {
    // The published SpeechT5 and MMS tokenizers export a word-level model without a type.
    if tokenizer["model"]["type"].is_null() && tokenizer["model"]["vocab"].is_object() {
        tokenizer["model"]["type"] = json!("WordLevel");
        tokenizer["model"]["unk_token"] = config["unk_token"].clone();
    }
    let normalize_speech_text = tokenizer["normalizer"]["type"] == "Precompiled";
    if normalize_speech_text {
        tokenizer["normalizer"] = Value::Null;
    }
    // The Rust tokenizer expects the new Metaspace serialization fields.
    fn update_metaspace(node: &mut Value) {
        if node["type"] == "Metaspace"
            && let Some(node) = node.as_object_mut()
        {
            let prefix = node.remove("add_prefix_space");
            node.entry("prepend_scheme").or_insert_with(|| {
                json!(if prefix == Some(Value::Bool(false)) {
                    "never"
                } else {
                    "always"
                })
            });
            node.entry("split").or_insert(Value::Bool(false));
        }
        if let Some(parts) = node.get_mut("pretokenizers").and_then(Value::as_array_mut) {
            for part in parts {
                update_metaspace(part);
            }
        }
    }
    update_metaspace(&mut tokenizer["pre_tokenizer"]);
    update_metaspace(&mut tokenizer["decoder"]);
    let config = serde_json::to_vec(&tokenizer).map_err(|error| error.to_string())?;
    Tokenizer::from_bytes(config)
        .map(|tokenizer| (tokenizer, normalize_speech_text))
        .map_err(|error| error.to_string())
}

fn normalize_speech_text(text: &str) -> String {
    let translated = text
        .chars()
        .filter_map(|character| match character {
            '\u{1}'..='\u{8}' | '\u{b}' | '\u{e}'..='\u{1f}' | '\u{7f}' | '\u{8f}' | '\u{9f}' => {
                None
            }
            '\t' | '\n' | '\r' | '\u{c}' | '\u{1680}' | '\u{200b}' | '\u{200c}' | '\u{200e}'
            | '\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{2581}' | '\u{feff}' | '\u{fffd}' => {
                Some(' ')
            }
            value => Some(value),
        })
        .collect::<String>();
    translated
        .split('\u{ff5e}')
        .map(|part| part.nfkc().collect::<String>())
        .collect::<Vec<_>>()
        .join("\u{ff5e}")
}

impl Synthesizer {
    fn tokenize(&self, text: &Value) -> Result<Vec<Vec<i64>>, String> {
        let inputs = match text {
            Value::String(text) => vec![text.as_str()],
            Value::Array(texts) if !texts.is_empty() => texts
                .iter()
                .map(|item| item.as_str().ok_or("Speech text must be a string"))
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("Speech text must be a string".to_owned()),
        };
        let inputs = inputs
            .into_iter()
            .map(|text| {
                if self.normalize_speech_text {
                    normalize_speech_text(text)
                } else {
                    text.to_owned()
                }
            })
            .collect::<Vec<_>>();
        self.tokenizer
            .encode_batch(inputs, true)
            .map_err(|error| error.to_string())
            .map(|encodings| {
                encodings
                    .iter()
                    .map(|encoding| {
                        encoding
                            .get_ids()
                            .iter()
                            .take(self.max_length)
                            .map(|&id| i64::from(id))
                            .collect()
                    })
                    .collect()
            })
    }
}

fn tensor<const N: usize, T: PrimitiveTensorElementType + Clone + std::fmt::Debug + 'static>(
    shape: [usize; N],
    values: Vec<T>,
) -> Result<DynValue, String> {
    if values.is_empty() && shape.contains(&0) {
        return Tensor::<T>::new(&Allocator::default(), shape)
            .map(|value| value.into_dyn())
            .map_err(|error| error.to_string());
    }
    Tensor::from_array((shape, values))
        .map(|value| value.into_dyn())
        .map_err(|error| error.to_string())
}

fn waveform(
    session: &mut Session,
    ids: Vec<Vec<i64>>,
    pad_id: Option<i64>,
) -> Result<Vec<f32>, String> {
    let width = ids.iter().map(Vec::len).max().unwrap_or_default();
    let size = [ids.len(), width];
    let mut input_ids = Vec::new();
    let mut attention_mask = Vec::new();
    for row in ids {
        let length = row.len();
        input_ids.extend(row);
        if length < width {
            let pad_id = pad_id.ok_or("Missing speech tokenizer pad token")?;
            input_ids.extend(std::iter::repeat_n(pad_id, width - length));
        }
        attention_mask.extend(std::iter::repeat_n(1_i64, length));
        attention_mask.extend(std::iter::repeat_n(0_i64, width - length));
    }
    let inputs = session
        .inputs()
        .iter()
        .map(|input| {
            let data = match input.name() {
                "input_ids" => input_ids.clone(),
                "attention_mask" => attention_mask.clone(),
                "token_type_ids" => vec![0; input_ids.len()],
                other => return Err(format!("Unsupported speech model input {other}")),
            };
            Ok((input.name().to_owned(), tensor(size, data)?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    read_float_output(
        &session.run(inputs).map_err(|error| error.to_string())?,
        "waveform",
    )
}

fn read_float_output(outputs: &SessionOutputs<'_>, name: &str) -> Result<Vec<f32>, String> {
    let (_, values) = outputs
        .get(name)
        .ok_or_else(|| format!("Speech model did not return {name}"))?
        .try_extract_tensor::<f32>()
        .map_err(|error| error.to_string())?;
    Ok(values.to_vec())
}

impl SpeechT5 {
    fn synthesize(
        &mut self,
        ids: Vec<Vec<i64>>,
        speaker: Option<Vec<f32>>,
        vocoder: Option<PathBuf>,
    ) -> Result<Vec<f32>, String> {
        if let Some(path) = vocoder
            && self.vocoder.is_none()
        {
            self.vocoder = Some(load_session(&path)?);
        }
        let speaker = speaker.ok_or("SpeechT5 requires a speaker embedding")?;
        let speaker = tensor([1, speaker.len()], speaker)?;
        let [ids] = ids.as_slice() else {
            return Err("SpeechT5 only supports one phrase per request".to_owned());
        };
        let input = tensor([1, ids.len()], ids.clone())?;
        let encoded = self
            .encoder
            .run(vec![("input_ids", input)])
            .map_err(|error| error.to_string())?;
        let hidden = encoded
            .get("encoder_outputs")
            .ok_or("Missing speech encoder outputs")?;
        let attention = encoded
            .get("encoder_attention_mask")
            .ok_or("Missing speech encoder mask")?;
        let (shape, _) = hidden
            .try_extract_tensor::<f32>()
            .map_err(|error| error.to_string())?;
        let frames = shape
            .get(1)
            .and_then(|size| usize::try_from(*size).ok())
            .ok_or("Invalid speech encoder dimensions")?;
        let limit = (frames.saturating_mul(20) / self.reduction).max(1);
        let mut cache = initial_cache(
            &self.decoder,
            self.hidden_size,
            self.encoder_heads,
            self.decoder_heads,
        )?;
        let mut sequence = tensor([1, 1, self.mel_bins], vec![0_f32; self.mel_bins])?;
        let mut spectrum = Vec::new();
        for step in 0..limit {
            let use_cache = tensor([1], vec![step != 0])?;
            let mut feeds = vec![
                ("use_cache_branch", &use_cache),
                ("output_sequence", &sequence),
                ("encoder_attention_mask", attention),
                ("speaker_embeddings", &speaker),
                ("encoder_hidden_states", hidden),
            ];
            feeds.extend(cache.iter().map(|(name, value)| (name.as_str(), value)));
            let outputs = self.decoder.run(feeds).map_err(|error| error.to_string())?;
            spectrum.extend(read_float_output(&outputs, "spectrum")?);
            if read_float_output(&outputs, "prob")?
                .iter()
                .any(|&prob| prob >= 0.5)
                || step + 1 == limit
            {
                break;
            }
            let mut next_sequence = None;
            for (name, value) in outputs {
                if name == "output_sequence_out" {
                    next_sequence = Some(value);
                } else {
                    update_past(&mut cache, step == 0, name, value);
                }
            }
            sequence = next_sequence.ok_or("Missing speech output sequence")?;
        }
        let mel = tensor([spectrum.len() / self.mel_bins, self.mel_bins], spectrum)?;
        let vocoder = self.vocoder.as_mut().ok_or("Missing speech vocoder")?;
        read_float_output(
            &vocoder
                .run(vec![("spectrogram", mel)])
                .map_err(|error| error.to_string())?,
            "waveform",
        )
    }
}

fn initial_cache(
    decoder: &Session,
    hidden: usize,
    encoder_heads: usize,
    decoder_heads: usize,
) -> Result<HashMap<String, DynValue>, String> {
    decoder
        .inputs()
        .iter()
        .filter(|input| input.name().starts_with("past_key_values."))
        .map(|input| {
            let heads = if input.name().contains(".encoder.") {
                encoder_heads
            } else {
                decoder_heads
            };
            Ok((
                input.name().to_owned(),
                tensor([1, heads, 0, hidden / heads], Vec::<f32>::new())?,
            ))
        })
        .collect()
}

fn update_past(cache: &mut HashMap<String, DynValue>, first: bool, name: &str, value: DynValue) {
    if let Some(suffix) = name.strip_prefix("present")
        && (first || !suffix.contains(".encoder."))
    {
        let name = format!("past_key_values{suffix}");
        if let Some(previous) = cache.get_mut(&name) {
            *previous = value;
        }
    }
}

fn encode_wav(rate: u32, samples: &[f32]) -> Result<Vec<u8>, String> {
    let sample_bytes = samples
        .len()
        .checked_mul(4)
        .and_then(|length| u32::try_from(length).ok())
        .ok_or("Speech waveform is too large for WAV")?;
    let riff_bytes = sample_bytes
        .checked_add(36)
        .ok_or("Speech waveform is too large for WAV")?;
    let byte_rate = rate
        .checked_mul(4)
        .ok_or("Invalid speech waveform sample rate")?;
    let mut output = Vec::with_capacity(riff_bytes as usize + 8);
    output.extend(b"RIFF");
    output.extend(riff_bytes.to_le_bytes());
    output.extend(b"WAVEfmt ");
    output.extend(16_u32.to_le_bytes());
    output.extend(3_u16.to_le_bytes()); // IEEE float
    output.extend(1_u16.to_le_bytes()); // mono
    output.extend(rate.to_le_bytes());
    output.extend(byte_rate.to_le_bytes());
    output.extend(4_u16.to_le_bytes());
    output.extend(32_u16.to_le_bytes());
    output.extend(b"data");
    output.extend(sample_bytes.to_le_bytes());
    for sample in samples {
        output.extend(sample.to_le_bytes());
    }
    Ok(output)
}
