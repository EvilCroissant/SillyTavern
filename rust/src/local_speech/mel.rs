use std::f64::consts::{PI, TAU};

use ort::value::DynValue;
use serde_json::Value;

use super::{dimension, tensor};

pub(super) struct Mel {
    samples: usize,
    frames: usize,
    hop: usize,
    fft: usize,
    window: Vec<f64>,
    filters: Vec<Vec<(usize, f64)>>,
}

impl Mel {
    pub(super) fn load(config: &Value) -> Result<Self, String> {
        let fft = dimension(config, "n_fft")?;
        let bins = fft / 2 + 1;
        let size = dimension(config, "feature_size")?;
        let rate = dimension(config, "sampling_rate")?;
        let filters = if let Some(filters) = config["mel_filters"].as_array() {
            filters
                .iter()
                .map(|row| {
                    let row = row
                        .as_array()
                        .filter(|row| row.len() == bins)
                        .ok_or("Invalid Whisper filter row")?;
                    row.iter()
                        .enumerate()
                        .map(|(index, value)| {
                            value
                                .as_f64()
                                .map(|weight| (index, weight))
                                .ok_or("Invalid Whisper filter weight")
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            slaney_filters(size, bins, rate)
        };
        if fft < 2 || filters.len() != size {
            return Err("Invalid Whisper feature configuration".to_owned());
        }
        Ok(Self {
            samples: dimension(config, "n_samples")?,
            frames: dimension(config, "nb_max_frames")?,
            hop: dimension(config, "hop_length")?,
            fft,
            window: (0..fft)
                .map(|index| 0.5 - 0.5 * (TAU * index as f64 / fft as f64).cos())
                .collect(),
            filters,
        })
    }

    pub(super) fn features(&self, mut samples: Vec<f64>) -> Result<DynValue, String> {
        samples.resize(self.samples, 0.0);
        let side = self.fft.div_ceil(2);
        let fft = Fft::new(self.fft);
        let mut input = vec![[0.0; 2]; self.fft];
        let mut spectrum = input.clone();
        let mut magnitudes = vec![0.0; self.fft / 2 + 1];
        let available = self
            .frames
            .min(1 + (samples.len() + 2 * side - self.fft) / self.hop);
        let mut features = vec![0_f32; self.filters.len() * self.frames];
        for frame in 0..available {
            for (index, (value, window)) in input.iter_mut().zip(&self.window).enumerate() {
                let position = frame * self.hop + index;
                let position = reflect(position as isize - side as isize, samples.len());
                *value = [f64::from(samples[position] as f32) * window, 0.0];
            }
            fft.transform(&input, 0, 1, &mut spectrum);
            for (power, [real, imag]) in magnitudes.iter_mut().zip(&spectrum) {
                *power = real * real + imag * imag;
            }
            for (channel, filter) in self.filters.iter().enumerate() {
                let energy = filter
                    .iter()
                    .map(|&(bin, weight)| magnitudes[bin] * weight)
                    .sum::<f64>();
                features[channel * available + frame] = energy.max(1.0e-10) as f32;
            }
        }
        for energy in features.iter_mut().take(self.filters.len() * available) {
            *energy = f64::from(*energy).log10() as f32;
        }
        let peak = features.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for energy in &mut features {
            *energy = ((f64::from(*energy).max(f64::from(peak) - 8.0) + 4.0) / 4.0) as f32;
        }
        tensor([1, self.filters.len(), self.frames], features)
    }
}

fn reflect(index: isize, length: usize) -> usize {
    if length == 1 {
        return 0;
    }
    let end = length as isize - 1;
    let wrapped = index.rem_euclid(2 * end);
    wrapped.min(2 * end - wrapped) as usize
}

fn slaney_filters(size: usize, bins: usize, rate: usize) -> Vec<Vec<(usize, f64)>> {
    let log_step = f64::ln(6.4) / 27.0;
    let mel_max = 15.0 + (8_f64).ln() / log_step;
    let frequencies = (0..size + 2)
        .map(|index| {
            let mel = mel_max * index as f64 / (size + 1) as f64;
            if mel < 15.0 {
                mel * (200.0 / 3.0)
            } else {
                1000.0 * (log_step * (mel - 15.0)).exp()
            }
        })
        .collect::<Vec<_>>();
    frequencies
        .windows(3)
        .map(|edges| {
            let norm = 2.0 / (edges[2] - edges[0]);
            (0..bins)
                .filter_map(|index| {
                    let hz = (rate / 2) as f64 * index as f64 / (bins - 1) as f64;
                    let up = (hz - edges[0]) / (edges[1] - edges[0]);
                    let down = (edges[2] - hz) / (edges[2] - edges[1]);
                    let weight = up.min(down);
                    (weight > 0.0).then_some((index, norm * weight))
                })
                .collect()
        })
        .collect()
}

/// Mixed-radix FFT with twiddle factors shared by all audio frames.
struct Fft {
    roots: Vec<[f64; 2]>,
    radix: usize,
    child: Option<Box<Fft>>,
}

impl Fft {
    fn new(length: usize) -> Self {
        let radix = (2..=length)
            .find(|index| length.is_multiple_of(*index))
            .unwrap_or(1);
        Self {
            roots: (0..length)
                .map(|index| {
                    let angle = -2.0 * PI * index as f64 / length as f64;
                    [angle.cos(), angle.sin()]
                })
                .collect(),
            radix,
            child: (radix < length).then(|| Box::new(Self::new(length / radix))),
        }
    }

    fn transform(&self, input: &[[f64; 2]], offset: usize, stride: usize, output: &mut [[f64; 2]]) {
        if let Some(child) = &self.child {
            let width = output.len() / self.radix;
            for (part, dest) in output.chunks_exact_mut(width).enumerate() {
                child.transform(input, offset + part * stride, stride * self.radix, dest);
            }
            // Combine one column at a time so all inputs are read before any of it is replaced.
            let mut column = vec![[0.0; 2]; self.radix];
            for within in 0..width {
                for (part, value) in column.iter_mut().enumerate() {
                    *value = output[part * width + within];
                }
                for group in 0..self.radix {
                    let index = group * width + within;
                    output[index] = self.combine(index, column.iter().copied());
                }
            }
        } else {
            for (index, value) in output.iter_mut().enumerate() {
                *value = self.combine(
                    index,
                    input
                        .iter()
                        .copied()
                        .skip(offset)
                        .step_by(stride)
                        .take(self.radix),
                );
            }
        }
    }

    fn combine(&self, index: usize, values: impl Iterator<Item = [f64; 2]>) -> [f64; 2] {
        let mut sum = [0.0; 2];
        for (part, [real, imag]) in values.enumerate() {
            let [cos, sin] = self.roots[(part * index) % self.roots.len()];
            sum[0] += real * cos - imag * sin;
            sum[1] += real * sin + imag * cos;
        }
        sum
    }
}
