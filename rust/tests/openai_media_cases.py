"""Compare OpenAI image and speech proxy routes against a local HTTPS fixture."""

import argparse
import json
import os
from pathlib import Path
import shutil
import tempfile

from parity import NO_BODY, ROOT, difference, git, https_upstream_fixture, reference, running, snapshot


HOST = "api.openai.com"
IMAGE = "/v1/images/generations"
VOICE = "/v1/audio/speech"
TOKEN = "synthetic-openai-media-active"


def compare_openai_media(node_args, rust_args, baseline, temp, env):
    directory = temp / "openai-media"
    count = failures = 0
    with https_upstream_fixture(directory, (HOST,)) as (proxy, ca, _, replies, trace):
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

        with (running("Node OpenAI media", commands[0], baseline, temp, env) as node,
              running("Rust OpenAI media", commands[1], ROOT, temp, env) as rust):
            def check(name, target, payload, code, media, expected, outbound=NO_BODY):
                nonlocal count, failures
                count += 1
                path = "/api/openai/generate-" + ("voice" if target == VOICE else "image")
                expected_calls = [] if outbound is NO_BODY else [{
                    "host": HOST, "path": target, "query": [], "method": "POST",
                    "headers": {"authorization": f"Bearer {TOKEN}", "content-type": "application/json"},
                    "body": outbound,
                }]
                records = []
                for server in (node, rust):
                    trace.clear()
                    reply = server.send("POST", path, payload)
                    result = snapshot(reply)
                    if media == "audio/mpeg":
                        result["body"] = reply[2]
                    records.append([result, trace.copy()])
                node_result, rust_result = records
                result, calls = node_result
                if node_result != rust_result:
                    failures += 1
                    print(f"FAIL {name}: {difference(node_result, rust_result)}", flush=True)
                elif (result["status"], result["headers"].get("content-type"), result["body"], calls) != (
                    code, media, expected, expected_calls
                ):
                    failures += 1
                    print(f"FAIL {name}: unexpected baseline {node_result!r}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            html = "text/html; charset=utf-8"
            json_type = "application/json; charset=utf-8"
            audio_type = "audio/mpeg"
            check("OpenAI image requires an active key", IMAGE, {}, 400, "text/plain; charset=utf-8", "Bad Request")
            check("OpenAI speech requires an active key", VOICE, {}, 400, "text/plain; charset=utf-8", "Bad Request")

            for profile in profiles:
                (profile / "secrets.json").write_text(json.dumps({"api_key_openai": [
                    {"id": "inactive", "value": "synthetic-inactive", "label": "inactive", "active": False},
                    {"id": "active", "value": TOKEN, "label": "active", "active": True},
                ]}))

            image = {"created": 123, "data": [{"b64_json": "iVBORw0KGgo=", "revised_prompt": "月光"}]}
            replies[HOST, IMAGE] = (201, {}, image)
            params = {"prompt": "月光", "model": "fixture-model", "n": 1,
                      "response_format": "b64_json", "provider_option": {"transparent": True}}
            check("OpenAI image forwards its full JSON request", IMAGE, params, 200, json_type, image, params)
            check("OpenAI image defaults to an empty object", IMAGE, NO_BODY, 200, json_type, image, {})
            check("OpenAI image preserves a JSON array", IMAGE, [params], 200, json_type, image, [params])
            replies[HOST, IMAGE] = (200, {"Content-Type": "text/plain"}, b'\xef\xbb\xbf["fixture response"]')
            check("OpenAI image parses JSON with a UTF-8 BOM", IMAGE, params, 200, json_type, ["fixture response"], params)
            replies[HOST, IMAGE] = (200, {"Content-Type": "application/json"}, b"{")
            check("OpenAI image reports invalid upstream JSON", IMAGE, {}, 500, html, "Internal server error", {})
            replies[HOST, IMAGE] = (429, {"Content-Type": "application/json"}, b'{"error":"capacity"}')
            check("OpenAI image forwards rejected upstream text", IMAGE, {}, 500, html, '{"error":"capacity"}', {})

            audio = b"\xff\xfb\x10\x00fixture-audio"
            defaults = {"voice": "alloy", "speed": 1, "model": "tts-1", "response_format": "mp3"}
            replies[HOST, VOICE] = (201, {"Content-Type": "application/octet-stream"}, audio)
            check("OpenAI speech returns the exact MP3 bytes", VOICE, {"text": "你好"}, 200, audio_type,
                  audio, defaults | {"input": "你好"})
            check("OpenAI speech omits absent input", VOICE, NO_BODY, 200, audio_type, audio, defaults)
            check("OpenAI speech applies nullish defaults", VOICE,
                  {"text": None, "voice": None, "speed": None, "model": None, "instructions": ""},
                  200, audio_type, audio, defaults | {"input": None})
            check("OpenAI speech preserves explicitly falsy settings", VOICE,
                  {"text": "", "voice": "", "speed": 0, "model": False, "instructions": False},
                  200, audio_type, audio, defaults | {"input": "", "voice": "", "speed": 0, "model": False})
            check("OpenAI speech forwards instructions and fixes the output format", VOICE,
                  {"text": "fixture", "voice": "nova", "speed": 1.25, "model": "voice-model",
                   "instructions": "轻声朗读", "response_format": "wav", "unused": "ignored"},
                  200, audio_type, audio, defaults | {"input": "fixture", "voice": "nova", "speed": 1.25,
                                                     "model": "voice-model", "instructions": "轻声朗读"})
            replies[HOST, VOICE] = (400, {"Content-Type": "text/plain"}, b"\xef\xbb\xbfbad voice \xff")
            check("OpenAI speech decodes rejected upstream text", VOICE, {}, 500, html, "bad voice \uFFFD", defaults)
    return count, failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--node-modules", type=Path, default=ROOT / "node_modules")
    parser.add_argument("--rust-binary", type=Path, default=ROOT / "rust/target/release/sillytavern-rebuild")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"})
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    with tempfile.TemporaryDirectory(prefix="st-openai-media-") as directory:
        temp = Path(directory).resolve()
        with reference(temp / "develop", revision, args.node_modules.resolve()) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node_data, rust_data = temp / "node-data", temp / "rust-data"
            node_args = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                         "--browserLaunchEnabled", "false"]
            with running("Node frontend", node_args, baseline, temp, env):
                bundles = list(node_data.glob("_webpack/*/output/lib.js"))
                if not bundles:
                    bundles = list(baseline.glob("dist/_webpack/*/output/lib.js"))
                bundle, = bundles
            rust_args = [args.rust_binary.resolve(), "--config-path", config,
                         "--data-root", rust_data, "--bundle", bundle]
            count, failures = compare_openai_media(node_args, rust_args, baseline, temp, env)
    print(f"{count - failures}/{count} OpenAI media checks passed")
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
