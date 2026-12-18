"""Compare the local caption endpoint with deterministic ONNX graphs and optional real weights."""

import argparse
import base64
import json
import os
import shutil
import struct
import tempfile
import zlib
from pathlib import Path


MODEL = "fixture/caption"
DEFAULT_MODEL = "Xenova/vit-gpt2-image-captioning"
ROUTE = "/api/extra/caption"


def varint(value):
    if value < 128:
        return bytes([value])
    return bytes([(value & 127) | 128]) + varint(value >> 7)


def field(number, value):
    if isinstance(value, int):
        return varint(number << 3) + varint(value)
    if isinstance(value, str):
        value = value.encode()
    return varint((number << 3) | 2) + varint(len(value)) + value


def tensor_info(name, dtype, dimensions):
    shape = b"".join(field(1, field(1 if isinstance(dim, int) else 2, dim)) for dim in dimensions)
    return field(1, name) + field(2, field(1, field(1, dtype) + field(2, shape)))


def tensor(name, dtype, dimensions, packing, values):
    return (b"".join(field(1, side) for side in dimensions) + field(2, dtype)
            + field(8, name) + field(9, struct.pack(packing, *values)))


def operation(name, inputs, output, *attributes):
    return (b"".join(field(1, item) for item in inputs) + field(2, output) + field(4, name)
            + b"".join(field(5, attribute) for attribute in attributes))


def graph(name, nodes, weights, inputs, outputs):
    return (b"".join(field(1, node) for node in nodes) + field(2, name)
            + b"".join(field(5, weight) for weight in weights)
            + b"".join(field(11, tensor_info(*item)) for item in inputs)
            + b"".join(field(12, tensor_info(*item)) for item in outputs))


def seed_caption(data, forced=False):
    """Build real ONNX graphs where normalized green pixels select the first word."""
    cache = data / "_cache" / MODEL
    (cache / "onnx").mkdir(parents=True)
    encoder = graph("caption_encoder", [
        operation("ReduceMean", ["pixel_values"], "last_hidden_state",
                  field(1, "axes") + field(8, 2) + field(8, 3) + field(20, 7),
                  field(1, "keepdims") + field(3, 0) + field(20, 2)),
    ], [], [("pixel_values", 1, (1, 3, 2, 2))], [("last_hidden_state", 1, (1, 3))])
    decoder = graph("caption_decoder", [
        operation("Gather", ["encoder_hidden_states", "green_index"], "green",
                  field(1, "axis") + field(3, 1) + field(20, 2)),
        operation("Greater", ["green", "zero"], "is_green"),
        operation("Where", ["is_green", "green_token", "dark_token"], "description"),
        operation("Where", ["use_cache_branch", "eos_token", "description"], "next_token"),
        operation("OneHot", ["next_token", "vocabulary", "scores"], "logits"),
        operation("Identity", ["past_key_values.0.key"], "present.0.key"),
        operation("Identity", ["past_key_values.0.value"], "present.0.value"),
    ], [
        tensor("green_index", 7, (1,), "<q", [1]),
        tensor("zero", 1, (), "<f", [0]),
        tensor("green_token", 7, (), "<q", [1]),
        tensor("dark_token", 7, (), "<q", [2]),
        tensor("eos_token", 7, (), "<q", [3]),
        tensor("vocabulary", 7, (), "<q", [4]),
        tensor("scores", 1, (2,), "<2f", [-3, 3]),
    ], [
        ("input_ids", 7, (1, "tokens")),
        ("encoder_hidden_states", 1, (1, 3)),
        ("use_cache_branch", 9, (1,)),
        ("past_key_values.0.key", 1, (1, 1, "past", 4)),
        ("past_key_values.0.value", 1, (1, 1, "past", 4)),
    ], [
        ("logits", 1, (1, 1, 4)),
        ("present.0.key", 1, (1, 1, "past", 4)),
        ("present.0.value", 1, (1, 1, "past", 4)),
    ])
    for name, value in [("encoder_model", encoder), ("decoder_model_merged", decoder)]:
        (cache / "onnx" / f"{name}_quantized.onnx").write_bytes(
            field(1, 8) + field(7, value) + field(8, field(2, 13)))
    vocab = {"[START]": 0, "bright": 1, "dark": 2, "[END]": 3}
    special_tokens = [{"id": vocab[token], "content": token,
                       "single_word": False, "lstrip": False, "rstrip": False,
                       "normalized": False, "special": True} for token in ("[START]", "[END]")]
    files = {
        "config.json": {"model_type": "vision-encoder-decoder", "is_encoder_decoder": True,
                        "encoder": {"model_type": "vit"},
                        "decoder": {"model_type": "gpt2", "n_layer": 1, "n_head": 1, "n_embd": 4},
                        "bos_token_id": 0, "eos_token_id": 3, "pad_token_id": 3},
        "preprocessor_config.json": {"feature_extractor_type": "ViTFeatureExtractor", "do_resize": True,
                                     "size": {"width": 2, "height": 2}, "do_normalize": True,
                                     "image_mean": [0.5, 0.5, 0.5], "image_std": [0.5, 0.5, 0.5]},
        "tokenizer_config.json": {"tokenizer_class": "PreTrainedTokenizer", "unk_token": "[START]"},
        "tokenizer.json": {"version": "1.0", "added_tokens": special_tokens, "normalizer": None,
                           "post_processor": None, "decoder": None, "pre_tokenizer": None,
                           "model": {"type": "WordPiece", "unk_token": "[START]",
                                     "continuing_subword_prefix": "##", "max_input_chars_per_word": 100,
                                     "vocab": vocab}},
    }
    if forced:
        files["generation_config.json"] = {"max_new_tokens": 1, "forced_bos_token_id": 2}
    for name, value in files.items():
        (cache / name).write_text(json.dumps(value))


