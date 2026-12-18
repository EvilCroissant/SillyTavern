use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use axum::body::Bytes;
use hf_tokenizers::{Tokenizer, utils::truncation::TruncationParams};
use ort::{
    session::Session,
    value::{Tensor, TensorElementType, ValueType},
};
use reqwest::Method;
use serde_json::Value;

use crate::{AppState, catalog, model_compat::parse_failure};

const DEFAULT_MODEL: &str = "Xenova/all-mpnet-base-v2";

struct LoadedModel {
    name: String,
    inference: Arc<InferenceModel>,
}

struct InferenceModel {
    tokenizer: Tokenizer,
    session: Mutex<Session>,
    maximum_length: usize,
}

static LOADED_MODEL: LazyLock<Mutex<Option<LoadedModel>>> = LazyLock::new(|| Mutex::new(None));
static MODEL_LOAD_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

pub async fn embeddings(
    app: &AppState,
    configured_model: &str,
    texts: &[String],
) -> Result<Vec<Vec<Value>>, String> {
    let model_name = if configured_model.is_empty() {
        DEFAULT_MODEL
    } else {
        configured_model
    };
    let model = load_model(app, model_name).await?;
    let mut vectors = Vec::with_capacity(texts.len());
    for text in texts {
        let model = model.clone();
        let text = text.clone();
        let vector = tokio::task::spawn_blocking(move || infer(&model, &text))
            .await
            .map_err(|error| error.to_string())??;
        vectors.push(
            vector
                .into_iter()
                .map(|value| {
                    serde_json::Number::from_f64(value as f64)
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                })
                .collect(),
        );
    }
    Ok(vectors)
}

async fn load_model(app: &AppState, model_name: &str) -> Result<Arc<InferenceModel>, String> {
    if let Some(model) = loaded(model_name) {
        return Ok(model);
    }

    let _guard = MODEL_LOAD_LOCK.lock().await;
    if let Some(model) = loaded(model_name) {
        return Ok(model);
    }

    let config_path = model_file(app, model_name, "config.json").await?;
    let tokenizer_path = model_file(app, model_name, "tokenizer.json").await?;
    let tokenizer_config_path = model_file(app, model_name, "tokenizer_config.json").await?;
    let onnx_path = model_file(app, model_name, "onnx/model_quantized.onnx").await?;
    let config = read_json(&config_path).await?;
    let tokenizer_config = read_json(&tokenizer_config_path).await?;
    let maximum_length = model_maximum_length(&tokenizer_config, &config);
    let tokenizer_bytes = tokio::fs::read(tokenizer_path)
        .await
        .map_err(|error| error.to_string())?;
    let mut tokenizer =
        Tokenizer::from_bytes(tokenizer_bytes).map_err(|error| error.to_string())?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: maximum_length,
            ..TruncationParams::default()
        }))
        .map_err(|error| error.to_string())?;
    let inference = tokio::task::spawn_blocking(move || {
        let session = Session::builder()
            .map_err(|error| error.to_string())?
            .with_intra_threads(1)
            .map_err(|error| error.to_string())?
            .with_inter_threads(1)
            .map_err(|error| error.to_string())?
            .commit_from_file(onnx_path)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(InferenceModel {
            tokenizer,
            session: Mutex::new(session),
            maximum_length,
        })
    })
    .await
    .map_err(|error| error.to_string())??;
    let inference = Arc::new(inference);
    *LOADED_MODEL.lock().map_err(|error| error.to_string())? = Some(LoadedModel {
        name: model_name.to_owned(),
        inference: inference.clone(),
    });
    Ok(inference)
}

fn loaded(model_name: &str) -> Option<Arc<InferenceModel>> {
    LOADED_MODEL
        .lock()
        .ok()?
        .as_ref()
        .filter(|loaded| loaded.name == model_name)
        .map(|loaded| loaded.inference.clone())
}

