"""Compare provider vision model discovery using local HTTPS upstreams."""

import argparse
import json
import os
from pathlib import Path
import shutil
import tempfile


ROUTE = "/api/backends/chat-completions/multimodal-models/"
ACCOUNT_ID = "\ufeff 设备/one + 2? \u00a0"
WORKERS_REQUEST = {"workers_ai_account_id": ACCOUNT_ID}
UNKNOWN_ERROR = "Internal Server Error"
GROK = "grok-4-0709"
FEATURE = "openai/chat-completion.vision"
PROVIDERS = {
    "aimlapi": ("api.aimlapi.com", "/v1/models", None),
    "chutes": ("llm.chutes.ai", "/v1/models", "api_key_chutes"),
    "electronhub": ("api.electronhub.ai", "/v1/models", None),
    "mistral": ("api.mistral.ai", "/v1/models", "api_key_mistralai"),
    "moonshot": ("api.moonshot.ai", "/v1/models", "api_key_moonshot"),
    "pollinations": ("gen.pollinations.ai", "/models", None),
    "workers_ai": (
        "api.cloudflare.com",
        "/client/v4/accounts/%E8%AE%BE%E5%A4%87%2Fone%20%2B%202%3F/ai/models/search",
        "api_key_workers_ai",
    ),
    "xai": ("api.x.ai", "/v1/language-models", "api_key_xai"),
}
WORKERS_QUERY = [("task", "Text Generation"), ("per_page", "1000")]


