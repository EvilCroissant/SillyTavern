"""Compare local speech on matching executable ONNX fixtures."""

import argparse
import base64
import json
import os
from pathlib import Path
import shutil
import struct
import tempfile


ROUTE = "/api/speech/synthesize"
RECOGNIZE = "/api/speech/recognize"
CTC = "fixture/ctc"
MODEL = "fixture/speech"
ALTERNATE = "fixture/speech-alt"


def protobuf_varint(value):
    parts = bytearray()
    while value >= 128:
        parts.append((value & 127) | 128)
        value >>= 7
    return bytes(parts) + bytes([value])


def field(number, value):
    if isinstance(value, int):
        return protobuf_varint(number << 3) + protobuf_varint(value)
    if isinstance(value, str):
        value = value.encode()
    return protobuf_varint((number << 3) | 2) + protobuf_varint(len(value)) + value


def tensor_info(name, dtype, dimensions):
    shape = b"".join(field(1, field(1 if isinstance(dim, int) else 2, dim))
                     for dim in dimensions)
    return field(1, name) + field(2, field(1, field(1, dtype) + field(2, shape)))


def write_fixture(data, model, samples, rate):
    """Model: choose one waveform per first token in the request."""
    pick_first = (field(1, "input_ids") + field(1, "first_column") + field(2, "first_token")
                  + field(4, "Gather") + field(5, field(1, "axis") + field(3, 1) + field(20, 2)))
    lookup = field(1, "table") + field(1, "first_token") + field(2, "waveform") + field(4, "Gather")
    first_column = field(2, 7) + field(8, "first_column") + field(9, struct.pack("<q", 0))
    length = len(samples[0])
    table = (field(1, len(samples)) + field(1, length) + field(2, 1) + field(8, "table")
             + field(9, struct.pack(f"<{len(samples) * length}f", *(v for row in samples for v in row))))
    graph = (field(1, pick_first) + field(1, lookup) + field(2, "synthesis_fixture")
             + field(5, first_column) + field(5, table)
             + field(11, tensor_info("input_ids", 7, ("batch", "sequence")))
             + field(12, tensor_info("waveform", 1, ("batch", length))))

    path = data / "_cache" / model
    (path / "onnx").mkdir(parents=True)
    (path / "onnx/model.onnx").write_bytes(
        field(1, 8) + field(7, graph) + field(8, field(2, 13)))
    files = {
        "config.json": {"model_type": "vits", "sampling_rate": rate},
        "tokenizer_config.json": {"tokenizer_class": "VitsTokenizer", "model_max_length": 8,
                                  "unk_token": "?", "pad_token": "?"},
        "tokenizer.json": {"version": "1.0", "added_tokens": [], "normalizer": None,
                           "post_processor": None, "decoder": None,
                           "pre_tokenizer": {"type": "Whitespace"},
                           "model": {"vocab": {"?": 0, "first": 1, "second": 2}}},
    }
    for filename, value in files.items():
        (path / filename).write_text(json.dumps(value))