fn model_maximum_length(tokenizer: &Value, config: &Value) -> usize {
    tokenizer["model_max_length"]
        .as_u64()
        .filter(|length| *length > 0 && *length < 1_000_000)
        .or_else(|| config["max_position_embeddings"].as_u64())
        .or_else(|| config["max_seq_len"].as_u64())
        .unwrap_or(512) as usize
}

pub(crate) async fn model_file(
    app: &AppState,
    model_name: &str,
    filename: &str,
) -> Result<PathBuf, String> {
    if Path::new(model_name).is_absolute() {
        let path = Path::new(model_name).join(filename);
        return match tokio::fs::try_exists(&path).await {
            Ok(true) => Ok(path),
            Ok(false) => Err(format!(
                "Local Transformers model file was not found at {}",
                path.display()
            )),
            Err(error) => Err(error.to_string()),
        };
    }
    validate_model_name(model_name)?;
    let cache_root = app.data_root.join("_cache");
    let cache_path = cache_root.join(model_name).join(filename);
    if tokio::fs::try_exists(&cache_path).await.unwrap_or(false) {
        return Ok(cache_path);
    }
    if let Some(local_model) = local_model_directory(app, model_name) {
        let path = local_model.join(filename);
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(path);
        }
    }

    if !catalog::config_bool(&app.config, "extensions.models.autoDownload", true) {
        return Err(format!(
            "Local Transformers model file was not found in {}",
            cache_path.display()
        ));
    }
    tokio::fs::create_dir_all(cache_path.parent().expect("model file has a parent"))
        .await
        .map_err(|error| error.to_string())?;
    let url = format!("https://huggingface.co/{model_name}/resolve/main/{filename}");
    let response = app
        .model_http
        .fetch(Method::GET, &url, reqwest::header::HeaderMap::new(), None)
        .await
        .map_err(|error| error.message)?;
    if !response.status().is_success() {
        return Err(format!(
            "Failed to download Transformers model file {filename}: {}",
            response.status()
        ));
    }
    let content = response
        .bytes()
        .await
        .map_err(|error| parse_failure(error).message)?;
    save_model_file(&cache_path, content).await?;
    Ok(cache_path)
}

fn validate_model_name(model_name: &str) -> Result<(), String> {
    if model_name.is_empty()
        || model_name.starts_with('/')
        || model_name.contains('\\')
        || model_name
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err("Invalid Transformers model name".to_owned());
    }
    Ok(())
}

fn local_model_directory(app: &AppState, model_name: &str) -> Option<PathBuf> {
    let path = Path::new(model_name);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    if validate_model_name(model_name).is_err() {
        return None;
    }
    Some(app.data_root.join("models").join(model_name))
}

pub(crate) async fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

async fn save_model_file(path: &Path, bytes: Bytes) -> Result<(), String> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&temporary, bytes)
        .await
        .map_err(|error| error.to_string())?;
    if let Err(error) = tokio::fs::rename(&temporary, path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error.to_string());
    }
    Ok(())
}

