use std::f64::consts::{PI, SQRT_2};

use crate::files::decode_base64;

pub(super) const RATE: u32 = 16_000;

pub(super) fn decode(audio: &str) -> Result<Vec<f64>, String> {
    let audio = audio.replacen("data:audio/wav;base64,", "", 1);
    let raw = decode_base64(&audio).map_err(|_| "Invalid WAV base64")?;
    let little = match raw.get(..4) {
        Some(b"RIFF" | b"RF64") => true,
        Some(b"RIFX") => false,
        _ => return Err("Invalid WAV container".to_owned()),
    };
    if raw.get(8..12) != Some(b"WAVE") {
        return Err("Invalid WAV audio type".to_owned());
    }
    let short = |bytes: &[u8]| {
        let bytes = [bytes[0], bytes[1]];
        if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    };
    let long = |bytes: &[u8]| {
        let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };
    let mut format = None;
    let mut samples = None;
    let mut rf64_size = None;
    let mut chunks = raw.get(12..).ok_or("Truncated WAV header")?;
    while let Some(head) = chunks.get(..8) {
        let tag = &head[..4];
        let size = long(&head[4..]);
        let size = if tag == b"data" && size == u32::MAX {
            rf64_size.ok_or("Missing RF64 data size")?
        } else {
            size as usize
        };
        let body = chunks.get(8..8 + size).ok_or("Truncated WAV chunk")?;
        match tag {
            b"fmt " if body.len() >= 16 => format = Some(body),
            b"data" => samples = Some(body),
            b"ds64" if body.len() >= 16 => {
                let bytes = body[8..16].try_into().map_err(|_| "Truncated RF64 size")?;
                rf64_size = usize::try_from(u64::from_le_bytes(bytes)).ok();
            }
            _ => (),
        }
        if format.is_some() && samples.is_some() {
            break;
        }
        chunks = chunks.get(8 + size + (size & 1)..).unwrap_or_default();
    }
    let format = format.ok_or("Missing WAV format")?;
    let samples = samples.ok_or("Missing WAV samples")?;
    let mut encoding = short(format);
    if encoding == 0xfffe && format.len() >= 40 {
        encoding = short(&format[24..]);
    }
    let channels = usize::from(short(&format[2..]));
    let sample_rate = long(&format[4..]);
    let bits = u32::from(short(&format[14..]));
    let width = bits.div_ceil(8) as usize;
    if channels == 0
        || sample_rate == 0
        || !matches!((encoding, bits), (1, 8..=53) | (3, 32 | 64) | (6 | 7, 8))
    {
        return Err("Unsupported WAV sample format".to_owned());
    }
    let frames = samples.chunks_exact(width * channels);
    if !frames.remainder().is_empty() {
        return Err("Incomplete WAV frame".to_owned());
    }
    let mut first = Vec::with_capacity(frames.len());
    let mut second = if channels > 1 {
        Vec::with_capacity(frames.len())
    } else {
        Vec::new()
    };
    for frame in frames {
        first.push(sample(encoding, bits, &frame[..width], little));
        if channels > 1 {
            second.push(sample(encoding, bits, &frame[width..2 * width], little));
        }
    }
    let mut first = resample(first, sample_rate);
    if channels > 1 {
        for (left, right) in first.iter_mut().zip(resample(second, sample_rate)) {
            *left = SQRT_2 * (*left + right) / 2.0;
        }
    }
    Ok(first)
}

fn sample(encoding: u16, bits: u32, bytes: &[u8], little: bool) -> f64 {
    // The reference scales the expanded G.711 samples using the original 8-bit depth.
    match encoding {
        6 => return normalize_pcm(decode_a_law(bytes[0]), bits),
        7 => return normalize_pcm(decode_mu_law(bytes[0]), bits),
        _ => (),
    }
    let mut raw = [0; 8];
    if little {
        raw[..bytes.len()].copy_from_slice(bytes);
    } else {
        for (target, source) in raw.iter_mut().zip(bytes.iter().rev()) {
            *target = *source;
        }
    }
    let value = u64::from_le_bytes(raw);
    if encoding == 3 {
        return if bits == 32 {
            f32::from_bits(value as u32).into()
        } else {
            (f64::from_bits(value) as f32).into()
        };
    }
    let shift = 64 - bytes.len() * 8;
    let sign = if bits == 8 {
        value as i64 - 128
    } else {
        ((value << shift) as i64) >> shift
    };
    normalize_pcm(sign, bits)
}