def write_ctc_fixture(data):
    """Convert each Float32 audio sample into blank/letter logits with ONNX."""
    node = (field(1, "input_values") + field(1, "unsqueeze_axis") + field(2, "audio")
            + field(4, "Unsqueeze"))
    scale = (field(1, "audio") + field(1, "weights") + field(2, "logits") + field(4, "Mul"))
    axis = field(1, 1) + field(2, 7) + field(8, "unsqueeze_axis") + field(9, struct.pack("<q", 2))
    weights = field(1, 3) + field(2, 1) + field(8, "weights") + field(9, struct.pack("<3f", 0, 1, -1))
    graph = (field(1, node) + field(1, scale) + field(2, "ctc_speech_fixture")
             + field(5, axis) + field(5, weights)
             + field(11, tensor_info("input_values", 1, (1, "samples")))
             + field(12, tensor_info("logits", 1, (1, "samples", 3))))
    path = data / "_cache" / CTC
    (path / "onnx").mkdir(parents=True)
    (path / "onnx/model_quantized.onnx").write_bytes(
        field(1, 8) + field(7, graph) + field(8, field(2, 13)))
    files = {
        "config.json": {"model_type": "wav2vec2"},
        "preprocessor_config.json": {"feature_extractor_type": "Wav2Vec2FeatureExtractor",
                                      "sampling_rate": 16000, "do_normalize": False},
        "tokenizer_config.json": {"tokenizer_class": "Wav2Vec2CTCTokenizer",
                                  "unk_token": "<pad>", "pad_token": "<pad>"},
        "tokenizer.json": {"version": "1.0", "added_tokens": [], "normalizer": None,
                           "post_processor": None, "pre_tokenizer": None,
                           "decoder": {"type": "CTC", "pad_token": "<pad>",
                                       "word_delimiter_token": "|", "cleanup": True},
                           "model": {"vocab": {"<pad>": 0, "A": 1, "B": 2}}},
    }
    for filename, value in files.items():
        (path / filename).write_text(json.dumps(value))


def wav_uri(rate, channels, frames):
    raw = struct.pack(f"<{len(frames) * channels}h", *(sample for row in frames for sample in row))
    fmt = struct.pack("<HHIIHH", 1, channels, rate, rate * channels * 2, channels * 2, 16)
    body = b"WAVEfmt " + struct.pack("<I", len(fmt)) + fmt
    body += b"data" + struct.pack("<I", len(raw)) + raw
    wav = b"RIFF" + struct.pack("<I", len(body)) + body
    return "data:audio/wav;base64," + base64.b64encode(wav).decode()


def g711_wav_uri(encoding, codes):
    rate = 16000
    fmt = struct.pack("<HHIIHHHH", encoding, 1, rate, rate, 1, 8, 2, 8)
    body = b"WAVEfmt " + struct.pack("<I", len(fmt)) + fmt
    body += b"fact" + struct.pack("<II", 4, len(codes))
    body += b"data" + struct.pack("<I", len(codes)) + codes
    wav = b"RIFF" + struct.pack("<I", len(body)) + body
    return "data:audio/wav;base64," + base64.b64encode(wav).decode()


def samples(wav):
    assert wav[:4] == b"RIFF" and wav[8:16] == b"WAVEfmt " and wav[36:40] == b"data"
    assert len(wav) - 8 == struct.unpack_from("<I", wav, 4)[0]
    assert struct.unpack_from("<HH", wav, 20) == (3, 1)
    return struct.unpack_from("<I", wav, 24)[0], tuple(item[0] for item in struct.iter_unpack("<f", wav[44:]))


