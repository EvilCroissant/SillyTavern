"""Compare OpenRouter and NanoGPT discovery and billing against the Node baseline."""

import json


OPENROUTER = "openrouter.ai"
NANO = "nano-gpt.com"
NO_PROVIDERS = {"supportsProviderSelection": False, "providers": []}


def compare_model_metadata(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, difference, https_upstream_fixture, running, snapshot

    directory = temp / "model-metadata-upstream"
    failures = 0
    count = 0
    with https_upstream_fixture(directory, (OPENROUTER, NANO)) as (proxy, ca, _, replies, trace):
        proxy_env = {name: value for name, value in env.items()
                     if not name.lower().endswith("_proxy") and name != "NODE_EXTRA_CA_CERTS"}
        proxy_env.update({"NODE_EXTRA_CA_CERTS": str(ca), "HTTPS_PROXY": proxy, "NO_PROXY": "127.0.0.1"})
        proxy_args = ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                      "--requestProxyBypass", "127.0.0.1"]

        def instance(name, args, cwd, data_flag):
            root = directory / name
            profile = root / "default-user"
            profile.mkdir(parents=True)
            command = args.copy()
            command[command.index(data_flag) + 1] = root
            return running(name, command + proxy_args, cwd, temp, proxy_env), profile

        node_run, node_profile = instance("Node model metadata", node_args, baseline, "--dataRoot")
        rust_run, rust_profile = instance("Rust model metadata", rust_args, ROOT, "--data-root")

        with node_run as node, rust_run as rust:
            def upstream(host, path, *, query=(), method="GET", accept=True, token=None, json_content=False):
                headers = {"accept": "application/json"} if accept else {}
                if token:
                    headers["authorization"] = f"Bearer {token}"
                if json_content:
                    headers["content-type"] = "application/json"
                return {"host": host, "path": path, "query": list(query), "method": method,
                        "headers": headers, "body": None}

            def check(name, endpoint, payload, code, expected, *outbound):
                nonlocal count, failures
                count += 1
                records = []
                for server in (node, rust):
                    start = len(trace)
                    response = snapshot(server.send("POST", endpoint, payload))
                    calls = sorted(trace[start:], key=lambda call: call["path"])
                    records.append((response, calls))
                reference, actual = records
                if reference != actual:
                    failures += 1
                    print(f"FAIL {name}: {difference(list(reference), list(actual))}", flush=True)
                elif (reference[0]["status"], reference[0]["body"], reference[1]) != (
                    code, expected, sorted(outbound, key=lambda call: call["path"])
                ):
                    failures += 1
                    print(f"FAIL {name}: unexpected baseline {reference!r}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            def reply(host, path, body, code=200):
                replies[host, path] = (code, {}, body)

            def model(model_id, name, inputs, outputs):
                return {"id": model_id, "name": name, "architecture": {
                    "input_modalities": inputs, "output_modalities": outputs,
                }}

            openrouter_models = "/api/v1/models"
            router_catalog = [
                model("org/demo:free", "Free", ["image", "text"], ["text"]),
                model("ORG/demo", "Demo", ["image", "text"], ["text"]),
                model("org/demo", "Demo", ["image", "text"], ["text"]),
                model("org/demo-base", "Base", ["image", "text"], ["text"]),
                model("org/wrong", "Wrong modality", ["text"], ["text"]),
                model("org/embed-b", "Embedding B", ["text"], ["embeddings"]),
                model("org/embed-a", "Embedding A", ["text"], ["embeddings"]),
                model("org/illustrate", "", ["text"], ["image"]),
                model("org/edit", "Edit", ["image"], ["image"]),
                model("org/invalid", "", "text", ["image"]),
                None,
            ]
            reply(OPENROUTER, openrouter_models, {"data": router_catalog})
            for name, kind, output, expected in (
                ("vision", "multimodal", "text", ["org/demo", "ORG/demo", "org/demo-base", "org/demo:free"]),
                ("embedding", "embedding", "embeddings", [
                    {"id": "org/embed-a", "name": "Embedding A"}, {"id": "org/embed-b", "name": "Embedding B"},
                ]),
                ("image", "image", "image", [{"value": "org/illustrate", "text": "org/illustrate"}]),
            ):
                check(f"OpenRouter {name} model filtering and sorting", f"/api/openrouter/models/{kind}", {},
                      200, expected, upstream(OPENROUTER, openrouter_models, query=(("output_modalities", output),)))

            vision = "/api/openrouter/models/multimodal"
            out = upstream(OPENROUTER, openrouter_models, query=(("output_modalities", "text"),))
            reply(OPENROUTER, openrouter_models, {"data": {}}, 200)
            check("OpenRouter invalid catalog structure", vision, {}, 200, [], out)
            reply(OPENROUTER, openrouter_models, {"error": "unavailable"}, 429)
            check("OpenRouter catalog upstream error", vision, {}, 200, [], out)
            reply(OPENROUTER, openrouter_models, b"{")
            check("OpenRouter catalog invalid JSON", vision, {}, 500, "Internal Server Error", out)

            providers = "/api/openrouter/models/providers"
            router_providers = "/api/v1/models/org/demo:free/endpoints"
            reply(OPENROUTER, router_providers, {"data": {"endpoints": [
                {"provider_name": "Alpha"}, {}, {"provider_name": "Alpha"}, {"provider_name": "Beta"},
            ]}})
            check("OpenRouter provider order and duplicate names", providers, {"model": "org/demo:free"},
                  200, ["Alpha", None, "Alpha", "Beta"], upstream(OPENROUTER, router_providers))
            reply(OPENROUTER, router_providers, {}, 404)
            check("OpenRouter provider upstream error", providers, {"model": "org/demo:free"},
                  200, [], upstream(OPENROUTER, router_providers))

            nano_providers = "/api/nanogpt/models/providers"
            nano_model = "/api/models/org%2Fdemo%3Avision%20%E9%9B%AA/providers"
            check("NanoGPT provider model is required", nano_providers, {}, 400, NO_PROVIDERS)
            reply(NANO, nano_model, {"supportsProviderSelection": "yes", "providers": [
                {"provider": "A"}, {"provider": "B", "available": False}, {"provider": ""},
                {"provider": "C", "available": 0}, {}, {"provider": "A"},
            ]})
            check("NanoGPT encodes model IDs and filters providers", nano_providers, {"model": "org/demo:vision 雪"},
                  200, {"supportsProviderSelection": True, "providers": ["A", "C", "A"]}, upstream(NANO, nano_model))
            reply(NANO, nano_model, {}, 404)
            check("NanoGPT provider upstream error", nano_providers, {"model": "org/demo:vision 雪"},
                  200, NO_PROVIDERS, upstream(NANO, nano_model))

            nano_catalog = "/api/v1/models"
            nano_vision = "/api/backends/chat-completions/multimodal-models/nanogpt"
            reply(NANO, nano_catalog, {"data": [
                {"id": "text", "capabilities": {"vision": False}},
                {"id": "image-a", "capabilities": {"vision": True}},
                {"id": "image-b", "capabilities": {"vision": "yes"}},
                {"capabilities": {"vision": True}},
                None,
            ]})
            check("NanoGPT multimodal capability", nano_vision, {}, 200, ["image-a", "image-b", None],
                  upstream(NANO, nano_catalog, query=(("detailed", "true"),), accept=False))

            credits = "/api/openrouter/credits"
            nano_credits = "/api/nanogpt/credits"
            embeddings = "/api/openai/nanogpt/models/embedding"
            images = "/api/sd/nanogpt/models"
            for path in (credits, nano_credits, embeddings, images):
                check(f"Model metadata requires a key for {path}", path, {}, 400, "Bad Request")
            for profile in (node_profile, rust_profile):
                (profile / "secrets.json").write_text(json.dumps({
                    f"api_key_{provider}": [{"id": "test", "label": "Fixture", "value": f"test-{provider}", "active": True}]
                    for provider in ("openrouter", "nanogpt")
                }))

            router_balance = "/api/v1/credits"
            out = upstream(OPENROUTER, router_balance, token="test-openrouter")
            reply(OPENROUTER, router_balance, {"data": {"total_credits": "20.50", "total_usage": 4.25}})
            check("OpenRouter credits preserve upstream types", credits, {}, 200,
                  {"remaining": 16.25, "total_credits": "20.50", "total_usage": 4.25}, out)
            reply(OPENROUTER, router_balance, {"data": {"total_usage": None}})
            check("OpenRouter missing credits default to zero", credits, {}, 200,
                  {"remaining": 0, "total_credits": 0, "total_usage": 0}, out)
            reply(OPENROUTER, router_balance, {}, 401)
            check("OpenRouter credits upstream error", credits, {}, 500, "Internal Server Error", out)

            balance, usage = "/api/check-balance", "/api/subscription/v1/usage"
            out = (upstream(NANO, balance, method="POST"), upstream(NANO, usage))
            reply(NANO, balance, {"usd_balance": "2.75", "nano_balance": "invalid"})
            reply(NANO, usage, {"active": True, "state": "paid", "allowOverage": 1,
                                "period": {"currentPeriodEnd": "2027-01-01"},
                                "limits": {"weeklyInputTokens": "100", "dailyImages": None},
                                "weeklyInputTokens": {"used": "10", "remaining": 90, "percentUsed": "10", "resetAt": "12"},
                                "dailyInputTokens": [], "dailyImages": "invalid"})
            check("NanoGPT normalizes billing and subscription usage", nano_credits, {}, 200, {
                "usd_balance": 2.75, "nano_balance": 0, "subscription": {
                    "active": True, "state": "paid", "allowOverage": True, "period": {"currentPeriodEnd": "2027-01-01"},
                    "limits": {"weeklyInputTokens": 100, "dailyInputTokens": 0, "dailyImages": 0},
                    "weekly_tokens": {"used": 10, "remaining": 90, "percentUsed": 10, "resetAt": 12},
                    "daily_tokens": {"used": 0, "remaining": 0, "percentUsed": 0, "resetAt": 0}, "daily_images": None,
                },
            }, *out)
            reply(NANO, usage, {}, 503)
            check("NanoGPT returns balance when subscription service fails", nano_credits, {}, 200,
                  {"usd_balance": 2.75, "nano_balance": 0, "subscription": None}, *out)
            reply(NANO, balance, {}, 503)
            check("NanoGPT balance upstream error", nano_credits, {}, 500, "Internal Server Error", *out)

            upstream_embeddings = "/api/v1/embedding-models"
            out = upstream(NANO, upstream_embeddings, accept=False, token="test-nanogpt")
            embedding_list = [{"id": "embed-small", "name": "Embedding", "dimensions": 1024}]
            reply(NANO, upstream_embeddings, {"data": embedding_list})
            check("NanoGPT embedding list preserves records", embeddings, {}, 200, embedding_list, out)
            reply(NANO, upstream_embeddings, b"embedding service offline", 503)
            check("NanoGPT embedding forwards upstream error text", embeddings, {}, 500, "embedding service offline", out)

            upstream_images = "/api/models"
            out = upstream(NANO, upstream_images, accept=False, json_content=True)
            reply(NANO, upstream_images, {"models": {"image": {
                "b": {"model": "detail-b", "name": "Detail B"},
                "2": {"model": "detail-2"},
                "1": {"model": "detail-1", "name": "Detail 1"},
            }}})
            check("NanoGPT image models follow Object.values order", images, {}, 200, [
                {"value": "detail-1", "text": "Detail 1"}, {"value": "detail-2"},
                {"value": "detail-b", "text": "Detail B"},
            ], out)
            reply(NANO, upstream_images, {"models": {"image": "invalid"}})
            check("NanoGPT rejects an invalid image catalog", images, {}, 500, "Internal Server Error", out)
    return failures, count
