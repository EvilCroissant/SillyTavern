use image::{RgbaImage, imageops};
use serde_json::Value;

use crate::storage::truthy;

pub(super) fn preprocess(
    mut image: RgbaImage,
    config: &Value,
) -> Result<([usize; 4], Vec<f32>), String> {
    if truthy(&config["do_crop_margin"]) {
        image = crop_margin(image);
    }
    let size = &config["size"];
    if truthy(&config["do_resize"]) {
        let (width, height) = resize_dimensions(image.dimensions(), size, config)?;
        image = resize(image, width, height)?;
    }
    if truthy(&config["do_thumbnail"]) {
        let (width, height) = dimensions(size).ok_or("Invalid caption thumbnail size")?;
        let (source_width, source_height) = image.dimensions();
        let (mut width, mut height) = (width.min(source_width), height.min(source_height));
        if (width, height) != (source_width, source_height) {
            if source_height > source_width {
                width =
                    (u64::from(source_width) * u64::from(height) / u64::from(source_height)) as u32;
            } else if source_width > source_height {
                height =
                    (u64::from(source_height) * u64::from(width) / u64::from(source_width)) as u32;
            }
            image = resize(image, width, height)?;
        }
    }
    if truthy(&config["do_center_crop"]) {
        let (width, height) =
            dimensions(&config["crop_size"]).ok_or("Invalid caption crop size")?;
        image = center_crop(image, width, height);
    }
    let normalize = truthy(&config["do_normalize"]);
    let mean = channels(
        config.get("image_mean").or_else(|| config.get("mean")),
        normalize,
    )?;
    let std = config.get("image_std").or_else(|| config.get("std"));
    // The Node processor falls back to the mean if its configured standard deviation is scalar.
    let std = if std.is_some_and(Value::is_array) {
        channels(std, normalize)?
    } else {
        mean
    };
    let factor = if config["do_rescale"].as_bool().unwrap_or(true) {
        config["rescale_factor"].as_f64().unwrap_or(1.0 / 255.0)
    } else {
        1.0
    };

    let (width, height) = image.dimensions();
    let padding = truthy(&config["do_pad"])
        .then(|| {
            dimensions(&config["pad_size"])
                .or_else(|| size.is_object().then(|| dimensions(size)).flatten())
        })
        .flatten()
        .filter(|&padded| padded != (width, height));
    let (canvas_width, canvas_height) = padding.unwrap_or((width, height));
    let pixels = (canvas_width as usize)
        .checked_mul(canvas_height as usize)
        .and_then(|count| count.checked_mul(3))
        .ok_or("Caption processor dimensions overflow")?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(pixels)
        .map_err(|error| error.to_string())?;
    output.resize(pixels, 0.0);
    let plane = pixels / 3;
    // Transformers.js reverses the height/width labels after padding without rewriting the data.
    let (tensor_height, tensor_width) = match padding {
        Some((width, height)) => (width, height),
        None => (height, width),
    };
    for (x, y, pixel) in image.enumerate_pixels() {
        let index = y as usize * canvas_width as usize + x as usize;
        if index >= plane {
            break;
        }
        for channel in 0..3 {
            let rescaled = (f64::from(pixel[channel]) * factor) as f32;
            output[channel * plane + index] = if normalize {
                ((f64::from(rescaled) - mean[channel]) / std[channel]) as f32
            } else {
                rescaled
            };
        }
    }
    Ok((
        [1, 3, tensor_height as usize, tensor_width as usize],
        output,
    ))
}

fn channels(value: Option<&Value>, required: bool) -> Result<[f64; 3], String> {
    if !required {
        return Ok([0.0; 3]);
    }
    match value {
        Some(Value::Array(values)) if values.len() != 3 => {
            Err("Caption normalization requires three channels".to_owned())
        }
        Some(Value::Array(values)) => Ok(std::array::from_fn(|index| {
            values[index].as_f64().unwrap_or(f64::NAN)
        })),
        other => Ok([other.and_then(Value::as_f64).unwrap_or(f64::NAN); 3]),
    }
}

fn dimension(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|size| u32::try_from(size).ok())
}

fn dimensions(value: &Value) -> Option<(u32, u32)> {
    if let Some(side) = dimension(value) {
        Some((side, side))
    } else {
        Some((dimension(&value["width"])?, dimension(&value["height"])?))
    }
}

