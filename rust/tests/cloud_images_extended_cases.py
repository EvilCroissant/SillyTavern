"""Compare Chutes, ElectronHub, Comfy RunPod and fal.ai images to develop."""

import argparse
import base64
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import socket
import tempfile
import time
from urllib.request import Request

from parity import ROOT, difference, git, https_upstream_fixture, reference, running, snapshot


CHUTES = "api.chutes.ai"
CHUTES_IMAGE = "image.chutes.ai"
ELECTRON = "api.electronhub.ai"
RUNPOD = "api.runpod.ai"
FAL = "fal.ai"
FAL_QUEUE = "queue.fal.run"
FAL_IMAGE = "fal-image.invalid"


def compare_cloud_images_extended(node_args, rust_args, baseline, temp, env):
    directory = temp / "cloud-images-extended"
    count = failures = 0
    hosts = (CHUTES, CHUTES_IMAGE, ELECTRON, RUNPOD, FAL, FAL_QUEUE, FAL_IMAGE)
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

        with running("Node additional cloud images", commands[0], baseline, temp, env) as node:
            with running("Rust additional cloud images", commands[1], ROOT, temp, env) as rust:
                def check(name, route, payload, expected_status, expected_body, *calls):
                    nonlocal count, failures
                    count += 1
                    records = []
                    for server in (node, rust):
                        trace.clear()
                        reply = snapshot(server.send("POST", "/api/sd/" + route, payload))
                        records.append([reply, list(trace)])
                    node_result, rust_result = records
                    reply, outgoing = node_result
                    if node_result != rust_result:
                        failures += 1
                        print(f"FAIL {name}: {difference(node_result, rust_result)}", flush=True)
                    elif (reply["status"], reply["body"], outgoing) != (expected_status, expected_body, list(calls)):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {node_result!r}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                def call(host, path, *, method="GET", body=None, bearer=False, media=None, fal=False, query=()):
                    headers = {}
                    if bearer or fal:
                        headers["authorization"] = "Key fixture-key" if fal else "Bearer fixture-key"
                    if media:
                        headers["content-type"] = media
                    if media == "text/plain;charset=UTF-8" and body is not None:
                        body = json.dumps(body, ensure_ascii=False, separators=(",", ":"))
                    return {"host": host, "path": path, "method": method, "headers": headers,
                            "body": body, "query": list(query)}

                key_names = {
                    "chutes/models": "chutes", "chutes/generate": "chutes",
                    "electronhub/models": "electronhub", "electronhub/generate": "electronhub",
                    "comfyrunpod/ping": "comfy_runpod", "comfyrunpod/generate": "comfy_runpod",
                    "falai/generate": "falai",
                }
                for route in key_names:
                    check(f"{route} requires an active key", route, {}, 400, "Bad Request")

                electron_json = dict(bearer=True, media="application/json")
                model_path = "/v1/models/fixture/model"
                replies[ELECTRON, model_path] = (200, {}, {"sizes": ["1024x1024"], "ignored": 1})
                check("ElectronHub sizes does not require a credential", "electronhub/sizes",
                      {"model": "fixture/model"}, 200, {"sizes": ["1024x1024"]},
                      call(ELECTRON, model_path, media="application/json"))
                replies[ELECTRON, model_path] = (200, {}, {"sizes": None})
                check("ElectronHub sizes rejects missing metadata", "electronhub/sizes",
                      {"model": "fixture/model"}, 500, "Internal Server Error",
                      call(ELECTRON, model_path, media="application/json"))

                secrets = {f"api_key_{key}": [{"id": "test", "value": "fixture-key", "label": "fixture", "active": True}]
                           for key in set(key_names.values())}
                for profile in profiles:
                    (profile / "secrets.json").write_text(json.dumps(secrets))

                model_path = "/v1/models"
                model = {"id": "image-fixture", "name": "Image Fixture", "vendor": "Fixture",
                         "endpoints": ["/v1/chat/completions", "/v1/images/generations"]}
                replies[ELECTRON, model_path] = (200, {}, {"data": [None, model, {"id": "text"}]})
                check("ElectronHub filters image endpoints and preserves model fields", "electronhub/models", {},
                      200, [model | {"value": "image-fixture", "text": "Image Fixture"}],
                      call(ELECTRON, model_path, **electron_json))
                replies[ELECTRON, model_path] = (200, {}, {"data": {}})
                check("ElectronHub rejects malformed models", "electronhub/models", {}, 500,
                      "Internal Server Error", call(ELECTRON, model_path, **electron_json))

                image_path = "/v1/images/generations"
                replies[ELECTRON, image_path] = (200, {}, {"data": [{"b64_json": "fixture-base64", "ignored": 1}]})
                check("ElectronHub passes optional size and drops falsey quality", "electronhub/generate",
                      {"model": "fixture", "prompt": "Forest", "size": "1024x1024", "quality": 0, "extra": 4},
                      200, {"image": "fixture-base64"}, call(ELECTRON, image_path, method="POST",
                      body={"model": "fixture", "prompt": "Forest", "response_format": "b64_json",
                            "size": "1024x1024"}, **electron_json))
                replies[ELECTRON, image_path] = (200, {}, {"data": [{"url": "https://image.invalid/"}]})
                check("ElectronHub requires an inline image", "electronhub/generate", {}, 500,
                      "Internal Server Error", call(ELECTRON, image_path, method="POST",
                      body={"response_format": "b64_json"}, **electron_json))

                chutes_models = "/chutes/"
                chutes_query = [("template", "diffusion"), ("include_public", "true"), ("limit", "999")]
                replies[CHUTES, chutes_models] = (200, {}, {"items": [{"name": "Zulu"}, {"name": "Alpha"}]})
                check("Chutes filters the catalog by diffusion and sorts names", "chutes/models", {}, 200,
                      [{"value": name, "text": name} for name in ("Alpha", "Zulu")],
                      call(CHUTES, chutes_models, query=chutes_query, **electron_json))
                replies[CHUTES, chutes_models] = (200, {}, {"items": None})
                check("Chutes rejects missing items", "chutes/models", {}, 500, "Internal Server Error",
                      call(CHUTES, chutes_models, query=chutes_query, **electron_json))

                binary = b"\x89PNG\r\nfixture"
                image = {"image": base64.b64encode(binary).decode()}
                replies[CHUTES_IMAGE, "/generate"] = (200, {"Content-Type": "image/png"}, binary)
                chutes_default = {"guidance_scale": 7, "width": 1024, "height": 1024, "num_inference_steps": 10}
                check("Chutes defaults falsey values and encodes the provider bytes", "chutes/generate",
                      {"model": "chute", "width": 0, "height": 768, "steps": 0, "negative_prompt": None},
                      200, image, call(CHUTES_IMAGE, "/generate", method="POST",
                      body={"model": "chute", "negative_prompt": None} | chutes_default | {"height": 768},
                      **electron_json))
                replies[CHUTES_IMAGE, "/generate"] = (400, {}, {"error": "fixture"})
                check("Chutes standardizes provider HTTP errors", "chutes/generate", {}, 500,
                      "Internal Server Error", call(CHUTES_IMAGE, "/generate", method="POST",
                      body=chutes_default, **electron_json))

                prefix = "/v2/abc"
                runpod_url = "https://" + RUNPOD + prefix + "/"
                replies[RUNPOD, prefix + "/health"] = (200, {}, {"workers": {"ready": 0}})
                check("RunPod health accepts zero ready workers", "comfyrunpod/ping", {"url": runpod_url},
                      200, "OK", call(RUNPOD, prefix + "/health", bearer=True))
                replies[RUNPOD, prefix + "/health"] = (200, {}, {})
                check("RunPod health rejects missing worker metadata", "comfyrunpod/ping", {"url": runpod_url},
                      500, "Internal Server Error", call(RUNPOD, prefix + "/health", bearer=True))
                replies[RUNPOD, prefix + "/run"] = (200, {}, {"id": "fixture"})
                poll_path = prefix + "/status/fixture"

                def poll_result(_):
                    seen = sum(record["path"] == poll_path for record in trace)
                    if seen == 1:
                        return 200, {}, {"status": "IN_PROGRESS"}
                    return 200, {}, {"output": {"images": [{"filename": "result.JPEG", "data": "fixture-base64"}]}}

                replies[RUNPOD, poll_path] = poll_result
                workflow = {"4": {"class_type": "KSampler", "inputs": {"steps": 8}}}
                launch = call(RUNPOD, prefix + "/run", method="POST", bearer=True,
                              media="text/plain;charset=UTF-8", body={"input": {"workflow": workflow}})
                poll = call(RUNPOD, poll_path, bearer=True)
                check("RunPod wraps workflows and polls for the first image", "comfyrunpod/generate",
                      {"url": runpod_url, "prompt": json.dumps({"prompt": workflow})}, 200,
                      {"format": "jpeg", "data": "fixture-base64"}, launch, poll, poll)
                wrapped = {"input": {"workflow": workflow, "extra": 1}}
                replies[RUNPOD, poll_path] = (200, {}, {"output": {"images": [{"filename": ".image", "data": None}]}})
                check("RunPod preserves a wrapped workflow and defaults the filename extension",
                      "comfyrunpod/generate", {"url": runpod_url, "prompt": json.dumps({"prompt": wrapped})},
                      200, {"format": "png", "data": None}, launch | {
                          "body": json.dumps(wrapped, ensure_ascii=False, separators=(",", ":"))}, poll)
                replies[RUNPOD, prefix + "/run"] = (503, {}, {"error": "fixture"})
                check("RunPod reports submission errors in HTML", "comfyrunpod/generate",
                      {"url": runpod_url, "prompt": json.dumps({"prompt": workflow})},
                      500, "ComfyUI returned an error.", launch)
                check("RunPod preserves the missing prompt error", "comfyrunpod/generate",
                      {"url": runpod_url}, 500, '"undefined" is not valid JSON')

                replies[RUNPOD, prefix + "/run"] = (200, {}, {"id": "fixture"})
                cancel_path = prefix + "/cancel/fixture"
                replies[RUNPOD, cancel_path] = (200, {}, {"status": "CANCELLED"})
                def after_disconnect(_):
                    if any(record["path"] == cancel_path for record in trace):
                        return 200, {}, {"output": {"images": [{"filename": "result.png"}]}}
                    return 200, {}, {"status": "IN_PROGRESS"}

                replies[RUNPOD, poll_path] = after_disconnect
                count += 1
                observations = []
                route = "/api/sd/comfyrunpod/generate"
                for server in (node, rust):
                    trace.clear()
                    request = Request(server.url + route)
                    for handler in server.opener.handlers:
                        if hasattr(handler, "cookiejar"):
                            handler.cookiejar.add_cookie_header(request)
                    headers = dict(request.header_items()) | {
                        "Content-Type": "application/json", "X-CSRF-Token": server.csrf,
                    }
                    connection = HTTPConnection("127.0.0.1", server.port, timeout=10)
                    try:
                        connection.request("POST", route, json.dumps({
                            "url": runpod_url, "prompt": json.dumps({"prompt": workflow}),
                        }), headers)
                        deadline = time.monotonic() + 5
                        while not any(record["path"] == poll_path for record in trace):
                            if time.monotonic() >= deadline:
                                raise AssertionError("RunPod did not poll the job")
                            time.sleep(0.02)
                        connection.sock.shutdown(socket.SHUT_RDWR)
                    finally:
                        connection.close()
                    deadline = time.monotonic() + 5
                    while not any(record["path"] == cancel_path for record in trace):
                        if time.monotonic() >= deadline:
                            break
                        time.sleep(0.02)
                    time.sleep(0.6)
                    observations.append([record for record in trace if record["path"] == cancel_path])
                expected = [call(RUNPOD, cancel_path, method="POST", bearer=True)]
                if observations != [expected, expected]:
                    failures += 1
                    print(f"FAIL RunPod cancels the job after disconnect: {observations!r}", flush=True)
                else:
                    print("PASS RunPod cancels the job after disconnect", flush=True)

                def fal_catalog(record):
                    page = dict(record["query"])["page"]
                    items = ([{"title": "Zulu", "modelUrl": "https://fal.ai/models/fal-ai/z"},
                              {"title": "Control Flux", "modelUrl": "https://fal.ai/models/fal-ai/hidden"}]
                             if page == "1" else [
                                 {"title": "Alpha", "modelUrl": "https://fal.ai/models/fal-ai/a"},
                                 {"title": "Missing Slug", "modelUrl": "https://fal.ai/models/custom"},
                                 {"title": "FLUX LoRA", "modelUrl": "https://fal.ai/models/fal-ai/lora"}])
                    return 200, {}, {"items": items, "page": int(page), "pages": 3}

                replies[FAL, "/api/models"] = fal_catalog
                check("fal.ai filters paginated public models and sorts by title", "falai/models", {}, 200,
                      [{"value": "a", "text": "Alpha (a)"}, {"text": "Missing Slug (undefined)"},
                       {"value": "z", "text": "Zulu (z)"}], *[
                          call(FAL, "/api/models", query=[("categories", "text-to-image"), ("page", page)])
                          for page in ("1", "2")])
                replies[FAL, "/api/models"] = (200, {}, {"items": {}})
                check("fal.ai rejects a malformed catalog", "falai/models", {}, 500, "Internal Server Error",
                      call(FAL, "/api/models", query=[("categories", "text-to-image"), ("page", "1")]))

                fal_submit = "/fal-ai/fixture/model"
                fal_status = "/task/status"
                fal_result = "/task/response"
                expected_payload = {"prompt": "Forest", "image_size": {"width": 512}, "num_inference_steps": 20,
                                    "seed": 0, "guidance_scale": 3, "enable_safety_checker": False,
                                    "safety_tolerance": 6}
                fal_payload = {"model": "fixture/model", "prompt": "Forest", "width": 512,
                               "steps": 20, "seed": 0, "guidance": 3, "ignored": 1}
                submit = call(FAL_QUEUE, fal_submit, method="POST", fal=True,
                              media="application/json", body=expected_payload)
                status = call(FAL_QUEUE, fal_status, fal=True)
                result = call(FAL_QUEUE, fal_result, fal=True)
                replies[FAL_QUEUE, fal_submit] = (200, {}, {"status_url": "https://" + FAL_QUEUE + fal_status})
                replies[FAL_QUEUE, fal_status] = (200, {}, {
                    "status": "COMPLETED", "response_url": "https://" + FAL_QUEUE + fal_result})
                replies[FAL_QUEUE, fal_result] = (200, {}, {"images": [{"url": "https://" + FAL_IMAGE + "/sample"}]})
                replies[FAL_IMAGE, "/sample"] = (200, {}, binary)
                check("fal.ai polls and downloads an image with its Key authorization", "falai/generate",
                      fal_payload, 200, image, submit, status, result, call(FAL_IMAGE, "/sample", fal=True))
                replies[FAL_QUEUE, fal_result] = (422, {}, {"detail": [{"loc": ["body", "prompt"], "msg": "fixture"}]})
                check("fal.ai returns the provider's validation detail", "falai/generate", fal_payload, 500,
                      "prompt: fixture", submit, status, result)
                replies[FAL_QUEUE, fal_status] = (200, {}, {"status": "FAILED", "reason": "fixture"})
                check("fal.ai sends the job result for an unknown terminal status", "falai/generate",
                      fal_payload, 500, {"status": "FAILED", "reason": "fixture"}, submit, status)
                replies[FAL_QUEUE, fal_submit] = (422, {}, {"error": "fixture"})
                check("fal.ai uses a null seed when the seed is omitted", "falai/generate",
                      {key: value for key, value in fal_payload.items() if key != "seed"},
                      500, "Internal Server Error", submit | {"body": expected_payload | {"seed": None}})

    print(f"{count - failures}/{count} additional cloud image cases matched", flush=True)
    return bool(failures)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--rust-bin", required=True, type=Path)
    cli.add_argument("--revision", default="develop")
    args = cli.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env |= {"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"}
    with tempfile.TemporaryDirectory(prefix="st-cloud-images-extended-") as directory:
        temp = Path(directory).resolve()
        revision = git("rev-parse", "--verify", args.revision + "^{commit}")
        with reference(temp / "develop", revision, None) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node_data = temp / "node-data"
            node = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                    "--browserLaunchEnabled", "false"]
            with running("Node frontend", node, baseline, temp, env):
                bundles = (list(node_data.glob("_webpack/*/output/lib.js"))
                           or list(baseline.glob("dist/_webpack/*/output/lib.js")))
                bundle, = bundles
            rust = [args.rust_bin.resolve(), "--config-path", config, "--data-root", temp / "rust-data",
                    "--bundle", bundle]
            return compare_cloud_images_extended(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
