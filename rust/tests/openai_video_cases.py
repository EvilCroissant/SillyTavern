"""Compare OpenAI video generation with a local HTTPS upstream."""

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


HOST = "api.openai.com"
ROUTE = "/api/openai/generate-video"
VIDEOS = "/v1/videos"
KEY = "synthetic-openai-video"


def upstream(method, path, body=None):
    headers = {"authorization": f"Bearer {KEY}"}
    if method == "POST":
        headers["content-type"] = "application/json"
    return {"host": HOST, "path": path, "query": [], "method": method,
            "headers": headers, "body": body}


def wait_for_call(trace, start, method, path):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if any(call["path"] == path and call["method"] == method for call in trace[start:]):
            return
        time.sleep(0.02)
    raise AssertionError(f"Upstream did not receive {method} {path}")


def disconnect_during_poll_delay(server, trace):
    start = len(trace)
    request = Request(server.url + ROUTE)
    for handler in server.opener.handlers:
        if hasattr(handler, "cookiejar"):
            handler.cookiejar.add_cookie_header(request)
    headers = dict(request.header_items()) | {
        "Content-Type": "application/json",
        "X-CSRF-Token": server.csrf,
    }
    connection = HTTPConnection("127.0.0.1", server.port, timeout=10)
    try:
        connection.request("POST", ROUTE, json.dumps({"prompt": "disconnect"}), headers)
        wait_for_call(trace, start, "POST", VIDEOS)
        # Close the socket after the first delay has started.
        time.sleep(0.3)
        connection.sock.shutdown(socket.SHUT_RDWR)
    finally:
        connection.close()
    wait_for_call(trace, start, "GET", VIDEOS + "/disconnect")
    time.sleep(6.3)
    return trace[start:]


