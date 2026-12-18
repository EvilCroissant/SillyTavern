"""Compare the local classifier with executable ONNX fixtures saved in both model caches."""

import argparse
import json
import os
import shutil
import struct
import tempfile
from pathlib import Path


MODEL = "fixture/classification"
ROUTE = "/api/extra/classify"


def seed_classifier(data, multi_label=False, label_ids=True):
    """Build a Gather graph in which the first token selects one row of six logits."""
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

    pick_first = (field(1, "input_ids") + field(1, "first_column") + field(2, "first_token")
                  + field(4, "Gather") + field(5, field(1, "axis") + field(3, 1) + field(20, 2)))
    lookup = field(1, "table") + field(1, "first_token") + field(2, "logits") + field(4, "Gather")
    first_column = field(2, 7) + field(8, "first_column") + field(9, struct.pack("<q", 0))
    weights = ((-2, 3, 0, 3, 1, -1), (4, 0, 1, -2, 2, -3), (0, -1, 1, 2, -2, 3))
    table = (field(1, len(weights)) + field(1, 6) + field(2, 1) + field(8, "table")
             + field(9, struct.pack("<18f", *(score for row in weights for score in row))))
    graph = (field(1, pick_first) + field(1, lookup) + field(2, "classifier_fixture")
             + field(5, first_column) + field(5, table)
             + field(11, tensor_info("input_ids", 7, ("batch", "sequence")))
             + field(12, tensor_info("logits", 1, ("batch", 6))))

    model_path = data / "_cache" / MODEL
    (model_path / "onnx").mkdir(parents=True)
    (model_path / "onnx/model_quantized.onnx").write_bytes(
        field(1, 8) + field(7, graph) + field(8, field(2, 13)))
    config = {
        "model_type": "distilbert",
        "id2label": {"0": "amusement", "1": "curiosity", "2": "neutral", "3": "joy", "5": "anger"},
    }
    if label_ids:
        config["label2id"] = {"amusement": 0, "10": 3, "2": 2, "joy": 3, "anger": 5}
    if multi_label:
        config["problem_type"] = "multi_label_classification"
    for name, value in {
        "config.json": config,
        "tokenizer_config.json": {"tokenizer_class": "DistilBertTokenizer", "model_max_length": 8,
                                  "unk_token": "[UNK]", "pad_token": "[UNK]"},
        "tokenizer.json": {"version": "1.0", "added_tokens": [], "normalizer": None,
                           "post_processor": None, "decoder": None,
                           "pre_tokenizer": {"type": "Whitespace"},
                           "model": {"type": "WordPiece", "unk_token": "[UNK]",
                                     "continuing_subword_prefix": "##", "max_input_chars_per_word": 100,
                                     "vocab": {"[UNK]": 0, "first": 1, "second": 2}}},
    }.items():
        (model_path / name).write_text(json.dumps(value))


def compare_local_classify(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, difference, running, snapshot

    local_env = env | {
        "SILLYTAVERN_EXTENSIONS_MODELS_CLASSIFICATION": MODEL,
        "SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD": "false",
    }
    failures = count = 0
    for variant in ("softmax", "sigmoid", "offline-missing"):
        roots = [temp / f"classification-{variant}-{server}" for server in ("node", "rust")]
        commands = []
        for args, data in zip((node_args, rust_args), roots):
            if variant != "offline-missing":
                seed_classifier(data, multi_label=variant == "sigmoid", label_ids=variant == "softmax")
            copying = list(args)
            data_flag = next(flag for flag in ("--dataRoot", "--data-root") if flag in copying)
            copying[copying.index(data_flag) + 1] = data
            commands.append(copying)
        with running(f"Node classification {variant}", commands[0], baseline, temp, local_env) as node:
            with running(f"Rust classification {variant}", commands[1], ROOT, temp, local_env) as rust:
                def check(name, path, body, status=200, validity=lambda _: True):
                    nonlocal count, failures
                    count += 1
                    left, right = (snapshot(server.send("POST", path, body)) for server in (node, rust))
                    if left["status"] != status or not validity(left["body"]):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {left!r}", flush=True)
                    elif left != right:
                        failures += 1
                        print(f"FAIL {name}: {difference(left, right)}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                def classification_labels(records):
                    return [row.get("label") for row in records]

                if variant == "offline-missing":
                    check("offline classifier reports missing model weights", ROUTE, {"text": "first"}, 500)
                    check("offline classifier cannot load missing label metadata", ROUTE + "/labels", {}, 500)
                    continue
                if variant == "sigmoid":
                    check("classifier reports missing label2id", ROUTE + "/labels", {}, 500)
                    check("multi-label classifier uses sigmoid scores", ROUTE, {"text": "second"},
                          validity=lambda body: sum(row["score"] for row in body["classification"]) > 1)
                    continue
                check("classification labels follow JavaScript object-key order", ROUTE + "/labels", {},
                      validity=lambda body: body == {"labels": ["2", "10", "amusement", "joy", "anger"]})
                check("classifier reads input text and ranks the top five scores", ROUTE, {"text": "first"},
                      validity=lambda body: classification_labels(body["classification"]) ==
                      ["amusement", None, "neutral", "curiosity", "joy"])
                check("classifier returns its cached classification", ROUTE, {"text": "first"})
                check("a different token selects different logits", ROUTE, {"text": "second"},
                      validity=lambda body: classification_labels(body["classification"]) ==
                      ["anger", "joy", "neutral", "amusement", "curiosity"])
                check("batch classification preserves order and variable lengths", ROUTE,
                      {"text": ["second", "first second", "unknown"]},
                      validity=lambda body: [batch[0]["label"] for batch in body["classification"]] ==
                      ["anger", "amusement", "curiosity"])
                check("classifier handles an empty batch", ROUTE, {"text": []}, 500)
                check("classifier rejects a non-string in a batch", ROUTE, {"text": ["first", 7]}, 500)
                check("classifier requires text", ROUTE, {}, 500)
                check("classifier rejects null text", ROUTE, {"text": None}, 500)
    print(f"{count - failures}/{count} local classification cases matched", flush=True)
    return bool(failures)


def main():
    from parity import ROOT, git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env |= {"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"}
    with tempfile.TemporaryDirectory(prefix="st-local-classify-") as directory:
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
            return compare_local_classify(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
