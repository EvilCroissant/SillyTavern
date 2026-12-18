"""Compare cloud image and video routes with the pinned Node server."""

import argparse
import base64
from email import policy
from email.parser import BytesParser
import json
import os
from pathlib import Path
import shutil
import tempfile

from parity import ROOT, difference, git, https_upstream_fixture, reference, running, snapshot


POLL = "gen.pollinations.ai"
TOGETHER = "api.together.xyz"
WORKERS = "api.cloudflare.com"
XAI = "api.x.ai"
ZAI = "api.z.ai"
ZAI_IMAGE = "assets.fixture.z.ai"
DOWNLOAD = "cloud-generation-fixture.invalid"
ROUTER = "openrouter.ai"
INTERNAL = "Internal Server Error"


def normalize(record):
    headers = record["headers"].copy()
    media = headers.get("content-type", "")
    body = record["body"]
    if media.startswith("multipart/form-data;"):
        message = BytesParser(policy=policy.default).parsebytes(
            f"Content-Type: {media}\r\n\r\n{body}".encode()
        )
        body = [(part.get_param("name", header="content-disposition"),
                 part.get_payload(decode=True).decode()) for part in message.iter_parts()]
        headers["content-type"] = "multipart/form-data"
    return {**record, "headers": headers, "body": body}