def png(rows):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    return (bytes.fromhex("89504e470d0a1a0a") +
            chunk(b"IHDR", struct.pack(">2I5B", len(rows[0]), len(rows), 8, 6, 0, 0, 0)) +
            chunk(b"IDAT", zlib.compress(b"".join(bytes([0, *(value for pixel in row for value in pixel)])
                                                  for row in rows))) +
            chunk(b"IEND", b""))


def compare_local_caption(node_args, rust_args, baseline, temp, env, real_model=None):
    from parity import ROOT, difference, running, snapshot

    count = failures = 0
    green = png([[(20, 250, 10, 255)]])
    black = png([[(20, 5, 250, 255)] * 4] * 3)
    transparent = png([[(0, 250, 0, 0), (0, 4, 0, 255)] * 2] * 3)
    cases = [
        ("PNG upscale and normalized channel-first input", ROUTE, {"image": base64.b64encode(green).decode()},
         200, {"caption": "bright"}),
        ("PNG downscale and caption trailing slash", ROUTE + "/", {"image": base64.b64encode(black).decode()},
         200, {"caption": "dark"}),
        ("transparent input ignores hidden colors on downscale", ROUTE,
         {"image": base64.b64encode(transparent).decode()}, 200, {"caption": "dark"}),
        ("accepts a Node Buffer object", ROUTE, {"image": {"type": "Buffer", "data": list(green)}},
         200, {"caption": "bright"}),
        ("accepts byte arrays", ROUTE, {"image": list(black)}, 200, {"caption": "dark"}),
        ("accepts line breaks, URL alphabet, and omitted base64 padding", ROUTE,
         {"image": base64.urlsafe_b64encode(green).decode().rstrip("=") + "\n"}, 200, {"caption": "bright"}),
        ("rejects missing image", ROUTE, {}, 400, None),
        ("rejects null image", ROUTE, {"image": None}, 400, None),
        ("rejects malformed image", ROUTE, {"image": "AAAA"}, 400, None),
        ("rejects prefixed data URL", ROUTE,
         {"image": "data:image/png;base64," + base64.b64encode(green).decode()}, 400, None),
    ]
    variants = ["fixture", "forced", "missing"] if real_model is None else ["real"]
    for variant in variants:
        model = DEFAULT_MODEL if variant == "real" else MODEL
        local_env = env | {"SILLYTAVERN_EXTENSIONS_MODELS_CAPTIONING": model,
                           "SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD": "false"}
        commands = []
        for args, server in zip((node_args, rust_args), ("node", "rust")):
            data = temp / f"caption-{variant}-{server}"
            if variant in ("fixture", "forced"):
                seed_caption(data, forced=variant == "forced")
            elif variant == "real":
                model_path = data / "_cache" / model
                model_path.parent.mkdir(parents=True)
                model_path.symlink_to(real_model, target_is_directory=True)
            command = list(args)
            data_flag = next(flag for flag in ("--dataRoot", "--data-root") if flag in command)
            command[command.index(data_flag) + 1] = data
            commands.append(command)

        variant_cases = cases
        if variant == "forced":
            variant_cases = [("generation config forces token before max_new_tokens", ROUTE, cases[0][2],
                              200, {"caption": "dark"})]
        elif variant == "missing":
            variant_cases = [("validated image with missing offline weights", ROUTE, cases[0][2], 500, None),
                             ("malformed image fails before loading missing weights", ROUTE, {}, 400, None)]
        elif variant == "real":
            variant_cases = [(f"default model {image}", ROUTE,
                              {"image": base64.b64encode((ROOT / image).read_bytes()).decode()}, 200, None)
                             for image in ("public/img/ai4.png", "public/img/five.png")]
        with running(f"Node caption {variant}", commands[0], baseline, temp, local_env) as node:
            with running(f"Rust caption {variant}", commands[1], ROOT, temp, local_env) as rust:
                for name, route, body, code, expected in variant_cases:
                    count += 1
                    left, right = (snapshot(server.send("POST", route, body)) for server in (node, rust))
                    if left["status"] != code or (expected is not None and left["body"] != expected):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {left!r}", flush=True)
                        print(node.log.read_text(errors="replace")[-3000:], flush=True)
                    elif left != right:
                        failures += 1
                        print(f"FAIL {name}: {difference(left, right)}", flush=True)
                        print(rust.log.read_text(errors="replace")[-3000:], flush=True)
                    else:
                        print(f"PASS {name}: {left['body']!r}", flush=True)
    print(f"{count - failures}/{count} local image caption cases matched", flush=True)
    return bool(failures)


def main():
    from parity import git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--real-model", type=Path, help="Directory containing the cached default model")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env |= {"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"}
    with tempfile.TemporaryDirectory(prefix="st-local-caption-") as directory:
        temp = Path(directory).resolve()
        with reference(temp / "develop", git("rev-parse", args.revision), None) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node_data = temp / "node"
            node = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                    "--browserLaunchEnabled", "false"]
            with running("Node frontend", node, baseline, temp, env):
                bundles = list(node_data.glob("_webpack/*/output/lib.js"))
                if not bundles:
                    bundles = list(baseline.glob("dist/_webpack/*/output/lib.js"))
                bundle, = bundles
            rust = [args.rust_bin.resolve(), "--config-path", config,
                    "--data-root", temp / "rust", "--bundle", bundle]
            return compare_local_caption(node, rust, baseline, temp, env,
                                         args.real_model.resolve() if args.real_model else None)


if __name__ == "__main__":
    raise SystemExit(main())
