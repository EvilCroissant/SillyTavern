"""Compare Stable Horde image routes using a local HTTPS upstream."""

from contextlib import closing
from http.client import HTTPConnection
import json
import socket
import subprocess
import time
from urllib.request import Request


HOST = "aihorde.net"
API = "/api/v2"
ROUTE = "/api/horde/"


def compare_horde_images(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, difference, https_upstream_fixture, running, snapshot

    directory = temp / "horde-image-upstream"
    failures = 0
    count = 0
    with https_upstream_fixture(directory, (HOST,)) as (proxy, ca, _, replies, trace):
        proxy_env = {name: value for name, value in env.items()
                     if not name.lower().endswith("_proxy") and name != "NODE_OPTIONS"}
        proxy_env.update({"NODE_EXTRA_CA_CERTS": str(ca), "NODE_USE_ENV_PROXY": "1",
                          "HTTPS_PROXY": proxy, "NO_PROXY": "127.0.0.1"})
        node_env = proxy_env.copy()
        node_help = subprocess.run(["node", "--help"], capture_output=True, text=True, check=True).stdout
        if "--use-env-proxy" not in node_help:
            preload = directory / "proxy-native-fetch.cjs"
            preload.write_text(
                "const { pathToFileURL } = require('node:url');\n"
                "const path = require('node:path');\n"
                "const source = path.join(process.cwd(), 'node_modules/node-fetch/src/index.js');\n"
                "globalThis.fetch = (...args) => import(pathToFileURL(source).href).then(m => m.default(...args));\n"
            )
            node_env["NODE_OPTIONS"] = "--require=" + str(preload)
        commands = []
        profiles = []
        for name, args, root_flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            root = directory / name
            profile = root / "default-user"
            profile.mkdir(parents=True)
            command = args.copy()
            command[command.index(root_flag) + 1] = root
            command.extend(["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                            "--requestProxyBypass", "127.0.0.1"])
            profiles.append(profile)
            commands.append(command)

        with running("Node Horde images", commands[0], baseline, temp, node_env) as node:
            with running("Rust Horde images", commands[1], ROOT, temp, proxy_env) as rust:
                agent = f"SillyTavern:{json.loads((baseline / 'package.json').read_text())['version']}:Cohee#1207"

                def upstream(method, path, body=None, key=None):
                    headers = {"content-type": "application/json", "client-agent": agent}
                    if key is not None:
                        headers["apikey"] = key
                    return {"host": HOST, "path": API + path, "query": [], "method": method,
                            "headers": headers, "body": body}

                def check(name, endpoint, payload, code, expected, *outbound, close_task=None):
                    nonlocal count, failures
                    count += 1
                    records = []
                    for server in (node, rust):
                        start = len(trace)
                        response = snapshot(server.send("POST", ROUTE + endpoint, payload))
                        if close_task is not None:
                            wait_for_call(trace, start, "DELETE", f"/generate/status/{close_task}")
                        records.append((response, trace[start:]))
                    baseline_result, rust_result = records
                    if baseline_result != rust_result:
                        failures += 1
                        print(f"FAIL {name}: {difference(list(baseline_result), list(rust_result))}", flush=True)
                    elif (baseline_result[0]["status"], baseline_result[0]["body"], baseline_result[1]) != (
                        code, expected, list(outbound)
                    ):
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {baseline_result!r}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                samplers = [
                    "lcm", "k_lms", "k_heun", "k_euler_a", "k_euler", "k_dpm_2", "k_dpm_2_a", "DDIM",
                    "PLMS", "k_dpm_fast", "k_dpm_adaptive", "k_dpmpp_2s_a", "k_dpmpp_2m", "dpmsolver", "k_dpmpp_sde",
                ]
                check("Horde image sampler order", "sd-samplers", {}, 200, samplers)
                models = [{"name": "fixture-image", "count": 2}]
                replies[HOST, API + "/status/models"] = (200, {}, models)
                check("Horde image models", "sd-models", {}, 200, models, upstream("GET", "/status/models"))
                replies[HOST, API + "/status/models"] = (429, {}, {"message": "rate limited"})
                check("Horde image model upstream error", "sd-models", {}, 500, "Internal Server Error",
                      upstream("GET", "/status/models"))
                check("Horde image requires a prompt", "generate-image", {"prompt": ""}, 400, "Bad Request")
                check("Horde image sanitization rejects a non-string", "generate-image",
                      {"prompt": ["landscape"], "sanitize": True}, 500, "Internal Server Error")

                submission = HOST, API + "/generate/async"
                outbound = {"prompt": "landscape ### undefined", "params": {"karras": False, "n": 1},
                            "r2": False, "models": [None]}
                replies[submission] = (200, {}, {"message": "no workers"})
                check("Horde image missing task ID", "generate-image", {"prompt": "landscape"}, 400, "Bad Request",
                      upstream("POST", "/generate/async", outbound, "0000000000"))
                truncated = outbound | {"prompt": "a" * 4994 + "\ud83d ### "}
                check("Horde image truncates the prompt in UTF-16 units", "generate-image",
                      {"prompt": "a" * 4994 + "😀", "negative_prompt": ""}, 400, "Bad Request",
                      upstream("POST", "/generate/async", truncated, "0000000000"))
                replies[submission] = (429, {}, {"message": "rate limited"})
                check("Horde image submission error", "generate-image", {"prompt": "landscape"}, 500,
                      "Internal Server Error", upstream("POST", "/generate/async", outbound, "0000000000"))

                for profile in profiles:
                    (profile / "secrets.json").write_text(json.dumps({"api_key_horde": [
                        {"id": "synthetic", "label": "Horde fixture", "value": "synthetic-horde", "active": True},
                    ]}))
                replies[submission] = (202, {}, {"id": "fixture"})
                replies[HOST, API + "/generate/check/fixture"] = (200, {}, {"done": True, "faulted": True})
                replies[HOST, API + "/generate/status/fixture"] = lambda call: (
                    (200, {}, {"generations": [{"img": "fixture-data"}]}) if call["method"] == "GET"
                    else (200, {}, {"done": True})
                )
                finished = upstream("DELETE", "/generate/status/fixture")
                check("Horde submits and completes image generation", "generate-image",
                      {"prompt": "Girl and BOYS in a landscape", "negative_prompt": None, "sanitize": True,
                       "sampler": "k_euler", "enable_hr": False, "restore_faces": True, "scale": 8,
                       "steps": 15, "width": 512, "height": 768, "karras": "yes", "clip_skip": None,
                       "seed": 0, "nfsw": False, "model": "fixture-image"},
                      200, "fixture-data",
                      upstream("POST", "/generate/async", {
                          "prompt": "woman and men in a landscape ### null",
                          "params": {"sampler_name": "k_euler", "hires_fix": False, "use_gfpgan": True, "cfg_scale": 8,
                                     "steps": 15, "width": 512, "height": 768, "karras": True, "clip_skip": None,
                                     "seed": "0", "n": 1},
                          "r2": False, "nsfw": False, "models": ["fixture-image"],
                      }, "synthetic-horde"),
                      upstream("GET", "/generate/check/fixture"), upstream("GET", "/generate/status/fixture"),
                      finished, close_task="fixture")
                replies[HOST, API + "/generate/check/fixture"] = (200, {}, {"faulted": True})
                check("Horde reports a faulted generation", "generate-image", {"prompt": "landscape", "seed": -1},
                      500, "Internal Server Error", upstream("POST", "/generate/async", outbound, "synthetic-horde"),
                      upstream("GET", "/generate/check/fixture"), finished, close_task="fixture")
                replies[HOST, API + "/generate/check/fixture"] = (200, {}, {"done": True})
                replies[HOST, API + "/generate/status/fixture"] = (200, {}, {"generations": []})
                check("Horde rejects an empty generation array", "generate-image", {"prompt": "landscape"},
                      500, "Internal Server Error", upstream("POST", "/generate/async", outbound, "synthetic-horde"),
                      upstream("GET", "/generate/check/fixture"), upstream("GET", "/generate/status/fixture"),
                      finished, close_task="fixture")

                replies[submission] = (202, {}, {"id": "abort-fixture"})
                replies[HOST, API + "/generate/check/abort-fixture"] = (200, {}, {"done": False})
                replies[HOST, API + "/generate/status/abort-fixture"] = (200, {}, {"done": True})
                count += 1
                actual = []
                for server in (node, rust):
                    start = len(trace)
                    request = Request(server.url + ROUTE + "generate-image")
                    for handler in server.opener.handlers:
                        if hasattr(handler, "cookiejar"):
                            handler.cookiejar.add_cookie_header(request)
                    with socket.create_connection(("127.0.0.1", server.port), timeout=5) as client:
                        payload = b'{"prompt":"landscape"}'
                        client.sendall((
                            f"POST {ROUTE}generate-image HTTP/1.1\r\nHost: 127.0.0.1:{server.port}\r\n"
                            f"Cookie: {request.get_header('Cookie')}\r\n"
                            f"X-CSRF-Token: {server.csrf}\r\nContent-Type: application/json\r\n"
                            f"Content-Length: {len(payload)}\r\n\r\n"
                        ).encode() + payload)
                        if wait_for_call(trace, start, "GET", "/generate/check/abort-fixture") is None:
                            print("FAIL Horde cancellation test did not reach upstream polling", flush=True)
                    actual.append(wait_for_call(trace, start, "DELETE", "/generate/status/abort-fixture"))
                expected_delete = upstream("DELETE", "/generate/status/abort-fixture")
                if actual != [expected_delete, expected_delete]:
                    failures += 1
                    print(f"FAIL Horde cancels when the HTTP client disconnects: {actual!r}", flush=True)
                else:
                    print("PASS Horde cancels when the HTTP client disconnects", flush=True)

                count += 1
                expected = upstream("DELETE", "/generate/status/keep-alive-second")
                for task in ("keep-alive-first", "keep-alive-second"):
                    replies[HOST, API + f"/generate/check/{task}"] = (200, {}, {"faulted": True})
                    replies[HOST, API + f"/generate/status/{task}"] = (200, {}, {"done": True})
                observed = []
                for server in (node, rust):
                    start = len(trace)
                    request = Request(server.url + ROUTE + "generate-image")
                    for handler in server.opener.handlers:
                        if hasattr(handler, "cookiejar"):
                            handler.cookiejar.add_cookie_header(request)
                    headers = {"Cookie": request.get_header("Cookie"), "X-CSRF-Token": server.csrf,
                               "Content-Type": "application/json"}
                    with closing(HTTPConnection("127.0.0.1", server.port, timeout=10)) as client:
                        client.connect()
                        connection = client.sock
                        results = []
                        for task in ("keep-alive-first", "keep-alive-second"):
                            replies[submission] = (202, {}, {"id": task})
                            client.request("POST", ROUTE + "generate-image", b'{"prompt":"landscape"}', headers)
                            response = client.getresponse()
                            results.append((response.status, response.read(), client.sock is connection))
                        before_close = [call for call in trace[start:] if call["method"] == "DELETE"]
                    wait_for_call(trace, start, "DELETE", "/generate/status/keep-alive-second")
                    after_close = [call for call in trace[start:] if call["method"] == "DELETE"]
                    observed.append((results, before_close, after_close))
                expected_case = ([(500, b"Internal Server Error", True)] * 2, [], [expected])
                if observed != [expected_case, expected_case]:
                    failures += 1
                    print(f"FAIL Horde keeps only the last cancellation on a reused connection: {observed!r}", flush=True)
                else:
                    print("PASS Horde keeps only the last cancellation on a reused connection", flush=True)
    print(f"{count - failures}/{count} Horde image cases matched", flush=True)
    return bool(failures)


def wait_for_call(trace, start, method, path):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        for call in trace[start:]:
            if call["method"] == method and call["path"] == API + path:
                return call
        time.sleep(0.05)
    return None