def compare_openai_video(node_args, rust_args, baseline, temp, env):
    directory = temp / "openai-video-upstream"
    count = failures = 0
    with https_upstream_fixture(directory, (HOST,)) as (proxy, ca, _, replies, trace):
        env = {key: value for key, value in env.items()
               if not key.lower().endswith("_proxy") and key != "NODE_EXTRA_CA_CERTS"}
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        profiles = []
        commands = []
        for name, command, flag in (("Node", node_args, "--dataRoot"),
                                    ("Rust", rust_args, "--data-root")):
            data = directory / name
            profile = data / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            command = command.copy()
            command[command.index(flag) + 1] = data
            commands.append(command + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                       "--requestProxyBypass", "127.0.0.1"])

        with running("Node OpenAI video", commands[0], baseline, temp, env) as node:
            with running("Rust OpenAI video", commands[1], ROOT, temp, env) as rust:
                def report(name, actual, expected):
                    nonlocal count, failures
                    count += 1
                    if actual[0] != actual[1]:
                        failures += 1
                        print(f"FAIL {name}: {difference(list(actual[0]), list(actual[1]))}", flush=True)
                    elif actual[0] != expected:
                        failures += 1
                        print(f"FAIL {name}: expected {expected!r}, received {actual[0]!r}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                def check(name, body, code, expected, *outbound):
                    observations = []
                    for server in (node, rust):
                        start = len(trace)
                        result = snapshot(server.send("POST", ROUTE, body))
                        observations.append((result["status"], result["body"],
                                             result["headers"].get("content-type"), trace[start:]))
                    media = {400: "text/plain", 500: "text/html", 200: "application/json"}[code]
                    report(name, observations, (code, expected, f"{media}; charset=utf-8", list(outbound)))

                check("OpenAI video requires an active key", {}, 400, "Bad Request")
                for profile in profiles:
                    (profile / "secrets.json").write_text(json.dumps({"api_key_openai": [
                        {"id": "fixture", "label": "Fixture", "active": True, "value": KEY},
                    ]}))

                defaults = {"model": "sora-2", "size": "720x1280", "seconds": "8"}
                creation = HOST, VIDEOS
                replies[creation] = (429, {}, "限流".encode())
                check("OpenAI video forwards a rejected creation body", {}, 500, "限流",
                      upstream("POST", VIDEOS, defaults))

                replies[creation] = (202, {}, {"id": 0})
                check("OpenAI video uses defaults for falsey values", {
                    "prompt": None, "model": "", "size": False, "seconds": 0, "ignored": True,
                }, 500, "No video job ID returned", upstream("POST", VIDEOS, {"prompt": None} | defaults))

                replies[creation] = (200, {}, b"invalid json")
                check("OpenAI video handles invalid creation JSON", {}, 500, "Internal server error",
                      upstream("POST", VIDEOS, defaults))

                replies[creation] = (202, {}, {"id": "fixture"})
                job_path = VIDEOS + "/fixture"
                job = HOST, job_path
                content_path = job_path + "/content"
                content = HOST, content_path
                create_call = upstream("POST", VIDEOS, defaults)
                poll_call = upstream("GET", job_path)
                download_call = upstream("GET", content_path)
                replies[job] = (503, {}, b"polling unavailable")
                check("OpenAI video forwards a rejected poll body", {}, 500, "polling unavailable",
                      create_call, poll_call)

                replies[job] = (200, {}, b"null")
                check("OpenAI video handles a null polling response", {}, 500, "Internal server error",
                      create_call, poll_call)

                replies[job] = (200, {}, {"status": "failed", "error": "private upstream details"})
                check("OpenAI video reports a failed job", {}, 500, "Video generation failed",
                      create_call, poll_call)

                replies[job] = (200, {}, {"status": "completed"})
                replies[content] = (404, {}, b"video missing")
                check("OpenAI video forwards a rejected download body", {}, 500, "video missing",
                      create_call, poll_call, download_call)

                polls = iter(("in_progress", "completed", "in_progress", "completed"))
                replies[job] = lambda _: (200, {}, {"status": next(polls)})
                video = b"\x00\xffmp4\x00"
                replies[content] = (200, {"Content-Type": "video/mp4"}, video)
                custom = {"prompt": "画一条河", "model": "sora-2-pro", "size": "1280x720", "seconds": 12}
                check("OpenAI video polls again and returns base64 MP4", custom | {"ignored": True},
                      200, {"format": "mp4", "data": base64.b64encode(video).decode()},
                      upstream("POST", VIDEOS, custom), poll_call, poll_call, download_call)

                replies[creation] = (202, {}, {"id": "disconnect"})
                replies[HOST, VIDEOS + "/disconnect"] = (200, {}, {"status": "in_progress"})
                expected = [upstream("POST", VIDEOS, {"prompt": "disconnect"} | defaults),
                            upstream("GET", VIDEOS + "/disconnect")]
                observations = []
                for server in (node, rust):
                    try:
                        observations.append(tuple(disconnect_during_poll_delay(server, trace)))
                    except AssertionError as error:
                        observations.append((str(error),))
                report("OpenAI video stops polling after the client disconnects", observations, tuple(expected))

    print(f"{count - failures}/{count} OpenAI video cases matched", flush=True)
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--bundle", required=True, type=Path)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--node-modules", type=Path)
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update(NODE_ENV="production", SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS="false",
               SILLYTAVERN_SKIPCONTENTCHECK="true")
    with tempfile.TemporaryDirectory(prefix="st-openai-video-") as path:
        temp = Path(path).resolve()
        dependencies = args.node_modules.resolve() if args.node_modules else None
        revision = git("rev-parse", "--verify", args.revision + "^{commit}")
        with reference(temp / "develop", revision, dependencies) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node = ["node", "server.js", "--configPath", config, "--dataRoot", temp / "node",
                    "--browserLaunchEnabled", "false"]
            rust = [args.rust_bin.resolve(), "--config-path", config, "--data-root", temp / "rust",
                    "--bundle", args.bundle.resolve()]
            return compare_openai_video(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
