"""Compare ElevenLabs and Azure speech routes with local HTTPS upstreams."""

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


ELEVEN = "api.elevenlabs.io"
AZURE = "eastus.tts.speech.microsoft.com"
SPEECH = "/api/speech/elevenlabs/"


def comparable_call(call):
    media = call["headers"].get("content-type", "")
    if media.startswith("multipart/form-data;"):
        call["headers"]["content-type"] = "multipart/form-data"
        if call["body"] is None:
            return call
        encoded = f"Content-Type: {media}\r\n\r\n{call['body']}".encode()
        message = BytesParser(policy=policy.default).parsebytes(encoded)
        call["body"] = [(
            part.get_param("name", header="content-disposition"),
            part.get_filename(),
            part.get("Content-Type"),
            part.get_payload(decode=True),
        ) for part in message.iter_parts()]
    return call


def compare_speech_providers(node_args, rust_args, baseline, temp, env):
    directory = temp / "speech-upstreams"
    count = failures = 0
    with https_upstream_fixture(directory, (ELEVEN, AZURE)) as (proxy, ca, _, replies, trace):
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

        with running("Node speech providers", commands[0], baseline, temp, env) as node:
            with running("Rust speech providers", commands[1], ROOT, temp, env) as rust:
                def check(path, body, code, expected, headers=None, *, call=None, audio=None):
                    nonlocal count, failures
                    count += 1
                    observed = []
                    for server in (node, rust):
                        start = len(trace)
                        reply = server.send("POST", path, body, headers)
                        response = snapshot(reply)
                        if audio is not None:
                            response["body"] = reply[2]
                        observed.append((
                            response,
                            [comparable_call(record) for record in trace[start:]],
                        ))
                    expected_calls = [call] if call else []
                    expected_response = (code, expected)
                    if observed[0] != observed[1]:
                        failures += 1
                        print(f"FAIL {path}: {difference(list(observed[0]), list(observed[1]))}")
                    elif (observed[0][0]["status"], observed[0][0]["body"]) != expected_response:
                        failures += 1
                        print(f"FAIL {path}: unexpected baseline response {observed[0][0]!r}")
                    elif observed[0][1] != expected_calls:
                        failures += 1
                        print(f"FAIL {path}: unexpected upstream request {observed[0][1]!r}")
                    else:
                        print(f"PASS {path} ({code})")
                def outbound(host, path, method="GET", media=None, body=None):
                    return {"host": host, "path": path, "query": [], "method": method,
                            "headers": {"content-type": media} if media else {}, "body": body}

                for path in ("voices", "voice-settings", "history", "synthesize", "history-audio",
                             "voices/add", "recognize"):
                    check(SPEECH + path, {}, 400, "Bad Request")
                for path in ("/api/azure/list", "/api/azure/generate"):
                    check(path, {}, 403, "Forbidden")
                for profile in profiles:
                    credentials = {key: [{"id": "fixture", "label": "Fixture", "active": True,
                                          "value": f"synthetic-{key}"}]
                                   for key in ("api_key_elevenlabs", "api_key_azure_tts")}
                    (profile / "secrets.json").write_text(json.dumps(credentials))

                check(SPEECH + "synthesize", {"voiceId": "voice"}, 400, "Bad Request")
                check(SPEECH + "history-audio", {}, 400, "Bad Request")
                check(SPEECH + "recognize", {}, 400, "Bad Request")
                check("/api/azure/list", {}, 400, "Bad Request")
                check("/api/azure/generate", {"voice": "en-US-AriaNeural", "region": "eastus"},
                      400, "Bad Request")
                for route, upstream, value in (
                    ("voices", "/v1/voices", {"voices": [{"voice_id": "voice", "name": "测试"}]}),
                    ("voice-settings", "/v1/voices/settings/default", {"stability": 0.75}),
                    ("history", "/v1/history", {"history": [{"history_item_id": "past"}]}),
                ):
                    replies[ELEVEN, upstream] = (200, {}, value)
                    check(SPEECH + route, {}, 200, value, call=outbound(ELEVEN, upstream))

                upstream = "/v1/text-to-speech/voice"
                audio = b"\x00\xffmp3"
                request = {"text": "Hello 世界", "model_id": "fixture-model",
                           "voice_settings": {"stability": 0.2}}
                replies[ELEVEN, upstream] = (201, {"Content-Type": "audio/mpeg"}, audio)
                check(SPEECH + "synthesize", {"voiceId": "voice", "request": request},
                      201, audio, call=outbound(ELEVEN, upstream, "POST", "application/json", request),
                      audio=audio)
                upstream = "/v1/history/past/audio"
                replies[ELEVEN, upstream] = (200, {}, audio)
                check(SPEECH + "history-audio", {"historyItemId": "past"}, 200, audio,
                      call=outbound(ELEVEN, upstream), audio=audio)
                replies[ELEVEN, "/v1/voices"] = (429, {}, {"message": "Rate limited"})
                check(SPEECH + "voices", {}, 500, "Internal Server Error",
                      call=outbound(ELEVEN, "/v1/voices"))

                upload = "/v1/voices/add"
                voice_data = b"WAVE-fixture"
                encoded = base64.b64encode(voice_data).decode()
                replies[ELEVEN, upload] = (201, {}, {"voice_id": "new"})
                check(SPEECH + "voices/add", {"files": ["skip", f"data:audio/wav;base64,{encoded}",
                                                       f"data:audio/mpeg;base64,{encoded}"]},
                      200, {"voice_id": "new"}, call=outbound(ELEVEN, upload, "POST",
                      "multipart/form-data", [
                          ("name", None, None, b"Custom Voice"),
                          ("description", None, None, b"Uploaded via SillyTavern"),
                          ("labels", None, None, b""),
                          ("files", "audio.wav", "audio/wav", voice_data),
                          ("files", "audio.mpga", "audio/mpeg", voice_data),
                      ]))

                transcribe = "/v1/speech-to-text"
                replies[ELEVEN, transcribe] = (200, {}, {"text": "识别结果"})
                upload_body = (
                    b'--fixture\r\nContent-Disposition: form-data; name="model"\r\n\r\nscribe_v1\r\n'
                    b'--fixture\r\nContent-Disposition: form-data; name="avatar"; filename="fixture.wav"\r\n'
                    b'Content-Type: audio/wav\r\n\r\nWAVE-fixture\r\n--fixture--\r\n'
                )
                check(SPEECH + "recognize", upload_body, 200, {"text": "识别结果"},
                      {"Content-Type": "multipart/form-data; boundary=fixture"},
                      call=outbound(ELEVEN, transcribe, "POST", "multipart/form-data", [
                          ("file", "audio.wav", "audio/wav", voice_data),
                          ("model_id", None, None, b"scribe_v1"),
                      ]))

                upstream = "/cognitiveservices/voices/list"
                voices = [{"ShortName": "en-US-AriaNeural"}]
                replies[AZURE, upstream] = (200, {}, voices)
                check("/api/azure/list", {"region": "eastus"}, 200, voices,
                      call=outbound(AZURE, upstream))
                upstream = "/cognitiveservices/v1"
                replies[AZURE, upstream] = (202, {}, audio)
                request = {"text": "A & B <中文>", "voice": "en-US-AriaNeural", "region": "eastus"}
                ssml = ("<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>"
                        "<voice xml:lang='en-US' name='en-US-AriaNeural'>A &amp; B &lt;中文&gt;</voice></speak>")
                azure_call = outbound(AZURE, upstream, "POST", "application/ssml+xml", ssml)
                check("/api/azure/generate", request, 200, audio, call=azure_call, audio=audio)
                replies[AZURE, upstream] = (401, {}, {"message": "Bad subscription key"})
                check("/api/azure/generate", request, 500, "Internal Server Error", call=azure_call)

    print(f"{count - failures}/{count} ElevenLabs and Azure speech cases matched", flush=True)
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-bin", required=True, type=Path, help="Rust server with speech routes mounted")
    parser.add_argument("--bundle", required=True, type=Path, help="Existing SillyTavern frontend bundle")
    parser.add_argument("--revision", default="develop", help="Node baseline Git revision")
    parser.add_argument("--node-modules", type=Path, help="Existing baseline Node dependencies")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env["NODE_ENV"] = "production"
    env["SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS"] = "false"
    env["SILLYTAVERN_SKIPCONTENTCHECK"] = "true"
    with tempfile.TemporaryDirectory(prefix="st-speech-") as path:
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
            return compare_speech_providers(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
