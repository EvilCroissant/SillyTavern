use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use ort::{
    memory::Allocator,
    session::{Session, SessionInputValue},
    value::{DynValue, Tensor, TensorElementType, ValueType},
};
use serde_json::Value;

use crate::storage::truthy;

pub(super) struct Generation {
    options: Value,
    decoder: Value,
}

type Cache = HashMap<String, Arc<DynValue>>;

struct Beam {
    tokens: Vec<u32>,
    past: Option<Arc<Cache>>,
    score: f64,
    done: bool,
}

impl Generation {
    pub(super) fn new(mut config: Value, overrides: Value) -> Self {
        let decoder = config["decoder"].take();
        if let (Some(config), Value::Object(overrides)) = (config.as_object_mut(), overrides) {
            config.extend(overrides);
        }
        Self {
            options: config,
            decoder,
        }
    }

    pub(super) fn generate(
        &self,
        session: &mut Session,
        encoded: &DynValue,
        shape: [usize; 4],
    ) -> Result<Vec<u32>, String> {
        let eos = token_ids(&self.options["eos_token_id"]);
        let start = [
            "decoder_input_ids",
            "decoder_start_token_id",
            "bos_token_id",
            "eos_token_id",
        ]
        .into_iter()
        .find_map(|key| self.options.get(key).filter(|value| !value.is_null()))
        .map(token_ids)
        .filter(|ids| !ids.is_empty())
        .ok_or("Caption model has no decoder start token")?;
        let limit = self.options["max_new_tokens"].as_u64().map(|n| n as usize);
        let max_length = self.options["max_length"].as_u64().unwrap_or(20) as usize;
        let width = self.options["num_beams"].as_u64().unwrap_or(1) as usize;
        let do_sample = truthy(&self.options["do_sample"]);
        if width == 0
            || (!do_sample
                && width == 1
                && self.options["num_return_sequences"].as_u64().unwrap_or(1) > 1)
            || truthy(&self.options["return_dict_in_generate"])
        {
            return Err("Invalid caption generation options".to_owned());
        }

        let mut beams = vec![Beam {
            tokens: start,
            past: None,
            score: 0.0,
            done: false,
        }];
        let mut steps = 0;
        while beams.iter().any(|beam| !beam.done) && limit.is_none_or(|limit| steps < limit) {
            let mut next = Vec::new();
            for mut beam in beams {
                if beam.done || (limit.is_none() && beam.tokens.len() >= max_length) {
                    beam.done = true;
                    next.push(beam);
                    continue;
                }

                let (mut logits, past) = self.step(session, encoded, shape, &beam)?;
                self.process_logits(&mut logits, &beam.tokens, &eos, max_length);
                let past = Arc::new(past);
                for (token, score) in self.select(&logits, width, do_sample)? {
                    let mut tokens = beam.tokens.clone();
                    tokens.push(token);
                    next.push(Beam {
                        tokens,
                        past: Some(past.clone()),
                        score: beam.score + score,
                        done: eos.contains(&token),
                    });
                }
            }
            next.sort_by(|left, right| {
                right
                    .score
                    .partial_cmp(&left.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            next.truncate(width);
            beams = next;
            steps += 1;
        }
        beams
            .into_iter()
            .next()
            .map(|beam| beam.tokens)
            .ok_or_else(|| "Caption model returned no caption".to_owned())
    }

    fn step(
        &self,
        session: &mut Session,
        encoded: &DynValue,
        shape: [usize; 4],
        beam: &Beam,
    ) -> Result<(Vec<f32>, Cache), String> {
        let tokens = match beam.past.is_some() {
            true => &beam.tokens[beam.tokens.len() - 1..],
            false => &beam.tokens,
        };
        let values = tokens.iter().map(|id| i64::from(*id)).collect::<Vec<_>>();
        let mut inputs =
            Vec::<(String, SessionInputValue<'_>)>::with_capacity(session.inputs().len());
        for input in session.inputs() {
            let value = match input.name() {
                "input_ids" => Tensor::from_array(([1, values.len()], values.clone()))
                    .map_err(|error| error.to_string())?
                    .into(),
                "encoder_hidden_states" => encoded.into(),
                "encoder_attention_mask" => {
                    Tensor::from_array((shape, vec![1i64; shape.iter().product()]))
                        .map_err(|error| error.to_string())?
                        .into()
                }
                "use_cache_branch" => Tensor::from_array(([1], vec![beam.past.is_some()]))
                    .map_err(|error| error.to_string())?
                    .into(),
                name if name.starts_with("past_key_values.") => match beam.past.as_deref() {
                    Some(past) => past
                        .get(name)
                        .ok_or_else(|| format!("Caption decoder did not return {name}"))?
                        .as_ref()
                        .into(),
                    None => self.empty_cache(input.dtype())?.into(),
                },
                name => return Err(format!("Unsupported caption decoder input {name}")),
            };
            inputs.push((input.name().to_owned(), value));
        }

        let mut outputs = session.run(inputs).map_err(|error| error.to_string())?;
        if truthy(&self.options["output_attentions"])
            && (!outputs
                .keys()
                .any(|key| key.starts_with("decoder_attentions"))
                || !outputs
                    .keys()
                    .any(|key| key.starts_with("cross_attentions")))
        {
            return Err("Caption model did not return attention tensors".to_owned());
        }
        let (shape, values) = outputs
            .get("logits")
            .ok_or("Caption decoder returned no logits")?
            .try_extract_tensor::<f32>()
            .map_err(|error| error.to_string())?;
        let [1, sequence, vocab] = **shape else {
            return Err(format!("Invalid caption decoder logits shape {shape:?}"));
        };
        if sequence <= 0 || vocab <= 0 {
            return Err("Caption decoder returned empty logits".to_owned());
        }
        let logits = values[values.len() - vocab as usize..].to_vec();
        let present = outputs
            .keys()
            .filter(|key| key.starts_with("present."))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut past = HashMap::new();
        for output in present {
            let input = output.replacen("present.", "past_key_values.", 1);
            // The encoder cache is constant. ONNX exports can emit a zero-size value on the cached branch.
            let value = if output.contains("encoder") {
                beam.past
                    .as_deref()
                    .and_then(|past| past.get(&input))
                    .cloned()
            } else {
                None
            };
            let value = value
                .or_else(|| outputs.remove(&output).map(Arc::new))
                .ok_or("Missing caption decoder cache output")?;
            past.insert(input, value);
        }
        Ok((logits, past))
    }

    fn empty_cache(&self, input: &ValueType) -> Result<DynValue, String> {
        let ValueType::Tensor {
            ty: TensorElementType::Float32,
            shape,
            ..
        } = input
        else {
            return Err(format!("Unsupported caption decoder cache dtype {input}"));
        };
        let heads = ["n_head", "num_attention_heads", "decoder_attention_heads"]
            .into_iter()
            .find_map(|key| self.decoder[key].as_i64())
            .unwrap_or(1)
            .max(1);
        let head_dim = self.decoder["d_kv"]
            .as_i64()
            .or_else(|| {
                ["n_embd", "hidden_size", "d_model"]
                    .into_iter()
                    .find_map(|key| self.decoder[key].as_i64().map(|size| size / heads))
            })
            .unwrap_or(1);
        // The usual cache layout is batch, heads, sequence, head dimension.
        // Bloom uses batch*heads, head dimension, sequence for keys, or batch*heads, sequence, head dimension for values.
        let fallback = if shape.len() == 4 {
            vec![1, heads, 0, head_dim]
        } else {
            vec![heads, 0, head_dim]
        };
        let shape = shape
            .iter()
            .enumerate()
            .map(|(index, &value)| {
                if value >= 0 {
                    value
                } else {
                    fallback.get(index).copied().unwrap_or(0)
                }
            })
            .collect::<Vec<_>>();
        Tensor::<f32>::new(&Allocator::default(), shape)
            .map(|tensor| tensor.into_dyn())
            .map_err(|error| error.to_string())
    }

    fn process_logits(&self, logits: &mut [f32], tokens: &[u32], eos: &[u32], max_length: usize) {
        let penalty = self.options["repetition_penalty"].as_f64().unwrap_or(1.0);
        if penalty != 1.0 {
            for token in tokens {
                if let Some(score) = logits.get_mut(*token as usize) {
                    let value = f64::from(*score);
                    *score = if value < 0.0 {
                        value * penalty
                    } else {
                        value / penalty
                    } as f32;
                }
            }
        }
        let ngram = self.options["no_repeat_ngram_size"].as_u64().unwrap_or(0) as usize;
        if ngram != 0 && ngram <= tokens.len() {
            let suffix = &tokens[tokens.len() + 1 - ngram..];
            for window in tokens.windows(ngram) {
                if &window[..ngram - 1] == suffix {
                    suppress(logits, window[ngram - 1]);
                }
            }
        }
        if let Some(bad_words) = self.options["bad_words_ids"].as_array() {
            for word in bad_words {
                if let Some((&last, prefix)) = token_ids(word).split_last()
                    && (word.as_array().is_none_or(|word| word.len() != 1) || !eos.contains(&last))
                    && tokens.ends_with(prefix)
                {
                    suppress(logits, last);
                }
            }
        }
        // The original processor uses the encoder input's outer sequence length (always 1).
        if self.options["min_length"].as_u64().unwrap_or(0) as usize > tokens.len()
            || self.options["min_new_tokens"].as_u64().unwrap_or(0) as usize
                > tokens.len().saturating_sub(1)
        {
            for token in eos {
                suppress(logits, *token);
            }
        }
        if tokens.len() == 1 {
            force(logits, &token_ids(&self.options["forced_bos_token_id"]));
        }
        if tokens.len() + 1 == max_length {
            force(logits, &token_ids(&self.options["forced_eos_token_id"]));
        }
        let forced = self.options["forced_decoder_ids"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let begin = 1
            + usize::from(!self.options["forced_bos_token_id"].is_null())
            + forced
                .last()
                .and_then(|pair| pair[0].as_u64())
                .unwrap_or_default() as usize;
        if tokens.len() == begin {
            for token in token_ids(&self.options["begin_suppress_tokens"]) {
                suppress(logits, token);
            }
        }
        if let Some(token) = forced
            .iter()
            .rev()
            .find(|pair| pair[0].as_u64() == Some(tokens.len() as u64))
            .and_then(|pair| pair[1].as_u64())
            .and_then(|token| u32::try_from(token).ok())
        {
            force(logits, &[token]);
        }
    }

    fn select(
        &self,
        logits: &[f32],
        count: usize,
        sample: bool,
    ) -> Result<Vec<(u32, f64)>, String> {
        let temperature = self.options["temperature"].as_f64().unwrap_or(1.0);
        let adjusted = logits.iter().map(|&score| {
            if temperature == 1.0 {
                f64::from(score)
            } else {
                f64::from(score) / temperature
            }
        });
        if count == 1 && !sample {
            let token = adjusted
                .enumerate()
                .reduce(|best, score| if best.1 < score.1 { score } else { best })
                .ok_or("Caption decoder returned no token logits")?;
            return Ok(vec![(token.0 as u32, 0.0)]);
        }
        let mut ranked = adjusted.enumerate().collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let top_k = self.options["top_k"].as_i64().unwrap_or(50);
        if top_k > 0 {
            ranked.truncate(top_k as usize);
        }
        let highest = ranked
            .first()
            .ok_or("Caption decoder returned no candidates")?
            .1;
        let total: f64 = ranked
            .iter()
            .map(|(_, score)| (*score - highest).exp())
            .sum();
        let candidates = ranked
            .into_iter()
            .map(|(token, score)| (token as u32, (score - highest).exp() / total))
            .collect::<Vec<_>>();
        if !sample && candidates.len() < count {
            return Err("Caption beam count exceeds available tokens".to_owned());
        }
        let rng = ring::rand::SystemRandom::new();
        (0..count)
            .map(|index| {
                let (token, probability) = if sample {
                    let number = ring::rand::generate::<[u8; 8]>(&rng)
                        .map_err(|_| "Caption sampling entropy unavailable")?;
                    let mut threshold = ((u64::from_ne_bytes(number.expose()) >> 11) as f64)
                        / ((1_u64 << 53) as f64);
                    candidates
                        .iter()
                        .find(|(_, probability)| {
                            threshold -= probability;
                            threshold <= 0.0
                        })
                        .copied()
                        .unwrap_or(candidates[0])
                } else {
                    candidates[index]
                };
                Ok((token, probability.ln()))
            })
            .collect()
    }
}

fn token_ids(value: &Value) -> Vec<u32> {
    let id = |value: &Value| value.as_u64().and_then(|id| u32::try_from(id).ok());
    match value {
        Value::Array(values) => values.iter().filter_map(id).collect(),
        value => id(value).into_iter().collect(),
    }
}

fn suppress(logits: &mut [f32], token: u32) {
    if let Some(score) = logits.get_mut(token as usize) {
        *score = f32::NEG_INFINITY;
    }
}

fn force(logits: &mut [f32], tokens: &[u32]) {
    if tokens.is_empty() {
        return;
    }
    let tokens = tokens.iter().copied().collect::<HashSet<_>>();
    for (index, score) in logits.iter_mut().enumerate() {
        *score = if tokens.contains(&(index as u32)) {
            0.0
        } else {
            f32::NEG_INFINITY
        };
    }
}