def compare_cloud_generation(node_args, rust_args, baseline, temp, env):
    directory = temp / "cloud-generation"
    count = failures = 0
    hosts = (POLL, TOGETHER, WORKERS, XAI, ZAI, ZAI_IMAGE, DOWNLOAD, ROUTER)
    with https_upstream_fixture(directory, hosts) as (proxy, ca, _, replies, trace):
        env = {key: value for key, value in env.items() if not key.lower().endswith("_proxy")}
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        profiles = []
        commands = []
        for name, command, flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            profile = directory / name / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            command = command.copy()
            command[command.index(flag) + 1] = profile.parent
            commands.append(command + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                       "--requestProxyBypass", "127.0.0.1"])

        with running("Node cloud generation", commands[0], baseline, temp, env) as node:
            with running("Rust cloud generation", commands[1], ROOT, temp, env) as rust:
                def check(name, route, payload, code, body, *calls):
                    nonlocal count, failures
                    count += 1
                    received = []
                    for server in (node, rust):
                        trace.clear()
                        reply = snapshot(server.send("POST", route, payload))
                        received.append([reply, [normalize(record) for record in trace]])
                    result, outbound = received[0]
                    if received[0] != received[1]:
                        failures += 1
                        print(f"FAIL {name}: {difference(*received)}", flush=True)
                    elif (result["status"], result["body"], outbound) != (code, body, list(calls)):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {received[0]!r}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                def call(host, path, *, method="GET", key=None, media=None, body=None, query=()):
                    headers = {}
                    if key:
                        headers["authorization"] = f"Bearer fixture-{key}"
                    if media:
                        headers["content-type"] = media
                    return {"host": host, "path": path, "query": list(query), "method": method,
                            "headers": headers, "body": body}

                def post(host, path, key, body):
                    return call(host, path, method="POST", key=key, media="application/json", body=body)

                routes = ("/api/sd/pollinations/generate", "/api/sd/together/models",
                          "/api/sd/together/generate", "/api/sd/workersai/models",
                          "/api/sd/workersai/generate", "/api/sd/xai/generate",
                          "/api/sd/zai/generate", "/api/sd/zai/generate-video")
                for route in routes:
                    check(f"{route} requires an active key", route, {}, 400, "Bad Request")
                poll, together_models, together, workers_models, workers, xai, zai, video = routes
                router = "/api/openrouter/image/generate"
                check("OpenRouter reports the missing key in JSON", router, {}, 400,
                      {"error": "OpenRouter API key not found"})
                for profile in profiles:
                    keys = ("pollinations", "togetherai", "workers_ai", "xai", "zai", "openrouter")
                    secrets = {f"api_key_{key}": [{"id": "fixture", "label": "Fixture", "active": True,
                                                    "value": f"fixture-{key}"}] for key in keys}
                    (profile / "secrets.json").write_text(json.dumps(secrets))

                pixel = b"\x89PNG\r\n\x1a\nfixture"
                encoded = base64.b64encode(pixel).decode()
                path = "/image/models"
                replies[POLL, path] = (200, {}, [{"name": "flux"}, {}, {"name": None}])
                check("Pollinations lists names in provider order", "/api/sd/pollinations/models", {}, 200,
                      [{"value": "flux", "text": "flux"}, {}, {"value": None, "text": None}], call(POLL, path))
                replies[POLL, path] = (200, {}, {"not": "a model list"})
                check("Pollinations rejects a malformed list", "/api/sd/pollinations/models", {}, 500,
                      INTERNAL, call(POLL, path))
                path = "/image/%E6%9C%88%20%2F%3F"
                replies[POLL, path] = (200, {"Content-Type": "image/webp; charset=binary"}, pixel)
                body = {"prompt": "月 /?", "width": None, "height": 0, "enhance": True,
                        "seed": "003", "model": "flux"}
                query = [("model", "flux"), ("negative_prompt", "undefined"), ("seed", "003"),
                         ("width", "1024"), ("height", "0"), ("enhance", "true")]
                check("Pollinations encodes the prompt and forwards explicit generation settings", poll, body, 200,
                      {"image": encoded, "format": "webp"}, call(POLL, path, key="pollinations", query=query))
                replies[POLL, path] = (429, {}, b"rate limit")
                check("Pollinations maps a rejected generation to 500", poll, body, 500,
                      INTERNAL, call(POLL, path, key="pollinations", query=query))

                path = "/api/models"
                replies[TOGETHER, path] = (200, {}, [{"type": "image", "id": "first", "display_name": "Image"},
                                                     {"type": "text", "id": "skip"},
                                                     {"type": "image", "display_name": None}])
                check("Together lists only image models", together_models, {}, 200,
                      [{"value": "first", "text": "Image"}, {"text": None}],
                      call(TOGETHER, path, key="togetherai"))
                path = "/v1/images/generations"
                body = {"seed": None, "model": "first", "prompt": "hello", "ignored": 1}
                request = {"seed": None, "model": "first", "prompt": "hello", "n": 1}
                replies[TOGETHER, path] = (200, {}, {"data": [{"b64_json": encoded}]})
                check("Together preserves a null seed and inline image", together, body, 200,
                      {"format": "jpg", "data": encoded}, post(TOGETHER, path, "togetherai", request))
                replies[TOGETHER, path] = (200, {}, {"data": [{"url": f"https://{DOWNLOAD}/together"}]})
                replies[DOWNLOAD, "/together"] = (404, {}, pixel)
                check("Together uses the download bytes regardless of the download status", together, body, 200,
                      {"format": "jpg", "data": encoded}, post(TOGETHER, path, "togetherai", request),
                      call(DOWNLOAD, "/together"))
                replies[TOGETHER, path] = (500, {}, {"error": "provider error"})
                check("Together maps a provider error to 500", together, body, 500,
                      INTERNAL, post(TOGETHER, path, "togetherai", request))

                workers_prefix = "/client/v4/accounts/test%2Fid/ai"
                path = workers_prefix + "/models/search"
                query = [("task", "Text-to-Image"), ("per_page", "1000")]
                check("Workers AI requires an account ID", workers_models, {}, 400, "Bad Request")
                check("Workers AI requires a model", workers, {"account_id": "test/id"}, 400, "Bad Request")
                replies[WORKERS, path] = (200, {}, {"success": True, "result": [{"name": "@cf/first"}, {}]})
                check("Workers AI encodes the account and lists image models", workers_models,
                      {"account_id": " test/id "}, 200, [{"value": "@cf/first", "text": "@cf/first"}, {}],
                      call(WORKERS, path, key="workers_ai", query=query))
                replies[WORKERS, path] = (200, {}, {"success": False, "result": []})
                check("Workers AI rejects unsuccessful model discovery", workers_models,
                      {"account_id": "test/id"}, 500, INTERNAL,
                      call(WORKERS, path, key="workers_ai", query=query))

                path = workers_prefix + "/run/@cf/example"
                body = {"account_id": "test/id", "model": "@cf/example", "prompt": "hello",
                        "width": "0x100", "height": 0, "negative_prompt": "", "steps": "bad",
                        "scale": "2.5", "seed": "42"}
                request = {"prompt": "hello", "width": 256, "num_steps": None, "guidance": 2.5, "seed": 42}
                replies[WORKERS, path] = (200, {"Content-Type": "image/png"}, pixel)
                check("Workers AI converts optional numbers and reads raw image bytes", workers, body, 200,
                      {"format": "png", "image": encoded}, post(WORKERS, path, "workers_ai", request))
                replies[WORKERS, path] = (401, {}, "失敗".encode())
                check("Workers AI relays provider error text", workers, body, 500, "失敗",
                      post(WORKERS, path, "workers_ai", request))
                path = workers_prefix + "/run/@cf/flux-2"
                body = {"account_id": "test/id", "model": "@cf/flux-2", "prompt": "moon",
                        "width": "1024", "negative_prompt": "blur", "seed": 0}
                request = [("prompt", "moon"), ("negative_prompt", "blur"), ("width", "1024"), ("seed", "0")]
                flux_call = call(WORKERS, path, method="POST", key="workers_ai",
                                 media="multipart/form-data", body=request)
                replies[WORKERS, path] = (200, {}, {"result": {"image": ""}, "image": encoded})
                check("Workers AI sends ordered Flux form fields and accepts top-level image data", workers,
                      body, 200, {"format": "png", "image": encoded}, flux_call)
                check("Workers AI Flux preserves non-finite numbers as form strings", workers,
                      body | {"steps": "bad", "scale": "Infinity"}, 200,
                      {"format": "png", "image": encoded},
                      flux_call | {"body": request[:-1] + [
                          ("num_steps", "NaN"), ("guidance", "Infinity"), request[-1],
                      ]})
                replies[WORKERS, path] = (200, {}, {"result": {"image": None}})
                check("Workers AI rejects partner JSON without image data", workers, body, 500, INTERNAL, flux_call)

                path = "/v1/images/generations"
                request = {"prompt": "hello", "aspect_ratio": "16:9", "response_format": "b64_json"}
                body = {"prompt": "hello", "aspect_ratio": "16:9", "ignored": 1}
                replies[XAI, path] = (200, {}, {"data": [{"b64_json": encoded}]})
                check("xAI raw image payloads use the JPEG extension", xai, body, 200,
                      {"image": encoded, "format": "jpg"}, post(XAI, path, "xai", request))
                replies[XAI, path] = (200, {}, {"data": [{"b64_json": f"data:image/png;base64,{encoded}"}]})
                check("xAI reads the format from a data URL", xai, body, 200,
                      {"image": encoded, "format": "png"}, post(XAI, path, "xai", request))

                path = "/api/paas/v4/images/generations"
                body = {"prompt": "hello", "model": "cogview", "size": "768x1024", "ignored": True}
                request = {"prompt": "hello", "model": "cogview", "size": "768x1024"}
                create = post(ZAI, path, "zai", request)
                replies[ZAI, path] = (200, {}, {"data": [{"url": f"https://{DOWNLOAD}/denied.png"}]})
                check("Z.AI rejects an unrecognized image host", zai, body, 500, INTERNAL, create)
                replies[ZAI, path] = (200, {}, {"data": [{"url": f"https://{ZAI_IMAGE}/file.WeBp?fixture=yes"}]})
                dl = call(ZAI_IMAGE, "/file.WeBp", query=[("fixture", "yes")])

                def image_attempt(_):
                    count = sum(item["path"] == "/file.WeBp" for item in trace)
                    return (404, {}, b"queued") if count == 1 else (200, {}, pixel)

                replies[ZAI_IMAGE, "/file.WeBp"] = image_attempt
                check("Z.AI retries an unavailable image and infers the extension", zai, body, 200,
                      {"image": encoded, "format": "webp"}, create, dl, dl)
                replies[ZAI_IMAGE, "/file.WeBp"] = (429, {}, b"busy")
                check("Z.AI stops retrying on an upstream status other than 404", zai, body, 500,
                      INTERNAL, create, dl)

                path = "/api/paas/v4/videos/generations"
                generate = post(ZAI, path, "zai", {"prompt": "movie", "aspect_ratio": "16:9"})
                body = {"prompt": "movie", "aspect_ratio": "16:9", "ignored": 42}
                replies[ZAI, path] = (403, {}, b"denied")
                check("Z.AI video maps job creation rejection to 500", video, body, 500, INTERNAL, generate)
                replies[ZAI, path] = (200, {}, {"id": "video-job"})
                poll_path = "/api/paas/v4/async-result/video-job"
                poll_video = call(ZAI, poll_path, key="zai")
                replies[ZAI, poll_path] = (400, {}, b"job rejected")
                check("Z.AI video relays polling error text", video, body, 500, "job rejected", generate, poll_video)
                replies[ZAI, poll_path] = (200, {}, {"task_status": "FAIL"})
                check("Z.AI video reports a failed job", video, body, 500, "Video generation failed",
                      generate, poll_video)
                replies[ZAI, poll_path] = (200, {}, {"task_status": "SUCCESS",
                                                     "video_result": [{"url": f"https://{DOWNLOAD}/clip"}]})
                replies[DOWNLOAD, "/clip"] = (200, {"Content-Type": "video/mp4"}, pixel)
                check("Z.AI video returns MP4 bytes encoded as base64 after polling", video, body, 200,
                      {"format": "mp4", "video": encoded}, generate, poll_video, call(DOWNLOAD, "/clip"))

                path = "/api/v1/chat/completions"
                body = {"model": "fixture/imagine", "prompt": "moon", "aspect_ratio": False}
                request = {"model": "fixture/imagine", "messages": [{"role": "user", "content": "moon"}],
                           "modalities": ["image"], "image_config": {"aspect_ratio": "1:1"}}
                invoke = post(ROUTER, path, "openrouter", request)
                check("OpenRouter requires both a model and prompt", router, {"model": "only"}, 400,
                      {"error": "Model and prompt are required"})
                image_url = {"url": f"data:image/webp;base64,{encoded}"}
                replies[ROUTER, path] = (200, {}, {"choices": [{"message": {"images": [{"image_url": image_url}]}}]})
                check("OpenRouter returns the data URL and uses a default ratio", router, body, 200,
                      {"format": "webp", "image": encoded}, invoke)
                image_url["url"] = f"https://{DOWNLOAD}/external"
                check("OpenRouter requires inline base64 data", router, body, 500, INTERNAL, invoke)

    print(f"{count - failures}/{count} cloud generation cases matched", flush=True)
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
    with tempfile.TemporaryDirectory(prefix="st-cloud-generation-") as directory:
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
            return compare_cloud_generation(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
