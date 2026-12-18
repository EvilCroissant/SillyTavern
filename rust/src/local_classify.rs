use std::{
    cmp::Ordering,
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use hf_tokenizers::Tokenizer;
use ort::{
    session::Session,
    value::{Tensor, TensorElementType, ValueType},
};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    model_compat::status,
    vectors::transformers::{model_file, read_json},
};

const DEFAULT_MODEL: &str = "Cohee/distilbert-base-uncased-go-emotions-onnx";
const CACHE_CAPACITY: usize = 256;
const MAX_CACHE_TEXT_BYTES: usize = 4096;

static MODEL: tokio::sync::Mutex<Option<Arc<Classifier>>> = tokio::sync::Mutex::const_new(None);

struct Classifier {
    tokenizer: Tokenizer,
    maximum_length: Option<usize>,
    pad_id: Option<u32>,
    session: Mutex<Session>,
    labels: Value,
    label_ids: Value,
    multi_label: bool,
    results: Mutex<VecDeque<(String, Value)>>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/extra/classify", post(classify))
        .route("/api/extra/classify/", post(classify))
        .route("/api/extra/classify/labels", post(labels))
}

async fn labels(Profile(app): Profile) -> Response {
    let result = async {
        let model = load_model(&app).await?;
        let labels = match &model.label_ids {
            Value::Object(ids) => {
                let mut names = ids.keys().collect::<Vec<_>>();
                names.sort_by_key(|name| {
                    name.parse::<u32>()
                        .ok()
                        .filter(|index| *index != u32::MAX && index.to_string() == **name)
                        .unwrap_or(u32::MAX)
                });
                json!(names)
            }
            Value::Array(labels) => {
                json!((0..labels.len()).map(|i| i.to_string()).collect::<Vec<_>>())
            }
            Value::String(text) => {
                json!(
                    (0..text.encode_utf16().count())
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                )
            }
            Value::Null => return Err("Classifier config is missing label2id".to_owned()),
            _ => json!([]),
        };
        Ok(json!({ "labels": labels }))
    }
    .await;
    response(result)
}