fn resize_dimensions(
    source: (u32, u32),
    size: &Value,
    config: &Value,
) -> Result<(u32, u32), String> {
    let range = if truthy(&config["do_thumbnail"]) {
        let (width, height) = dimensions(size).ok_or("Invalid caption thumbnail size")?;
        (Some(width.min(height)), None)
    } else if let Some(side) = dimension(size) {
        (Some(side), dimension(&config["max_size"]).or(Some(side)))
    } else {
        (
            dimension(&size["shortest_edge"]),
            dimension(&size["longest_edge"]),
        )
    };
    if range.0.is_some() || range.1.is_some() {
        let (width, height) = (f64::from(source.0), f64::from(source.1));
        let short_scale = range
            .0
            .map(|side| f64::from(side) / width.min(height))
            .unwrap_or(1.0);
        let long_scale = range
            .1
            .map(|side| f64::from(side) / (width.max(height) * short_scale))
            .unwrap_or(1.0);
        let scale = short_scale * long_scale;
        let rounded = |side: f64| ((side * scale * 100.0).round() / 100.0).floor() as u32;
        return Ok((rounded(width), rounded(height)));
    }
    if let Some((width, height)) = dimensions(size) {
        if let Some(multiple) = dimension(&config["ensure_multiple_of"]).filter(|n| *n > 0)
            && truthy(&config["keep_aspect_ratio"])
        {
            let x = f64::from(width) / f64::from(source.0);
            let y = f64::from(height) / f64::from(source.1);
            let scale = if (1.0 - x).abs() < (1.0 - y).abs() {
                x
            } else {
                y
            };
            let adjust = |side| {
                ((f64::from(side) * scale / f64::from(multiple)).round() * f64::from(multiple))
                    as u32
            };
            return Ok((adjust(source.0), adjust(source.1)));
        }
        return Ok((width, height));
    }
    if let Some(divisor) = config
        .get("size_divisibility")
        .or_else(|| config.get("size_divisor"))
        .and_then(dimension)
        .filter(|n| *n > 0)
    {
        return Ok((source.0 / divisor * divisor, source.1 / divisor * divisor));
    }
    Err("Invalid caption resize size".to_owned())
}

fn crop_margin(image: RgbaImage) -> RgbaImage {
    let gray = |pixel: &image::Rgba<u8>| {
        (0.2989 * f64::from(pixel[0]) + 0.5870 * f64::from(pixel[1]) + 0.1140 * f64::from(pixel[2]))
            .round() as u8
    };
    let (minimum, maximum) = image
        .pixels()
        .map(gray)
        .fold((255, 0), |(minimum, maximum), value| {
            (minimum.min(value), maximum.max(value))
        });
    if minimum == maximum {
        return image;
    }
    let mut bounds = (image.width(), image.height(), 0, 0);
    for (x, y, pixel) in image.enumerate_pixels() {
        if f64::from(gray(pixel) - minimum) / f64::from(maximum - minimum) < 200.0 / 255.0 {
            bounds = (
                bounds.0.min(x),
                bounds.1.min(y),
                bounds.2.max(x),
                bounds.3.max(y),
            );
        }
    }
    imageops::crop_imm(
        &image,
        bounds.0,
        bounds.1,
        bounds.2 - bounds.0 + 1,
        bounds.3 - bounds.1 + 1,
    )
    .to_image()
}

fn center_crop(image: RgbaImage, width: u32, height: u32) -> RgbaImage {
    let copied_width = image.width().min(width);
    let copied_height = image.height().min(height);
    let cropped = imageops::crop_imm(
        &image,
        (image.width() - copied_width) / 2,
        (image.height() - copied_height) / 2,
        copied_width,
        copied_height,
    );
    if (copied_width, copied_height) == (width, height) {
        return cropped.to_image();
    }
    let mut result = RgbaImage::new(width, height);
    imageops::replace(
        &mut result,
        &*cropped,
        i64::from((width - copied_width) / 2),
        i64::from((height - copied_height) / 2),
    );
    result
}

