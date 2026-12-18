"""Compare OpenAI-compatible cloud voices and model discovery routes."""

import argparse
import json
import os
from pathlib import Path
import shutil
import tempfile


ELECTRONHUB = "api.electronhub.ai"
CHUTES = "api.chutes.ai"
KOKORO = "chutes-kokoro.chutes.ai"
SILICONFLOW = "api.siliconflow.com"
SILICONFLOW_CN = "api.siliconflow.cn"
WORKERS = "api.cloudflare.com"
HOSTS = (ELECTRONHUB, CHUTES, KOKORO, SILICONFLOW, SILICONFLOW_CN, WORKERS)

ELECTRONHUB_VOICE = "/api/openai/electronhub/generate-voice"
ELECTRONHUB_MODELS = "/api/openai/electronhub/models"
CHUTES_VOICE = "/api/openai/chutes/generate-voice"
CHUTES_MODELS = "/api/openai/chutes/models/embedding"
SILICONFLOW_MODELS = "/api/openai/siliconflow/models/embedding"
WORKERS_MODELS = "/api/openai/workers-ai/models/embedding"
SECRETS = {
    ELECTRONHUB: "api_key_electronhub",
    CHUTES: "api_key_chutes",
    KOKORO: "api_key_chutes",
    SILICONFLOW: "api_key_siliconflow",
    SILICONFLOW_CN: "api_key_siliconflow",
    WORKERS: "api_key_workers_ai",
}


def outbound(host, path, body=None, query=()):
    headers = {"authorization": f"Bearer fixture-{SECRETS[host]}"}
    if body is not None:
        headers["content-type"] = "application/json"
    return {
        "host": host, "path": path, "query": list(query), "headers": headers, "body": body,
        "method": "GET" if body is None else "POST",
    }