fn infer(model: &InferenceModel, text: &str) -> Result<Vec<f32>, String> {
    let encoding = model
        .tokenizer
        .encode(text, true)
        .map_err(|error| error.to_string())?;
    let ids = encoding.get_ids();
    if ids.is_empty() {
        return Err("Transformers tokenizer returned an empty sequence".to_owned());
    }
    let attention = encoding.get_attention_mask();
    let token_types = encoding.get_type_ids();
    let positions = (0..ids.len()).map(|index| index as i64).collect::<Vec<_>>();
    let ids = ids.iter().map(|id| i64::from(*id)).collect::<Vec<_>>();
    let attention = attention
        .iter()
        .map(|mask| i64::from(*mask))
        .collect::<Vec<_>>();
    let token_types = token_types
        .iter()
        .map(|value| i64::from(*value))
        .collect::<Vec<_>>();
    let global_attention = vec![0; attention.len()];

    let mut session = model.session.lock().map_err(|error| error.to_string())?;
    let mut inputs = Vec::with_capacity(session.inputs().len());
    for input in session.inputs() {
        let values = match input.name() {
            "input_ids" => &ids,
            "attention_mask" => &attention,
            "token_type_ids" => &token_types,
            "position_ids" => &positions,
            "global_attention_mask" => &global_attention,
            name => return Err(format!("Unsupported Transformers model input {name}")),
        };
        if values.len() > model.maximum_length {
            return Err("Transformers tokenizer exceeded the model input length".to_owned());
        }
        let shape = vec![1, values.len()];
        let dtype = match input.dtype() {
            ValueType::Tensor { ty, .. } => *ty,
            _ => {
                return Err(format!(
                    "Unsupported Transformers input type for {}",
                    input.name()
                ));
            }
        };
        let tensor = match dtype {
            TensorElementType::Int64 => Tensor::from_array((shape, values.clone()))
                .map_err(|error| error.to_string())?
                .into_dyn(),
            TensorElementType::Int32 => Tensor::from_array((
                shape,
                values.iter().map(|value| *value as i32).collect::<Vec<_>>(),
            ))
            .map_err(|error| error.to_string())?
            .into_dyn(),
            _ => return Err(format!("Unsupported Transformers input dtype {dtype}")),
        };
        inputs.push((input.name().to_owned(), tensor));
    }

    let outputs = session.run(inputs).map_err(|error| error.to_string())?;
    let hidden = if let Some(hidden) = outputs
        .get("last_hidden_state")
        .or_else(|| outputs.get("logits"))
    {
        hidden
    } else {
        let name = outputs
            .keys()
            .next()
            .ok_or_else(|| "Transformers model returned no output tensors".to_owned())?;
        outputs
            .get(name)
            .ok_or_else(|| "Transformers model returned no output tensors".to_owned())?
    };
    let (shape, values) = hidden
        .try_extract_tensor::<f32>()
        .map_err(|error| error.to_string())?;
    if shape.len() != 3 || shape[0] != 1 || shape[1] <= 0 || shape[2] <= 0 {
        return Err(format!("Unsupported Transformers output shape {shape:?}"));
    }
    mean_pool_normalize(
        values,
        attention.iter().map(|mask| *mask as f32).collect(),
        shape[1] as usize,
        shape[2] as usize,
    )
}

fn mean_pool_normalize(
    hidden: &[f32],
    attention: Vec<f32>,
    sequence_length: usize,
    embedding_size: usize,
) -> Result<Vec<f32>, String> {
    if hidden.len() != sequence_length * embedding_size || attention.len() != sequence_length {
        return Err("Transformers output does not match the attention mask".to_owned());
    }
    let count = attention.iter().sum::<f32>();
    let mut embedding = Vec::with_capacity(embedding_size);
    for feature in 0..embedding_size {
        let mut sum = 0.0_f64;
        for (position, mask) in attention.iter().enumerate() {
            sum += f64::from(hidden[position * embedding_size + feature]) * f64::from(*mask);
        }
        embedding.push((sum / f64::from(count)) as f32);
    }
    let mut squared_norm = 0.0_f32;
    for value in &embedding {
        squared_norm += value * value;
    }
    let norm = squared_norm.sqrt();
    for value in &mut embedding {
        *value /= norm;
    }
    Ok(embedding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mean_pooling_uses_attention_mask_before_normalizing() {
        let hidden = [1.0, 0.0, 0.0, 2.0, 100.0, 100.0];
        let vector = mean_pool_normalize(&hidden, vec![1.0, 1.0, 0.0], 3, 2).unwrap();
        assert!((vector[0] - 0.4472136).abs() < 1e-6);
        assert!((vector[1] - 0.8944272).abs() < 1e-6);
    }

    #[test]
    fn model_length_uses_tokenizer_config_before_model_config() {
        assert_eq!(
            model_maximum_length(
                &serde_json::json!({"model_max_length": 384}),
                &serde_json::json!({"max_position_embeddings": 512})
            ),
            384
        );
        assert_eq!(
            model_maximum_length(
                &serde_json::json!({"model_max_length": 1_000_000_000}),
                &serde_json::json!({"max_position_embeddings": 256})
            ),
            256
        );
    }
}