fn resize(image: RgbaImage, width: u32, height: u32) -> Result<RgbaImage, String> {
    let width = width.max(1) as usize;
    let height = height.max(1) as usize;
    let source_width = image.width() as usize;
    let source_height = image.height() as usize;
    if (width, height) == (source_width, source_height) {
        return Ok(image);
    }
    let horizontal = sample_weights(source_width, width);
    let vertical = sample_weights(source_height, height);
    let source = image.into_raw();
    let mut intermediate = Vec::new();
    reserve(&mut intermediate, width, source_height)?;
    for row in source.chunks_exact(source_width * 4) {
        for weights in &horizontal {
            intermediate.push(sample(weights, |index| {
                std::array::from_fn(|channel| f32::from(row[index * 4 + channel]))
            }));
        }
    }
    let mut output = Vec::new();
    reserve(
        &mut output,
        width
            .checked_mul(4)
            .ok_or("Caption resize width overflow")?,
        height,
    )?;
    for weights in &vertical {
        for x in 0..width {
            let pixel = sample(weights, |index| intermediate[index * width + x]);
            output.extend(pixel.map(|value| {
                if height == source_height {
                    value as u8
                } else {
                    value.round() as u8
                }
            }));
        }
    }
    RgbaImage::from_raw(width as u32, height as u32, output)
        .ok_or_else(|| "Invalid caption resize output".to_owned())
}

fn reserve<T>(values: &mut Vec<T>, width: usize, height: usize) -> Result<(), String> {
    values
        .try_reserve_exact(
            width
                .checked_mul(height)
                .ok_or("Caption resize size overflow")?,
        )
        .map_err(|error| error.to_string())
}

enum Weight {
    Linear(usize, usize, f64),
    Area(Vec<(usize, f64)>, f64),
}

fn sample_weights(source: usize, target: usize) -> Vec<Weight> {
    let ratio = source as f64 / target as f64;
    // Jimp uses linear interpolation from an offset of one third of a source pixel.
    if target >= source {
        let mut position = 0.0f64;
        let mut at_start = target != source;
        (0..target)
            .map(|_| {
                if at_start && position >= 1.0 / 3.0 {
                    at_start = false;
                    position -= 1.0 / 3.0;
                }
                let index = (position as usize).min(source - 1);
                let weight = if at_start || target == source || index == source - 1 {
                    0.0
                } else {
                    position.fract()
                };
                let index = if at_start { 0 } else { index };
                position += ratio;
                Weight::Linear(index, (index + 1).min(source - 1), weight)
            })
            .collect()
    } else {
        let mut index = 0;
        let mut position = 0.0f64;
        (0..target)
            .map(|_| {
                let mut remaining = ratio;
                let mut weights = Vec::new();
                while remaining > 0.0 && index < source {
                    let available = 1.0 + index as f64 - position;
                    let weight = remaining.min(available);
                    weights.push((index, weight));
                    if remaining >= available {
                        index += 1;
                        position = index as f64;
                        remaining -= available;
                    } else {
                        position += remaining;
                        break;
                    }
                }
                Weight::Area(weights, 1.0 / ratio)
            })
            .collect()
    }
}

fn sample(weight: &Weight, pixel: impl Fn(usize) -> [f32; 4]) -> [f32; 4] {
    match weight {
        Weight::Linear(first, second, weight) => {
            let (first, second) = (pixel(*first), pixel(*second));
            std::array::from_fn(|index| {
                (f64::from(first[index]) * (1.0 - weight) + f64::from(second[index]) * weight)
                    as f32
            })
        }
        Weight::Area(weights, normalization) => {
            let mut values = [0.0f32; 4];
            let mut opaque = 0.0;
            for (index, weight) in weights {
                let pixel = pixel(*index);
                if pixel[3] != 0.0 {
                    for channel in 0..3 {
                        values[channel] = (f64::from(values[channel])
                            + f64::from(pixel[channel]) * weight)
                            as f32;
                    }
                    opaque += weight;
                }
                values[3] = (f64::from(values[3]) + f64::from(pixel[3]) * weight) as f32;
            }
            let colors = if opaque == 0.0 { 0.0 } else { 1.0 / opaque };
            std::array::from_fn(|channel| {
                (f64::from(values[channel]) * if channel == 3 { *normalization } else { colors })
                    as f32
            })
        }
    }
}