fn normalize_pcm(sample: i64, bits: u32) -> f64 {
    let scale = (1_u64 << (bits - 1)) as f64;
    let divisor = if sample > 0 { scale - 1.0 } else { scale };
    f64::from((sample as f64 / divisor) as f32)
}

fn decode_a_law(code: u8) -> i64 {
    let code = code ^ 0x55;
    let segment = (code >> 4) & 0x07;
    let low = (i64::from(code & 0x0f) << 4) + 8;
    let magnitude = if segment == 0 {
        low
    } else {
        (low + 256) << (segment - 1)
    };
    if code & 0x80 == 0 {
        -magnitude
    } else {
        magnitude
    }
}

fn decode_mu_law(code: u8) -> i64 {
    let code = !code;
    let segment = (code >> 4) & 0x07;
    let low = (i64::from(code & 0x0f) << 3) + 132;
    let magnitude = (low << segment) - 132;
    if code & 0x80 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

fn resample(mut samples: Vec<f64>, source_rate: u32) -> Vec<f64> {
    // The reference applies cubic interpolation and a two-pass low-pass filter even at 16 kHz.
    let source = f64::from(source_rate);
    let target = f64::from(RATE);
    let length = (samples.len() as f64 * ((target - source) / source + 1.0)) as usize;
    if length == 0 {
        return Vec::new();
    }
    if sample_limit(length) {
        return Vec::new();
    }
    let filter = Butterworth::new(target.max(source), target.min(source) / 2.0);
    if target <= source {
        filter.apply(&mut samples);
    }
    let scale = (samples.len() as f64 - 1.0) / length as f64;
    let mut output = (0..length)
        .map(|index| cubic(&samples, scale * index as f64))
        .collect::<Vec<_>>();
    if target > source {
        filter.apply(&mut output);
    }
    for value in &mut output {
        *value = f64::from(*value as f32);
    }
    output
}

fn sample_limit(length: usize) -> bool {
    length > i32::MAX as usize / 8
}

fn cubic(samples: &[f64], position: f64) -> f64 {
    let index = position.floor() as isize;
    let at = |position: isize| samples.get(position as usize).copied().unwrap_or(0.0);
    let t = position - index as f64;
    let t2 = t * t;
    let t3 = t2 * t;
    let left = at(index);
    let right = at(index + 1);
    let left_slope = (right - at(index - 1)) / 2.0;
    let right_slope = (at(index + 2) - left) / 2.0;
    (2.0 * t3 - 3.0 * t2 + 1.0) * left
        + (t3 - 2.0 * t2 + t) * left_slope
        + (-2.0 * t3 + 3.0 * t2) * right
        + (t3 - t2) * right_slope
}

struct Butterworth {
    stages: [[f64; 3]; 16],
}

impl Butterworth {
    fn new(rate: f64, cutoff: f64) -> Self {
        let angle = 2.0 * PI * cutoff / rate;
        let (sine, cosine) = angle.sin_cos();
        let stages = std::array::from_fn(|index| {
            let q = 0.5 / ((PI / 32.0) * (index as f64 + 0.5)).sin();
            let alpha = sine / (2.0 * q);
            let scale = 1.0 + alpha;
            [
                (1.0 - cosine) / (2.0 * scale),
                -2.0 * cosine / scale,
                (1.0 - alpha) / scale,
            ]
        });
        Self { stages }
    }

    fn apply(&self, values: &mut [f64]) {
        self.pass(values.iter_mut());
        self.pass(values.iter_mut().rev());
    }

    fn pass<'a>(&self, values: impl IntoIterator<Item = &'a mut f64>) {
        let mut history = [[0.0; 2]; 16];
        for value in values {
            let mut next = *value;
            for (&[b, a1, a2], past) in self.stages.iter().zip(&mut history) {
                let current = next - a1 * past[0] - a2 * past[1];
                next = b * current + (2.0 * b) * past[0] + b * past[1];
                *past = [current, past[0]];
            }
            *value = next;
        }
    }
}