async fn classify(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result = async {
        let text = body.and_then(|Json(mut body)| body.get_mut("text").map(Value::take));
        let model = load_model(&app).await?;
        let classification = tokio::task::spawn_blocking(move || match text {
            Some(Value::String(text)) => model.classify_text(text),
            Some(Value::Array(texts)) if !texts.is_empty() => {
                let texts = texts
                    .iter()
                    .map(|text| text.as_str().ok_or("Classification requires string input"))
                    .collect::<Result<Vec<_>, _>>()?;
                model.infer(&texts).map(Value::Array)
            }
            _ => Err("Classification requires string input".to_owned()),
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok(json!({ "classification": classification }))
    }
    .await;
    response(result)
}

fn response(result: Result<Value, String>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("Local text classification failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn load_model(app: &AppState) -> Result<Arc<Classifier>, String> {
    let mut pipeline = MODEL.lock().await;
    if let Some(model) = pipeline.as_ref() {
        return Ok(model.clone());
    }
    let name = catalog::config_text(&app.config, "extensions.models.classification")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let config = read_json(&model_file(app, &name, "config.json").await?).await?;
    let tokenizer_config =
        read_json(&model_file(app, &name, "tokenizer_config.json").await?).await?;
    let tokenizer = model_file(app, &name, "tokenizer.json").await?;
    let weights = model_file(app, &name, "onnx/model_quantized.onnx").await?;
    let model = tokio::task::spawn_blocking(move || {
        let mut tokenizer = Tokenizer::from_file(tokenizer).map_err(|error| error.to_string())?;
        tokenizer.with_padding(None);
        tokenizer
            .with_truncation(None)
            .map_err(|error| error.to_string())?;
        let pad_id = ["pad_token", "eos_token"]
            .into_iter()
            .find_map(|key| {
                let token = &tokenizer_config[key];
                token.as_str().or_else(|| token["content"].as_str())
            })
            .and_then(|token| tokenizer.token_to_id(token));
        let maximum_length = tokenizer_config["model_max_length"]
            .as_u64()
            .and_then(|length| usize::try_from(length).ok());
        let session = Session::builder()
            .map_err(|error| error.to_string())?
            .with_intra_threads(1)
            .map_err(|error| error.to_string())?
            .with_inter_threads(1)
            .map_err(|error| error.to_string())?
            .commit_from_file(weights)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(Arc::new(Classifier {
            tokenizer,
            maximum_length,
            pad_id,
            session: Mutex::new(session),
            labels: config["id2label"].clone(),
            label_ids: config["label2id"].clone(),
            multi_label: config["problem_type"] == "multi_label_classification",
            results: Mutex::new(VecDeque::new()),
        }))
    })
    .await
    .map_err(|error| error.to_string())??;
    *pipeline = Some(model.clone());
    Ok(model)
}

impl Classifier {
    fn classify_text(&self, text: String) -> Result<Value, String> {
        let cacheable = text.len() <= MAX_CACHE_TEXT_BYTES;
        if cacheable
            && let Some((_, prediction)) = self
                .results
                .lock()
                .map_err(|error| error.to_string())?
                .iter()
                .find(|(cached, _)| *cached == text)
        {
            return Ok(prediction.clone());
        }
        let result = self
            .infer(&[&text])?
            .pop()
            .ok_or("Classifier returned no result")?;
        if cacheable {
            let mut results = self.results.lock().map_err(|error| error.to_string())?;
            if results.len() >= CACHE_CAPACITY {
                results.pop_front();
            }
            results.push_back((text, result.clone()));
        }
        Ok(result)
    }

    fn infer(&self, texts: &[&str]) -> Result<Vec<Value>, String> {
        let encodings = texts
            .iter()
            .map(|text| self.tokenizer.encode(*text, true))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let length = encodings
            .iter()
            .map(|encoding| encoding.len())
            .max()
            .unwrap_or(0);
        // Transformers.js truncates the post-processed token sequence before right padding.
        let length = length.min(self.maximum_length.unwrap_or(length));
        let mut session = self.session.lock().map_err(|error| error.to_string())?;
        let mut inputs = Vec::with_capacity(session.inputs().len());
        for input in session.inputs() {
            let mut values = Vec::with_capacity(texts.len() * length);
            for encoding in &encodings {
                let (field, pad) = match input.name() {
                    "input_ids" => (encoding.get_ids(), self.pad_id),
                    "attention_mask" => (encoding.get_attention_mask(), Some(0)),
                    "token_type_ids" => (encoding.get_type_ids(), Some(0)),
                    name => return Err(format!("Unsupported classifier input {name}")),
                };
                values.extend(field.iter().take(length).map(|value| i64::from(*value)));
                if let Some(padding) = length.checked_sub(field.len()).filter(|count| *count > 0) {
                    values.extend(std::iter::repeat_n(
                        i64::from(pad.ok_or("Classifier tokenizer is missing a pad token")?),
                        padding,
                    ));
                }
            }
            let shape = [texts.len(), length];
            let tensor = match input.dtype() {
                ValueType::Tensor {
                    ty: TensorElementType::Int64,
                    ..
                } => Tensor::from_array((shape, values)).map(|tensor| tensor.into_dyn()),
                ValueType::Tensor {
                    ty: TensorElementType::Int32,
                    ..
                } => {
                    let values = values
                        .into_iter()
                        .map(|value| value as i32)
                        .collect::<Vec<_>>();
                    Tensor::from_array((shape, values)).map(|tensor| tensor.into_dyn())
                }
                dtype => return Err(format!("Unsupported classifier input dtype {dtype}")),
            }
            .map_err(|error| error.to_string())?;
            inputs.push((input.name().to_owned(), tensor));
        }

        let outputs = session.run(inputs).map_err(|error| error.to_string())?;
        let logits = outputs
            .get("logits")
            .ok_or("Classifier returned no logits")?;
        match logits.dtype() {
            ValueType::Tensor {
                ty: TensorElementType::Float32,
                ..
            } => {
                let (shape, values) = logits
                    .try_extract_tensor::<f32>()
                    .map_err(|error| error.to_string())?;
                self.rank(shape, values, texts.len(), |value| (value as f32) as f64)
            }
            ValueType::Tensor {
                ty: TensorElementType::Float64,
                ..
            } => {
                let (shape, values) = logits
                    .try_extract_tensor::<f64>()
                    .map_err(|error| error.to_string())?;
                self.rank(shape, values, texts.len(), |value| value)
            }
            dtype => Err(format!("Unsupported classifier output dtype {dtype}")),
        }
    }

    fn rank<T: Copy + Into<f64>>(
        &self,
        shape: &[i64],
        values: &[T],
        batch: usize,
        round: impl Fn(f64) -> f64,
    ) -> Result<Vec<Value>, String> {
        let [rows, columns] = shape else {
            return Err(format!("Unexpected classifier tensor shape {shape:?}"));
        };
        if *rows != batch as i64 || *columns <= 0 || self.labels.is_null() {
            return Err("Invalid classifier logits or id2label".to_owned());
        }
        let result = values
            .chunks_exact(*columns as usize)
            .map(|row| {
                let probabilities = if self.multi_label {
                    row.iter()
                        .map(|value| round(1.0 / (1.0 + (-(*value).into()).exp())))
                        .collect::<Vec<_>>()
                } else {
                    // The JS Float32Array rounds both the exponentials and final probabilities.
                    let max = row
                        .iter()
                        .map(|value| (*value).into())
                        .fold(f64::NEG_INFINITY, f64::max);
                    let mut exps = row
                        .iter()
                        .map(|value| round(((*value).into() - max).exp()))
                        .collect::<Vec<_>>();
                    let total = exps.iter().sum::<f64>();
                    for exponent in &mut exps {
                        *exponent = round(*exponent / total);
                    }
                    exps
                };
                let mut ranked = probabilities.into_iter().enumerate().collect::<Vec<_>>();
                ranked
                    .sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
                Value::Array(
                    ranked
                        .into_iter()
                        .take(5)
                        .map(|(index, score)| {
                            let label = self
                                .labels
                                .get(index)
                                .or_else(|| self.labels.get(index.to_string()));
                            let mut record = json!({});
                            if let Some(label) = label {
                                record["label"] = label.clone();
                            }
                            record["score"] = json!(score);
                            record
                        })
                        .collect(),
                )
            })
            .collect();
        Ok(result)
    }
}