def compare_multimodal_models(node_args, rust_args, baseline, temp, env):
    from parity import NO_BODY, ROOT, difference, https_upstream_fixture, running, snapshot

    directory = temp / "multimodal-upstreams"
    failures = count = 0
    hosts = tuple(host for host, _, _ in PROVIDERS.values())
    with https_upstream_fixture(directory, hosts) as (proxy, ca, _, replies, trace):
        proxy_env = {key: value for key, value in env.items()
                     if not key.lower().endswith("_proxy") and key != "NODE_EXTRA_CA_CERTS"}
        proxy_env.update({"NODE_EXTRA_CA_CERTS": str(ca), "HTTPS_PROXY": proxy, "NO_PROXY": "127.0.0.1"})
        commands = []
        profile_dirs = []
        for args, flag, name in ((node_args, "--dataRoot", "node"), (rust_args, "--data-root", "rust")):
            profile = directory / name / "default-user"
            profile.mkdir(parents=True)
            profile_dirs.append(profile)
            args = args.copy()
            args[args.index(flag) + 1] = profile.parent
            commands.append(args + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                    "--requestProxyBypass", "127.0.0.1"])

        with running("Node multimodal models", commands[0], baseline, temp, proxy_env) as node, \
                running("Rust multimodal models", commands[1], ROOT, temp, proxy_env) as rust:
            def upstream(provider, path=None):
                host, configured_path, key = PROVIDERS[provider]
                headers = {"authorization": f"Bearer fixture-{provider}"} if key else {}
                return {"host": host, "path": path or configured_path,
                        "query": WORKERS_QUERY if provider == "workers_ai" else [], "method": "GET",
                        "headers": headers, "body": None}

            def arrange(provider, payload, code=200, path=None):
                host, configured_path, _ = PROVIDERS[provider]
                replies[host, path or configured_path] = (code, {}, payload)

            def check(name, provider, result, *, code=200, request=None, calls=()):
                nonlocal count, failures
                count += 1
                if request is None:
                    request = WORKERS_REQUEST if provider == "workers_ai" else {}
                observed = []
                for server in (node, rust):
                    start = len(trace)
                    reply = snapshot(server.send("POST", ROUTE + provider, request))
                    observed.append((reply, trace[start:]))
                expected = (code, result, list(calls))
                reference, actual = observed
                if reference != actual:
                    failures += 1
                    print(f"FAIL {name}: {difference(list(reference), list(actual))}", flush=True)
                elif (reference[0]["status"], reference[0]["body"], reference[1]) != expected:
                    failures += 1
                    print(f"FAIL {name}: unexpected baseline {reference!r}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            for provider, (_, _, key) in PROVIDERS.items():
                if key:
                    check(f"{provider} returns an empty list without a credential", provider, [])
            entries = {
                key: [{"id": "inactive", "label": "inactive", "value": "inactive", "active": False},
                      {"id": "active", "label": "fixture", "value": f"fixture-{provider}", "active": True}]
                for provider, (_, _, key) in PROVIDERS.items() if key
            }
            for provider in ("aimlapi", "electronhub", "pollinations"):
                entries[f"api_key_{provider}"] = [
                    {"id": "public", "label": "public", "value": "must-not-be-forwarded", "active": True},
                ]
            for profile in profile_dirs:
                (profile / "secrets.json").write_text(json.dumps(entries))

            cases = {
                "aimlapi": ({"data": [None, {"features": None}, {"features": ["text"]},
                                      {"id": "same", "features": [FEATURE]},
                                      {"id": "string", "features": f"extra {FEATURE}"},
                                      {"id": "same", "features": [FEATURE]}, {"features": [FEATURE]}]},
                            ["same", "string", "same", None]),
                "chutes": ({"data": [{}, {"id": "text", "input_modalities": ["text"]},
                                     {"id": "image", "input_modalities": ["text", "image"]},
                                     {"input_modalities": "text,image"}]},
                           ["image", None]),
                "electronhub": ({"data": [{"metadata": {"vision": False}}, {"id": "a", "metadata": {"vision": True}},
                                          {"id": "b", "metadata": {"vision": "yes"}}, {"metadata": {"vision": []}}]},
                                ["a", "b", None]),
                "mistral": ({"data": [{"capabilities": {"vision": 0}}, {"id": "a", "capabilities": {"vision": True}},
                                      {"id": "b", "capabilities": {"vision": "false"}},
                                      {"capabilities": {"vision": {}}}]}, ["a", "b", None]),
                "moonshot": ({"data": [{"supports_image_in": False}, {"id": "a", "supports_image_in": True},
                                       {"id": "b", "supports_image_in": 1}, {"supports_image_in": []}]},
                             ["a", "b", None]),
                "pollinations": ([None, {"name": "text", "input_modalities": ["text"]},
                                  {"name": "skip", "input_modalities": "image"},
                                  {"name": "image", "input_modalities": ["image"]},
                                  {"input_modalities": ["image"]}], ["image", None]),
                "workers_ai": ({"result": [{"name": "text", "properties": []},
                                           {"name": "bool", "properties": [{"property_id": "vision", "value": True}]},
                                           {"properties": [{"property_id": "vision", "value": "true"}]},
                                           {"name": "image", "properties": [
                                               {"property_id": "unrelated", "value": "true"},
                                               {"property_id": "vision", "value": "true"}, None,
                                           ]}]}, [None, "image"]),
                "xai": ({"models": [{}, {"id": GROK, "input_modalities": ["text"]},
                                    {"id": "vision", "input_modalities": ["image"]},
                                    {"input_modalities": ["image"]}]}, ["vision", None, GROK]),
            }
            non_array_is_empty = {"aimlapi", "pollinations", "workers_ai"}
            for provider, (payload, expected) in cases.items():
                sent = (upstream(provider),)
                arrange(provider, payload)
                check(f"{provider} selects image input models in upstream order", provider, expected, calls=sent)
                arrange(provider, {"error": "rate limited"}, 429)
                check(f"{provider} upstream rejection returns an empty list", provider, [], calls=sent)
                arrange(provider, b"{")
                check(f"{provider} malformed JSON returns 500", provider, UNKNOWN_ERROR, code=500, calls=sent)
                arrange(provider, {"data": {}, "result": {}, "models": {}})
                if provider in non_array_is_empty:
                    check(f"{provider} ignores a catalog without an array", provider, [], calls=sent)
                else:
                    check(f"{provider} rejects a catalog without an array", provider, UNKNOWN_ERROR,
                          code=500, calls=sent)

            arrange("aimlapi", b'\xef\xbb\xbf{"data":[]}')
            check("AIMLAPI decodes a response with a UTF-8 BOM", "aimlapi", [], calls=(upstream("aimlapi"),))
            for provider, payload in (
                ("aimlapi", {"data": [{"features": {}}]}),
                ("chutes", {"data": [{"input_modalities": False}]}),
                ("electronhub", {"data": [None]}),
                ("mistral", {"data": [None]}),
                ("moonshot", {"data": [None]}),
                ("workers_ai", {"result": [{"properties": [None]}]}),
                ("xai", {"models": [{"input_modalities": 0}]}),
            ):
                arrange(provider, payload)
                check(f"{provider} rejects an invalid model entry", provider, UNKNOWN_ERROR,
                      code=500, calls=(upstream(provider),))
            arrange("xai", {"models": [{"id": GROK, "input_modalities": ["image"]}]})
            check("xAI preserves the reported Grok model without appending it twice", "xai", [GROK],
                  calls=(upstream("xai"),))
            for account in (" \u00a0 ", 0, False, None, []):
                check(f"Workers AI ignores an empty account {account!r}", "workers_ai", [],
                      request={"workers_ai_account_id": account})
            check("Workers AI ignores a body without an account", "workers_ai", [], request={})
            check("Workers AI ignores an empty POST", "workers_ai", [], request=NO_BODY)
            path = "/client/v4/accounts/42/ai/models/search"
            arrange("workers_ai", {"result": []}, path=path)
            check("Workers AI coerces a numeric account ID", "workers_ai", [],
                  request={"workers_ai_account_id": 42}, calls=(upstream("workers_ai", path),))
    print(f"{count - failures}/{count} multimodal model discovery cases matched", flush=True)
    return bool(failures)


def main():
    from parity import ROOT, git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="develop", help="Node baseline Git revision")
    parser.add_argument("--node-modules", type=Path, help="Existing baseline Node dependencies")
    parser.add_argument("--rust-bin", type=Path, default=ROOT / "rust/target/debug/sillytavern-rebuild")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"})
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    with tempfile.TemporaryDirectory(prefix="st-multimodal-models-") as path:
        temp = Path(path).resolve()
        dependencies = args.node_modules.resolve() if args.node_modules else None
        with reference(temp / "develop", revision, dependencies) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            data = temp / "node-data"
            node = ["node", "server.js", "--configPath", config, "--dataRoot", data,
                    "--browserLaunchEnabled", "false"]
            with running("Node frontend", node, baseline, temp, env):
                bundles = list(data.glob("_webpack/*/output/lib.js"))
                if not bundles:
                    bundles = list(baseline.glob("dist/_webpack/*/output/lib.js"))
                bundle, = bundles
            rust = [args.rust_bin.resolve(), "--config-path", config, "--data-root", temp / "rust-data",
                    "--bundle", bundle]
            return compare_multimodal_models(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
