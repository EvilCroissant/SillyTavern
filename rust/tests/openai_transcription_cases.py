"""Compare OpenAI-compatible transcription with local HTTPS upstreams."""

import argparse
import base64
from email import policy
from email.parser import BytesParser
import json
import os
from pathlib import Path
import shutil
import tempfile

from parity import ROOT, difference, git, https_upstream_fixture, multipart_form, reference, running, snapshot


PROVIDERS = (
    ("", "openai", "api.openai.com", "/v1/audio/transcriptions"),
    ("/groq", "groq", "api.groq.com", "/openai/v1/audio/transcriptions"),
    ("/mistral", "mistralai", "api.mistral.ai", "/v1/audio/transcriptions"),
    ("/zai", "zai", "api.z.ai", "/api/paas/v4/audio/transcriptions"),
    ("/chutes", "chutes", "fixture-asr.chutes.ai", "/transcribe"),
)


def comparable_call(call):
    call = {**call, "headers": call["headers"].copy()}
    media = call["headers"].get("content-type", "")
    if media.startswith("multipart/form-data;"):
        call["headers"]["content-type"] = "multipart/form-data"
        if call["body"] is not None:
            raw = f"Content-Type: {media}\r\n\r\n{call['body']}".encode()
            multipart = BytesParser(policy=policy.default).parsebytes(raw)
            call["body"] = [(
                part.get_param("name", header="content-disposition"),
                part.get_filename(),
                part.get("Content-Type"),
                part.get_payload(decode=True),
            ) for part in multipart.iter_parts()]
    return call


def compare_openai_transcription(node_args, rust_args, baseline, temp, env):
    count = failures = 0
    directory = temp / "openai-transcription-upstreams"
    with https_upstream_fixture(directory, tuple(provider[2] for provider in PROVIDERS)) as (proxy, ca, _, replies, trace):
        env = {key: value for key, value in env.items() if not key.lower().endswith("_proxy")}
        env["NODE_EXTRA_CA_CERTS"] = str(ca)
        profiles = []
        commands = []
        for name, command, flag in (("Node", node_args, "--dataRoot"),
                                    ("Rust", rust_args, "--data-root")):
            root = directory / name
            profile = root / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            command = command.copy()
            command[command.index(flag) + 1] = root
            commands.append(command + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                                       "--requestProxyBypass", "127.0.0.1"])

        with running("Node transcriptions", commands[0], baseline, temp, env) as node, \
             running("Rust transcriptions", commands[1], ROOT, temp, env) as rust:
            def check(label, provider, request, expected, call=None):
                nonlocal count, failures
                count += 1
                route = f"/api/openai{provider[0]}/transcribe-audio"
                observed = []
                for server in (node, rust):
                    start = len(trace)
                    response = snapshot(server.send("POST", route, *request))
                    observed.append([response, [comparable_call(record) for record in trace[start:]]])
                expected_calls = [call] if call else []
                response = observed[0][0]
                if observed[0] != observed[1]:
                    failures += 1
                    print(f"FAIL {route} {label}: {difference(*observed)}", flush=True)
                elif (response["status"], response["body"]) != expected or observed[1][1] != expected_calls:
                    failures += 1
                    print(f"FAIL {route} {label}: {observed[1]!r}", flush=True)
                else:
                    print(f"PASS {route} {label}", flush=True)

            def outbound(provider, audio, *, model="fixture-asr", language=None):
                _, key, host, path = provider
                headers = {"authorization": f"Bearer synthetic-{key}"}
                if key == "chutes":
                    headers["content-type"] = "application/json"
                    body = {"audio_b64": base64.b64encode(audio).decode()}
                else:
                    headers["content-type"] = "multipart/form-data"
                    body = [("file", "audio.wav", "audio/wav", audio),
                            ("model", None, None, model.encode())]
                    if language:
                        body.append(("language", None, None, language.encode()))
                return {"host": host, "path": path, "query": [], "method": "POST",
                        "headers": headers, "body": body}

            audio = b"RIFF\x00\x7f\r\nWAVE"
            request = multipart_form((("model", "fixture-asr"), ("language", "zh"),
                                      ("unused", "ignored")), audio, "recording.ogg", "audio/ogg")
            for provider in PROVIDERS:
                check("missing credential", provider, request, (400, "Bad Request"))
            credentials = {
                f"api_key_{key}": [
                    {"id": "inactive", "label": "Inactive", "active": False, "value": "disabled"},
                    {"id": "fixture", "label": "Fixture", "active": True, "value": f"synthetic-{key}"},
                ]
                for _, key, _, _ in PROVIDERS
            }
            for profile in profiles:
                (profile / "secrets.json").write_text(json.dumps(credentials))

            for provider in PROVIDERS:
                _, key, host, path = provider
                upstream = host, path
                call = outbound(provider, audio, language="zh")
                check("missing audio", provider, multipart_form((("model", "fixture-asr"),)),
                      (400, "Bad Request"))
                if key == "chutes":
                    result = [{"text": "\ufeff 识别"}, {"text": "结果 \u3000"}, {}, {"text": 0}]
                    expected = {"text": "识别结果"}
                else:
                    result = expected = {"text": "识别结果", "segments": [{"start": 0, "end": 1.5}]}
                replies[upstream] = (201, {}, result)
                check("forwarding upload", provider, request, (200, expected), call)
                replies[upstream] = (429, {}, b"transcription rate limited")
                check("upstream rejection", provider, request, (500, "transcription rate limited"), call)
                replies[upstream] = (200, {}, b"not a JSON document")
                check("invalid upstream JSON", provider, request, (500, "Internal server error"), call)

            openai = PROVIDERS[0]
            replies[openai[2:]] = (200, {}, {"text": "empty upload"})
            empty = multipart_form((("language", ""),), b"", "empty.wav", "audio/wav")
            check("missing model and empty language", openai, empty, (200, {"text": "empty upload"}),
                  outbound(openai, b"", model="undefined"))

            duplicated = multipart_form((("model", "one"), ("model", "two")), audio)
            check("duplicate model", openai, duplicated, (500, "Internal server error"))

            chutes = PROVIDERS[-1]
            replies[chutes[2:]] = (200, {}, {"text": "expected an array"})
            check("invalid transcript shape", chutes, request, (500, "Internal Server Error"),
                  outbound(chutes, audio))
            replies[chutes[2:]] = (200, {}, [None])
            check("null transcript chunk", chutes, request, (500, "Internal server error"),
                  outbound(chutes, audio))

    print(f"{count - failures}/{count} OpenAI transcription cases matched", flush=True)
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path, help="Rust server with transcription routes mounted")
    parser.add_argument("--bundle", required=True, type=Path, help="Existing SillyTavern frontend bundle")
    parser.add_argument("--revision", default="develop", help="Node baseline Git revision")
    parser.add_argument("--node-modules", type=Path, help="Existing baseline Node dependencies")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false",
                "SILLYTAVERN_SKIPCONTENTCHECK": "true"})
    with tempfile.TemporaryDirectory(prefix="st-openai-transcription-") as path:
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
            return compare_openai_transcription(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
