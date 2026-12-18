"""Compare the Rust cloud image routes against a fixed Node revision."""

import argparse
import base64
from email import policy
from email.parser import BytesParser
import json
import os
from pathlib import Path
import shutil
import tempfile

from parity import NO_BODY, ROOT, difference, git, https_upstream_fixture, reference, running, snapshot


AIML = "api.aimlapi.com"
BFL = "api.bfl.ai"
HUGGING_FACE = "api-inference.huggingface.co"
NANO = "nano-gpt.com"
STABILITY = "api.stability.ai"
DOWNLOAD = "image-fixture.invalid"


def normalize(record):
    headers = record["headers"].copy()
    body = record["body"]
    media = headers.get("content-type", "")
    if media.startswith("multipart/form-data;"):
        message = BytesParser(policy=policy.default).parsebytes(
            f"Content-Type: {media}\r\n\r\n{body}".encode()
        )
        body = [
            (part.get_param("name", header="content-disposition"), part.get_payload(decode=True).decode())
            for part in message.iter_parts()
        ]
        headers["content-type"] = "multipart/form-data"
    return {**record, "headers": headers, "body": body}


def compare_cloud_images(node_args, rust_args, baseline, temp, env):
    directory = temp / "cloud-images"
    count = failures = 0
    hosts = (AIML, BFL, HUGGING_FACE, NANO, STABILITY, DOWNLOAD)
    with https_upstream_fixture(directory, hosts) as (proxy, ca, _, replies, trace):
        env = {key: value for key, value in env.items() if not key.lower().endswith("_proxy")}
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        commands = []
        profiles = []
        for name, command, flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            profile = directory / name / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            command = command.copy()
            command[command.index(flag) + 1] = profile.parent
            commands.append(command + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                       "--requestProxyBypass", "127.0.0.1"])

        with running("Node cloud images", commands[0], baseline, temp, env) as node:
            with running("Rust cloud images", commands[1], ROOT, temp, env) as rust:
                def check(name, route, payload, code, expected, *calls):
                    nonlocal count, failures
                    count += 1
                    records = []
                    for server in (node, rust):
                        trace.clear()
                        reply = snapshot(server.send("POST", "/api/sd/" + route, payload))
                        records.append([reply, [normalize(record) for record in trace]])
                    node_result, rust_result = records
                    result, outbound = node_result
                    if node_result != rust_result:
                        failures += 1
                        print(f"FAIL {name}: {difference(node_result, rust_result)}", flush=True)
                    elif (result["status"], result["body"], outbound) != (code, expected, list(calls)):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {node_result!r}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                def outbound(host, path, *, method="GET", query=(), key=None, media=None, body=None):
                    headers = {}
                    if key:
                        headers["authorization"] = f"Bearer fixture-{key}"
                    if media:
                        headers["content-type"] = media
                    return {"host": host, "path": path, "query": list(query), "method": method,
                            "headers": headers, "body": body}

                def post(host, path, body, *, key=None):
                    return outbound(host, path, method="POST", key=key, media="application/json", body=body)

                aiml_models = "aimlapi/models"
                aiml_image = "aimlapi/generate-image"
                bfl_image = "bfl/generate"
                hf_image = "huggingface/generate"
                nano_image = "nanogpt/generate"
                stability_image = "stability/generate"
                for route in (aiml_models, aiml_image, bfl_image, hf_image, nano_image, stability_image):
                    check(f"{route} requires an active key", route, {}, 400, "Bad Request")
                for profile in profiles:
                    secrets = {
                        f"api_key_{provider}": [{"id": "fixture", "label": "Fixture", "active": True,
                                                "value": f"fixture-{provider}"}]
                        for provider in ("aimlapi", "bfl", "huggingface", "nanogpt", "stability")
                    }
                    (profile / "secrets.json").write_text(json.dumps(secrets))

                aiml_models_path = "/v1/models"
                aiml_models_call = outbound(AIML, aiml_models_path, key="aimlapi")
                replies[AIML, aiml_models_path] = (200, {}, {"data": [
                    {"type": "image", "id": "a", "info": {"name": "月光"}},
                    {"type": "image", "id": "b", "info": {"name": ""}},
                    {"type": "image", "id": "triposr"},
                    {"type": "image", "id": "flux/dev/image-to-image"},
                    {"type": "text", "id": "c"},
                    {"type": "image", "info": {"name": "with no id"}},
                ]})
                models = [{"value": "a", "text": "月光"}, {"value": "b", "text": "b"}, {"text": "with no id"}]
                check("AIMLAPI preserves model order and filters out unsupported models",
                      aiml_models, {}, 200, {"data": models}, aiml_models_call)
                replies[AIML, aiml_models_path] = (200, {}, {})
                check("AIMLAPI treats a missing models array as empty",
                      aiml_models, {}, 200, {"data": []}, aiml_models_call)
                replies[AIML, aiml_models_path] = (200, {}, {"data": {}})
                check("AIMLAPI rejects a malformed models response",
                      aiml_models, {}, 500, "Internal Server Error", aiml_models_call)

                image_payload = {"prompt": "山海", "model": "scene", "provider_option": {"seed": None}}
                aiml_path = "/v1/images/generations"
                aiml_call = post(AIML, aiml_path, image_payload, key="aimlapi")
                sample_path = "/image"
                sample_url = f"https://{DOWNLOAD}{sample_path}"
                download = outbound(DOWNLOAD, sample_path)
                image_bytes = b"\x89PNG\r\n\x1a\nfixture"
                image = base64.b64encode(image_bytes).decode()
                replies[DOWNLOAD, sample_path] = (200, {"Content-Type": "image/png"}, image_bytes)
                replies[AIML, aiml_path] = (201, {}, {"images": [{"b64_json": "a", "base64": "b"}]})
                check("AIMLAPI prioritizes its b64_json field", aiml_image, image_payload,
                      200, {"format": "png", "data": "a"}, aiml_call)
                replies[AIML, aiml_path] = (200, {}, {"data": [{"base64": "b"}]})
                check("AIMLAPI accepts the alternate inline response shape", aiml_image, image_payload,
                      200, {"format": "png", "data": "b"}, aiml_call)
                replies[AIML, aiml_path] = (200, {}, {"data": [{"url": sample_url}]})
                check("AIMLAPI downloads an image URL without passing authorization", aiml_image, image_payload,
                      200, {"format": "png", "data": image}, aiml_call, download)
                replies[AIML, aiml_path] = (200, {}, {"images": [], "data": [{"base64": "b"}]})
                check("AIMLAPI handles empty returned images", aiml_image, image_payload,
                      500, "No image returned", aiml_call)
                replies[AIML, aiml_path] = (200, {}, {"images": [{}]})
                check("AIMLAPI reports unsupported image data", aiml_image, image_payload,
                      500, "Internal error", aiml_call)
                replies[AIML, aiml_path] = (429, {}, b"\xef\xbb\xbfquota exceeded \xff")
                check("AIMLAPI relays upstream error text as UTF-8", aiml_image, image_payload,
                      500, "quota exceeded \uFFFD", aiml_call)

                hf_path = "/models/example/scene"
                hf_call = post(HUGGING_FACE, hf_path, {"inputs": "山海"}, key="huggingface")
                hf_payload = image_payload | {"model": "example/scene"}
                replies[HUGGING_FACE, hf_path] = (200, {"Content-Type": "image/png"}, image_bytes)
                check("Hugging Face forwards only the prompt and encodes the returned bytes",
                      hf_image, hf_payload, 200, {"image": image}, hf_call)
                replies[HUGGING_FACE, hf_path] = (503, {}, b"temporarily unavailable")
                check("Hugging Face returns the standard server error for upstream failure",
                      hf_image, hf_payload, 500, "Internal Server Error", hf_call)

                nano_path = "/api/generate-image"
                nano_call = post(NANO, nano_path, image_payload)
                replies[NANO, nano_path] = (200, {}, {"data": [{"b64_json": "first", "url": sample_url}]})
                check("NanoGPT preserves inline base64", nano_image, image_payload,
                      200, {"image": "first"}, nano_call)
                replies[NANO, nano_path] = (200, {}, {"data": [{"b64_json": "", "url": sample_url}]})
                check("NanoGPT downloads an image when inline base64 is absent", nano_image, image_payload,
                      200, {"image": image}, nano_call, download)
                replies[NANO, nano_path] = (404, {}, b"model missing")
                check("NanoGPT forwards provider error text", nano_image, image_payload,
                      500, "model missing", nano_call)
                replies[NANO, nano_path] = (200, {}, {"data": []})
                check("NanoGPT rejects an empty result array", nano_image, image_payload,
                      500, "Internal Server Error", nano_call)

                stability_fields = {"prompt": "line one\nline two", "seed": 0, "2": True, "1": None,
                                    "parameters": ["a", None, "b"], 'extra"\r': {"strength": 1}}
                form = [("1", "null"), ("2", "true"), ("prompt", "line one\r\nline two"),
                        ("seed", "0"), ("parameters", "a,,b"), ("extra%22%0D%0A", "[object Object]")]
                for model, endpoint in (("stable-image-ultra", "ultra"), ("stable-image-core", "core"),
                                        ("stable-diffusion-3", "sd3")):
                    path = f"/v2beta/stable-image/generate/{endpoint}"
                    replies[STABILITY, path] = (200, {"Content-Type": "image/png"}, image_bytes)
                    call = outbound(STABILITY, path, method="POST", key="stability",
                                    media="multipart/form-data", body=form)
                    check(f"Stability AI sends the ordered multipart fields to {endpoint}", stability_image,
                          {"model": model, "payload": stability_fields}, 200, image, call)
                check("Stability AI rejects an unknown model without contacting the provider",
                      stability_image, {"model": "unknown", "payload": {}}, 500, "Internal Server Error")
                check("Stability AI rejects absent payload", stability_image, {"model": "stable-image-core"},
                      500, "Internal Server Error")
                replies[STABILITY, "/v2beta/stable-image/generate/core"] = (429, {}, b"rate limited")
                check("Stability AI returns the standard upstream failure", stability_image,
                      {"model": "stable-image-core", "payload": ["first", 2]}, 500, "Internal Server Error",
                      outbound(STABILITY, "/v2beta/stable-image/generate/core", method="POST", key="stability",
                               media="multipart/form-data", body=[("0", "first"), ("1", "2")]))

                bfl_payload = {"prompt": "山海", "steps": 20, "guidance": 3, "width": 840, "height": 210,
                               "prompt_upsampling": False, "unused": "discard"}
                bfl_defaults = {"seed": None, "safety_tolerance": 6, "output_format": "jpeg"}
                bfl_path = "/v1/flux-pro"
                replies[BFL, bfl_path] = (200, {}, {"id": "fixture job"})
                replies[BFL, "/v1/get_result"] = (200, {}, {"status": "Ready", "result": {"sample": sample_url}})
                bfl_submit = post(BFL, bfl_path, {key: value for key, value in (bfl_payload | bfl_defaults).items()
                                                  if key != "unused"})
                bfl_poll = outbound(BFL, "/v1/get_result", query=[("id", "fixture job")])
                check("BFL polls the fallback result URL and downloads its sample", bfl_image,
                      bfl_payload | {"model": "flux-pro"}, 200, {"image": image}, bfl_submit, bfl_poll, download)

                bfl_path = "/v1/flux-pro-1.1-ultra"
                replies[BFL, bfl_path] = (200, {}, {"id": "ignored", "polling_url": f"https://{BFL}/v1/status?id=ultra"})
                seen = 0

                def bfl_status(_):
                    nonlocal seen
                    seen += 1
                    if seen % 2:
                        return 200, {}, {"status": "Pending"}
                    return 200, {}, {"status": "Ready", "result": {"sample": sample_url}}

                replies[BFL, "/v1/status"] = bfl_status
                bfl_submit = post(BFL, bfl_path, bfl_defaults | {"prompt": "山海", "aspect_ratio": "7:3"})
                bfl_poll = outbound(BFL, "/v1/status", query=[("id", "ultra")])
                check("BFL clamps ultra aspect ratio and retries pending jobs", bfl_image,
                      bfl_payload | {"model": "flux-pro-1.1-ultra"}, 200, {"image": image},
                      bfl_submit, bfl_poll, bfl_poll, download)

                bfl_path = "/v1/flux-pro-1.1"
                replies[BFL, bfl_path] = (200, {}, {"id": "failed"})
                replies[BFL, "/v1/get_result"] = (200, {}, {"status": "Failed"})
                bfl_submit = post(BFL, bfl_path, bfl_defaults | {"prompt": "山海", "width": 840, "height": 210,
                                                                "prompt_upsampling": False, "seed": 0})
                check("BFL removes step and guidance parameters for pro-1.1 and reports failed jobs",
                      bfl_image, bfl_payload | {"model": "flux-pro-1.1", "seed": 0},
                      500, "Internal Server Error", bfl_submit,
                      outbound(BFL, "/v1/get_result", query=[("id", "failed")]))

    print(f"{count - failures}/{count} cloud image cases matched", flush=True)
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--node-modules", type=Path, default=ROOT / "node_modules")
    parser.add_argument("--rust-binary", type=Path, default=ROOT / "rust/target/debug/sillytavern-rebuild")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"})
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    with tempfile.TemporaryDirectory(prefix="st-cloud-images-") as directory:
        temp = Path(directory).resolve()
        with reference(temp / "develop", revision, args.node_modules.resolve()) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node_data = temp / "node-data"
            node = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                    "--browserLaunchEnabled", "false"]
            with running("Node frontend", node, baseline, temp, env):
                bundles = list(node_data.glob("_webpack/*/output/lib.js"))
                if not bundles:
                    bundles = list(baseline.glob("dist/_webpack/*/output/lib.js"))
                bundle, = bundles
            rust = [args.rust_binary.resolve(), "--config-path", config,
                    "--data-root", temp / "rust-data", "--bundle", bundle]
            return compare_cloud_images(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