def compare_cloud_discovery(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, difference, https_upstream_fixture, running, snapshot

    directory = temp / "cloud-discovery-upstream"
    env = {name: value for name, value in env.items()
           if not name.lower().endswith("_proxy") and name != "NODE_EXTRA_CA_CERTS"}
    count = failures = 0
    with https_upstream_fixture(directory, HOSTS) as (proxy, ca, _, replies, trace):
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        commands = []
        profiles = []
        for name, args, flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            profile = directory / name / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            args = args.copy()
            args[args.index(flag) + 1] = profile.parent
            commands.append(args + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                    "--requestProxyBypass", "127.0.0.1"])
        with (running("Node cloud discovery", commands[0], baseline, temp, env) as node,
              running("Rust cloud discovery", commands[1], ROOT, temp, env) as rust):
            def check(name, route, body, code, expected, *calls, media=None):
                nonlocal count, failures
                count += 1
                observed = []
                for server in (node, rust):
                    trace.clear()
                    raw = server.send("POST", route, body)
                    response = snapshot(raw)
                    if isinstance(expected, bytes):
                        response["body"] = raw[2]
                    observed.append((response, trace.copy()))
                response, request_trace = observed[0]
                expectation = response["status"], response["body"], request_trace
                if (observed[0] != observed[1] or expectation != (code, expected, list(calls))
                        or media is not None and response["headers"].get("content-type") != media):
                    failures += 1
                    detail = difference(*observed) if observed[0] != observed[1] else observed[0]
                    print(f"FAIL {name}: {detail}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            for route in (ELECTRONHUB_VOICE, ELECTRONHUB_MODELS, CHUTES_VOICE, CHUTES_MODELS,
                          SILICONFLOW_MODELS, WORKERS_MODELS):
                check(f"{route} requires a key", route, {}, 400, "Bad Request")

            credentials = {key: [
                {"id": "old", "label": "Inactive", "value": "other-key", "active": False},
                {"id": "active", "label": "Fixture", "value": f"fixture-{key}", "active": True},
            ] for key in set(SECRETS.values())}
            for profile in profiles:
                (profile / "secrets.json").write_text(json.dumps(credentials))

            sample = b"\xff\xfb\x00voice"
            speech_path = "/v1/audio/speech"
            replies[ELECTRONHUB, speech_path] = (201, {"Content-Type": "audio/ogg"}, sample)
            check("ElectronHub forwards its audio bytes and content type", ELECTRONHUB_VOICE,
                  {"input": "你好", "voice": None, "speed": None, "temperature": None,
                   "model": "", "response_format": "wav", "cfg_scale": "0.5", "cfg_filter_top_k": 0,
                   "emotional_style": False, "instructions": "", "vendor": {"nullable": None}},
                  200, sample, outbound(ELECTRONHUB, speech_path, {
                      "input": "你好", "voice": None, "speed": 1, "model": "tts-1", "response_format": "mp3",
                      "cfg_scale": "0.5", "cfg_filter_top_k": 0, "emotional_style": False,
                      "instructions": "", "vendor": {"nullable": None},
                  }), media="audio/ogg")
            replies[ELECTRONHUB, speech_path] = (200, {}, sample)
            check("ElectronHub preserves explicit zero settings", ELECTRONHUB_VOICE,
                  {"speed": 0, "temperature": 0, "model": "tts-hd", "speech_rate": 1.5},
                  200, sample, outbound(ELECTRONHUB, speech_path, {
                      "speed": 0, "temperature": 0, "model": "tts-hd", "response_format": "mp3", "speech_rate": 1.5,
                  }), media="audio/mpeg")
            replies[ELECTRONHUB, speech_path] = (429, {}, b"\xef\xbb\xbfprovider rejected the request")
            check("ElectronHub preserves provider failure text", ELECTRONHUB_VOICE, {}, 500,
                  "provider rejected the request",
                  outbound(ELECTRONHUB, speech_path, {"speed": 1, "model": "tts-1", "response_format": "mp3"}))

            model_path = "/v1/models"
            electron_models = outbound(ELECTRONHUB, model_path)
            models = [{"id": "tts-hd", "provider": None}, {"label": "without id"}]
            replies[ELECTRONHUB, model_path] = (200, {}, {"data": models, "unused": True})
            check("ElectronHub returns exactly the upstream model array", ELECTRONHUB_MODELS,
                  {}, 200, models, electron_models)
            replies[ELECTRONHUB, model_path] = (200, {}, {"data": None})
            check("ElectronHub returns an empty array for an absent model array", ELECTRONHUB_MODELS,
                  {}, 200, [], electron_models)
            replies[ELECTRONHUB, model_path] = (200, {}, b"bad JSON")
            check("ElectronHub handles invalid upstream JSON", ELECTRONHUB_MODELS,
                  {}, 500, "Internal server error", electron_models)

            replies[KOKORO, "/speak"] = (200, {}, sample)
            check("Chutes translates input to text and applies falsy defaults", CHUTES_VOICE,
                  {"input": None, "voice": "", "speed": 0, "model": "ignored"}, 200, sample,
                  outbound(KOKORO, "/speak", {"text": None, "voice": "af_heart", "speed": 1}), media="audio/mpeg")
            replies[KOKORO, "/speak"] = (200, {"Content-Type": "audio/wav"}, sample)
            check("Chutes forwards the selected voice and upstream media type", CHUTES_VOICE,
                  {"voice": "af_bella", "speed": 1.4}, 200, sample,
                  outbound(KOKORO, "/speak", {"voice": "af_bella", "speed": 1.4}), media="audio/wav")
            replies[KOKORO, "/speak"] = (503, {}, b"offline")
            check("Chutes preserves upstream speech failure text", CHUTES_VOICE, {}, 500, "offline",
                  outbound(KOKORO, "/speak", {"voice": "af_heart", "speed": 1}))

            chutes_path = "/chutes/"
            chutes_models = outbound(CHUTES, chutes_path, query=(
                ("template", "embedding"), ("include_public", "true"), ("limit", "999"),
            ))
            replies[CHUTES, chutes_path] = (200, {}, {"items": models})
            check("Chutes discovers only embedding models", CHUTES_MODELS, {}, 200, models, chutes_models)
            replies[CHUTES, chutes_path] = (200, {}, {"items": {}})
            check("Chutes rejects a malformed embedding list", CHUTES_MODELS,
                  {}, 500, "Internal Server Error", chutes_models)
            replies[CHUTES, chutes_path] = (401, {}, b"denied")
            check("Chutes preserves upstream embedding failure text", CHUTES_MODELS,
                  {}, 500, "denied", chutes_models)

            silicon_query = (("type", "text"), ("sub_type", "embedding"))
            for host, body in ((SILICONFLOW, {"siliconflow_endpoint": "CN"}),
                               (SILICONFLOW_CN, {"siliconflow_endpoint": "cn"})):
                replies[host, model_path] = (200, {}, {"data": models})
                check(f"SiliconFlow chooses {host}", SILICONFLOW_MODELS, body, 200, models,
                      outbound(host, model_path, query=silicon_query))
            replies[SILICONFLOW, model_path] = (200, {}, {"data": "wrong"})
            check("SiliconFlow rejects a malformed embedding list", SILICONFLOW_MODELS,
                  {}, 500, "Internal Server Error", outbound(SILICONFLOW, model_path, query=silicon_query))

            for account in ("\ufeff \u00a0", 0, False, None, []):
                check(f"Workers AI rejects missing account ID {account!r}", WORKERS_MODELS,
                      {"workers_ai_account_id": account}, 400, "Bad Request")
            account = {"workers_ai_account_id": "\ufeff acct/测试? \u00a0"}
            workers_path = "/client/v4/accounts/acct%2F%E6%B5%8B%E8%AF%95%3F/ai/models/search"
            workers_models = outbound(WORKERS, workers_path, query=(("task", "Text Embeddings"), ("per_page", "100")))
            replies[WORKERS, workers_path] = (200, {}, {"result": [
                {"id": "old", "name": "@cf/model", "meta": None}, {"id": "discarded"},
                {"name": None}, [True, None], "A", 42,
            ]})
            check("Workers AI trims and encodes the account and maps names to IDs", WORKERS_MODELS, account, 200, [
                {"id": "@cf/model", "name": "@cf/model", "meta": None}, {},
                {"name": None, "id": None}, {"0": True, "1": None}, {"0": "A"}, {},
            ], workers_models)
            replies[WORKERS, workers_path] = (200, {}, {"result": ['猫😃"\n']})
            check("Workers AI spreads strings into UTF-16 code units", WORKERS_MODELS, account, 200, [
                {"0": "猫", "1": "\ud83d", "2": "\ude03", "3": '"', "4": "\n"},
            ], workers_models)
            replies[WORKERS, workers_path] = (200, {}, {"result": [None]})
            check("Workers AI rejects a null upstream model", WORKERS_MODELS, account, 500,
                  "Internal Server Error", workers_models)
            replies[WORKERS, workers_path] = (200, {}, b'{"result":[')
            check("Workers AI rejects malformed upstream JSON", WORKERS_MODELS, account, 500,
                  "Internal Server Error", workers_models)
            replies[WORKERS, workers_path] = (400, {}, b"bad account")
            check("Workers AI preserves upstream embedding failure text", WORKERS_MODELS, account, 500,
                  "bad account", workers_models)

    print(f"{count - failures}/{count} cloud discovery cases matched", flush=True)
    return bool(failures)


def main():
    from parity import ROOT, git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--node-modules", type=Path)
    parser.add_argument("--rust-binary", type=Path, default=ROOT / "rust/target/release/sillytavern-rebuild")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"})
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    with tempfile.TemporaryDirectory(prefix="st-cloud-discovery-") as directory:
        temp = Path(directory).resolve()
        dependencies = args.node_modules.resolve() if args.node_modules else None
        with reference(temp / "develop", revision, dependencies) as baseline:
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
            rust = [args.rust_binary.resolve(), "--config-path", config, "--data-root", temp / "rust",
                    "--bundle", bundle]
            return compare_cloud_discovery(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