def compare_local_speech(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, running, snapshot

    local_env = env | {
        "SILLYTAVERN_EXTENSIONS_MODELS_TEXTTOSPEECH": MODEL,
        "SILLYTAVERN_EXTENSIONS_MODELS_SPEECHTOTEXT": CTC,
        "SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD": "false",
    }
    rows = [(0, 0, 0), (0, -0.25, 1), (0.5, 0.25, 2)]
    other = [(0, 0), (-1, 1), (1, -1)]
    commands = []
    for args, side in ((node_args, "node"), (rust_args, "rust")):
        data = temp / f"local-speech-{side}"
        write_ctc_fixture(data)
        write_fixture(data, MODEL, rows, 16000)
        write_fixture(data, ALTERNATE, other, 22050)
        command = list(args)
        flag = next(flag for flag in ("--dataRoot", "--data-root") if flag in command)
        command[command.index(flag) + 1] = data
        commands.append(command)
    passed = total = 0
    with running("Node speech synthesis", commands[0], baseline, temp, local_env) as node:
        with running("Rust speech synthesis", commands[1], ROOT, temp, local_env) as rust:
            def check(name, payload, expected, route=ROUTE):
                nonlocal passed, total
                total += 1
                left, right = (server.send("POST", route, payload) for server in (node, rust))
                if expected is None:
                    actual_left, actual_right = snapshot(left), snapshot(right)
                    equal = actual_left == actual_right and left[0] == 500
                elif route == RECOGNIZE:
                    equal = snapshot(left) == snapshot(right) and left[0] == 200 and json.loads(left[2]) == expected
                else:
                    equal = (left[0] == right[0] == 200
                             and left[1]["Content-Type"] == right[1]["Content-Type"] == "audio/wav"
                             and left[1]["ETag"] == right[1]["ETag"]
                             and left[2] == right[2] and samples(left[2]) == expected)
                if equal:
                    passed += 1
                    print(f"PASS {name}", flush=True)
                else:
                    print(f"FAIL {name}: {snapshot(left)!r} != {snapshot(right)!r}", flush=True)
                    for server in (node, rust):
                        print(server.log.read_text(errors="replace")[-2400:], flush=True)

            check("synthesizer produces Float32 WAV for recognized text", {"text": "first"}, (16000, rows[1]))
            check("synthesizer uses model output even above unit amplitude", {"text": "second"}, (16000, rows[2]))
            check("synthesizer preserves batch order", {"text": ["second", "first"]}, (16000, rows[2] + rows[1]))
            speaker = base64.b64encode(struct.pack("<f", 0.5)).decode()
            check("synthesizer accepts speaker data URI", {"text": "second", "speaker": f"data:application/octet-stream;base64,{speaker}"},
                  (16000, rows[2]))
            check("synthesizer rejects incomplete speaker float", {"text": "first", "speaker": "AQI="}, None)
            check("synthesizer rejects missing text", {}, None)
            check("synthesizer rejects non-string text", {"text": 42}, None)
            check("synthesizer accepts an explicit local model", {"text": "first", "model": ALTERNATE}, (22050, other[1]))
            check("synthesizer reuses the last model when unspecified", {"text": "second"}, (22050, other[2]))
            check("synthesizer resolves the configured model for explicit null", {"text": "first", "model": None}, (16000, rows[1]))
            check("synthesizer reports missing local models", {"text": "first", "model": "fixture/no-speech"}, None)
            mono = wav_uri(16000, 1, [(0,), (1500,), (2000,), (3000,), (4000,)])
            check("recognizer extracts PCM and decodes the ONNX CTC output",
                  {"audio": mono}, {"text": "BA"}, RECOGNIZE)
            stereo = wav_uri(8000, 2, [(0, 0), (-1500, -1000), (-3000, -2000), (-3000, -1500)])
            check("recognizer downsamples or upsamples and merges stereo channels",
                  {"audio": stereo}, {"text": "B"}, RECOGNIZE)
            # Encodings of [0, -1500, -4000, -12000, 0, 1500, 4000, 12000].
            a_law = g711_wav_uri(6, bytes.fromhex("d5 62 1a 32 d5 e2 9a b2"))
            mu_law = g711_wav_uri(7, bytes.fromhex("ff 46 2f 18 ff c6 af 98"))
            check("recognizer decodes A-law WAV", {"audio": a_law}, {"text": "ABA"}, RECOGNIZE)
            check("recognizer decodes mu-law WAV", {"audio": mu_law}, {"text": "BA"}, RECOGNIZE)
            check("recognizer rejects invalid WAV", {"audio": "bad wav"}, None, RECOGNIZE)
            check("recognizer rejects a missing audio field", {}, None, RECOGNIZE)
            check("recognizer reports an unavailable offline model",
                  {"audio": mono, "model": "fixture/no-recognition"}, None, RECOGNIZE)
    print(f"{passed}/{total} local speech cases matched", flush=True)
    return passed != total


def main():
    from parity import ROOT, git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env |= {"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"}
    with tempfile.TemporaryDirectory(prefix="st-local-speech-test-") as directory:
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
            rust = [args.rust_bin.resolve(), "--config-path", config, "--data-root", temp / "rust",
                    "--bundle", bundle]
            return compare_local_speech(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
