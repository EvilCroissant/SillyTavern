"""Compare cloud voice providers with local HTTP and HTTPS upstreams."""

import argparse
import json
import os
from pathlib import Path
import shutil
import tempfile


MINIMAX = "/api/minimax/generate-voice"
VOLCENGINE = "/api/volcengine/generate-voice"
POLLINATIONS = "/api/speech/pollinations/"
CUSTOM = "/api/openai/custom/generate-voice"

MINIMAX_HOST = "api.minimax.io"
VOLCENGINE_HOST = "openspeech.bytedance.com"
POLLINATIONS_HOST = "gen.pollinations.ai"

MINIMAX_PATH = "/v1/t2a_v2"
VOLCENGINE_PATH = "/api/v3/tts/unidirectional"
MODELS_PATH = "/text/models"
SPEECH_PATH = "/v1/chat/completions"
AUDIO_PATH = "/fixture-audio"
CUSTOM_PATH = "/custom-speech"


def compare_cloud_speech(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, difference, https_upstream_fixture, model_fixture, running, snapshot

    directory = temp / "cloud-speech-upstream"
    count = failures = 0
    env = {name: value for name, value in env.items()
           if not name.lower().endswith("_proxy") and name != "NODE_EXTRA_CA_CERTS"}
    with https_upstream_fixture(directory, (MINIMAX_HOST, VOLCENGINE_HOST, POLLINATIONS_HOST)) as https:
        proxy, ca, _, replies, trace = https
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
        with (model_fixture() as (local, local_replies, local_trace),
              running("Node cloud speech", commands[0], baseline, temp, env) as node,
              running("Rust cloud speech", commands[1], ROOT, temp, env) as rust):
            def check(name, route, body, code, expected, *outbound, media=None, log_id=None):
                nonlocal count, failures
                count += 1
                observed = []
                for server in (node, rust):
                    trace.clear()
                    local_trace.clear()
                    raw = server.send("POST", route, body)
                    response = snapshot(raw)
                    if isinstance(expected, bytes):
                        response["body"] = raw[2]
                    if "X-Tt-Logid" in raw[1]:
                        response["headers"]["x-tt-logid"] = raw[1].get("X-Tt-Logid")
                    calls = trace.copy() + local_trace.copy()
                    for call in calls:
                        if call.get("host") == POLLINATIONS_HOST and call["path"] == SPEECH_PATH:
                            seed = call["body"].pop("seed")
                            if not isinstance(seed, int) or not 0 <= seed <= 2**32 - 1:
                                raise AssertionError(f"Invalid Pollinations seed: {seed!r}")
                    observed.append([response, calls])
                baseline_result, rust_result = observed
                response, calls = baseline_result
                expected_shape = code, expected, list(outbound)
                shape = response["status"], response["body"], calls
                headers = response["headers"]
                if baseline_result != rust_result or shape != expected_shape or (
                    media is not None and headers.get("content-type") != media
                ) or headers.get("x-tt-logid") != log_id:
                    failures += 1
                    detail = difference(baseline_result, rust_result) if baseline_result != rust_result else baseline_result
                    print(f"FAIL {name}: {detail}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            def upstream(host, path, *, method="GET", body=None, token=None):
                headers = {"content-type": "application/json"} if body is not None else {}
                if token is not None:
                    headers["authorization"] = f"Bearer {token}"
                call = {"path": path, "method": method, "headers": headers, "body": body}
                return call if host is None else call | {"host": host, "query": []}

            audio_type = "audio/mpeg"
            sample = b"\xff\xfb\x00fixture"
            mini_body = {"text": "你好", "voiceId": "fixture-voice"}
            check("MiniMax requires an API key", MINIMAX, mini_body, 400, {
                "error": "Missing required parameters: text, voiceId, and apiKey are required",
            })
            check("Volcengine requires both credentials", VOLCENGINE, {}, 403, "Forbidden")
            check("Pollinations synthesis requires a key", POLLINATIONS + "generate", {}, 400, "Bad Request")
            check("Custom OpenAI TTS requires a URL", CUSTOM, {}, 400, "Bad Request")

            custom = {"input": "", "response_format": "mp3", "voice": "alloy", "speed": 1, "model": "tts-1"}
            local_replies[CUSTOM_PATH] = (201, {"Content-Type": "audio/wav"}, sample)
            check("Custom OpenAI applies defaults without a saved key", CUSTOM, {
                "provider_endpoint": local + CUSTOM_PATH, "speed": None, "voice": None,
            }, 200, sample, upstream(None, CUSTOM_PATH, method="POST", body=custom, token=""), media=audio_type)

            credentials = {key: [{"id": "active", "label": "Fixture", "value": value, "active": True}]
                           for key, value in {
                               "api_key_minimax": "fixture-minimax",
                               "volcengine_app_id": "fixture-app",
                               "volcengine_access_key": "fixture-access",
                               "api_key_pollinations": "fixture-pollinations",
                               "api_key_custom_openai_tts": "fixture-custom",
                           }.items()}
            for profile in profiles:
                (profile / "secrets.json").write_text(json.dumps(credentials))

            custom_body = {"input": "text", "response_format": "wav", "voice": "", "speed": 0, "model": "fixture"}
            custom_out = upstream(None, CUSTOM_PATH, method="POST", body=custom_body, token="fixture-custom")
            check("Custom OpenAI forwards falsy and explicit values", CUSTOM, {
                "provider_endpoint": local + CUSTOM_PATH, **custom_body,
            }, 200, sample, custom_out, media=audio_type)
            local_replies[CUSTOM_PATH] = (422, {}, b"\xef\xbb\xbfupstream text")
            check("Custom OpenAI returns upstream error text", CUSTOM, {
                "provider_endpoint": local + CUSTOM_PATH, **custom_body,
            }, 500, "upstream text", custom_out)

            mini_request = {"model": "speech-02-hd", "text": "你好", "stream": False,
                            "voice_setting": {"voice_id": "fixture-voice", "speed": 1, "vol": 1, "pitch": 1},
                            "audio_setting": {"sample_rate": 32000, "bitrate": 128000, "format": "mp3", "channel": 1}}
            mini_out = upstream(MINIMAX_HOST, MINIMAX_PATH, method="POST", body=mini_request, token="fixture-minimax")
            replies[MINIMAX_HOST, MINIMAX_PATH] = (200, {}, {"data": {"audio": "0x f \tFa"}})
            check("MiniMax removes whitespace and pads odd hex", MINIMAX, mini_body, 200, b"\x0f\xfa",
                  mini_out, media=audio_type)
            mini_options = {"model": None, "speed": "0x10", "volume": None, "pitch": True, "audioSampleRate": "44100",
                            "bitrate": "invalid", "format": "flac", "language": "zh"}
            mini_request2 = {**mini_request, "model": None, "lang": "zh",
                             "voice_setting": {"voice_id": "fixture-voice", "speed": 16, "vol": 0, "pitch": 1},
                             "audio_setting": {"sample_rate": 44100, "bitrate": None, "format": "flac", "channel": 1}}
            mini_out2 = upstream(None, MINIMAX_PATH, method="POST", body=mini_request2, token="fixture-minimax")
            # Host substitution and audio URL downloads use the same request proxy behavior.
            local_replies[MINIMAX_PATH] = (200, {}, {"data": {"url": local + AUDIO_PATH}})
            local_replies[AUDIO_PATH] = (200, {}, sample)
            check("MiniMax applies JavaScript numeric coercion and downloads the audio URL",
                  MINIMAX, mini_body | mini_options | {"apiHost": local}, 200, sample,
                  mini_out2, upstream(None, AUDIO_PATH), media="audio/flac")
            local_replies[AUDIO_PATH] = (404, {}, b"missing")
            check("MiniMax reports a rejected audio URL", MINIMAX, mini_body | mini_options | {"apiHost": local},
                  500, {"error": "Failed to fetch audio from URL: 404"}, mini_out2, upstream(None, AUDIO_PATH))

            for title, code, result, error in (
                ("authentication rejection inside a success", 200, {"base_resp": {"status_code": 1004}},
                 "Authentication failed - Please check your API key and API host"),
                ("provider status message on HTTP failure", 401, {"base_resp": {"status_code": 1006, "status_msg": "quota"}},
                 "API Error: quota"),
                ("nested HTTP error", 429, {"error": {"message": "rate limit"}}, "rate limit"),
                ("plain HTTP error", 503, b"down", "HTTP 503: Unable to read error details"),
                ("invalid success JSON", 200, b"bad json", "Invalid response format from MiniMax API"),
                ("invalid hex", 200, {"data": {"audio": "no"}}, "Invalid audio data format"),
                ("empty hex after cleaning", 200, {"data": {"audio": "0x  "}}, "Invalid hex string format"),
                ("missing audio", 200, {"base_resp": {"status_code": 0, "status_msg": "no audio"}}, "API Error: no audio"),
            ):
                replies[MINIMAX_HOST, MINIMAX_PATH] = (code, {}, result)
                check("MiniMax " + title, MINIMAX, mini_body, 500, {"error": error}, mini_out)

            check("Volcengine validates required JSON fields", VOLCENGINE, {}, 400, "Bad Request")
            volc_body = {"resource_id": "resource", "text": "语音", "voice_speaker": "speaker", "speed": " -0x10tail "}
            volc_request = {"req_params": {"text": "语音", "speaker": "speaker",
                                           "audio_params": {"format": "mp3", "speech_rate": -16},
                                           "additions": json.dumps({
                                               "mute_cut_threshold": "400", "mute_cut_remain_ms": "1",
                                               "explicit_language": "crosslingual", "enable_language_detector": True,
                                               "disable_markdown_filter": True,
                                               "cache_config": {"use_cache": True, "text_type": 1},
                                           }, separators=(",", ":"))}}
            https_volc = upstream(VOLCENGINE_HOST, VOLCENGINE_PATH, method="POST", body=volc_request)
            replies[VOLCENGINE_HOST, VOLCENGINE_PATH] = (503, {"X-Tt-Logid": "fixture-log"}, b"temporarily unavailable")
            check("Volcengine uses the default URL and returns the upstream log ID", VOLCENGINE, volc_body,
                  500, "TTS Generation Failed: Service Unavailable", https_volc, log_id="fixture-log")
            check("Volcengine rejects an HTTP URL outside its domains", VOLCENGINE,
                  volc_body | {"provider_endpoint": local + VOLCENGINE_PATH}, 400,
                  "Volcengine endpoint must be an HTTPS URL on a Volcengine domain")
            replies[VOLCENGINE_HOST, VOLCENGINE_PATH] = (200, {}, (
                b'\xef\xbb\xbf{"code":0,"data":"/wA="}\r\nignored line\n'
                b'{"code":0,"message":"\xe8\xaf\xad","data":"AQI"}\n'
                b'{"code":20000000,"data":"Aw=="}'
            ))
            check("Volcengine joins streamed audio with a final unterminated line", VOLCENGINE,
                  volc_body | {"provider_endpoint": "https://" + VOLCENGINE_HOST + VOLCENGINE_PATH}, 200,
                  b"\xff\x00\x01\x02\x03", https_volc, media=audio_type)
            replies[VOLCENGINE_HOST, VOLCENGINE_PATH] = (200, {}, b'{"code":300,"message":"quota"}\n')
            check("Volcengine rejects an upstream stream error", VOLCENGINE,
                  volc_body | {"provider_endpoint": "https://" + VOLCENGINE_HOST + VOLCENGINE_PATH}, 500,
                  "TTS Generation Failed: Volcengine TTS stream line code 300, quota", https_volc)
            replies[VOLCENGINE_HOST, VOLCENGINE_PATH] = (200, {}, b'{"code":')
            check("Volcengine rejects incomplete final JSON", VOLCENGINE,
                  volc_body | {"provider_endpoint": "https://" + VOLCENGINE_HOST + VOLCENGINE_PATH}, 500,
                  "TTS Generation Failed: Error parsing final Volcengine TTS stream line: SyntaxError: Unexpected end of JSON input",
                  https_volc)

            models = upstream(POLLINATIONS_HOST, MODELS_PATH)
            replies[POLLINATIONS_HOST, MODELS_PATH] = (200, {}, [
                {"name": "plain-model", "voices": ["other"]},
                {"name": "openai-audio", "aliases": ["audio-alias"], "voices": ["alloy", "中文"]},
            ])
            check("Pollinations returns default voices", POLLINATIONS + "voices", {}, 200,
                  ["alloy", "中文"], models)
            check("Pollinations lists voices by model alias", POLLINATIONS + "voices", {"model": "audio-alias"},
                  200, ["alloy", "中文"], models)
            check("Pollinations rejects an unknown voice model", POLLINATIONS + "voices", {"model": "unknown"},
                  500, "Internal Server Error", models)
            poll_request = {"model": "openai-audio", "stream": False, "modalities": ["text", "audio"],
                            "audio": {"format": "mp3", "voice": "alloy"},
                            "messages": [{"role": "user", "content": "Moon"}]}
            poll_out = upstream(POLLINATIONS_HOST, SPEECH_PATH, method="POST", body=poll_request,
                                token="fixture-pollinations")
            replies[POLLINATIONS_HOST, SPEECH_PATH] = (200, {}, {
                "choices": [{"message": {"audio": {"data": "_-o"}}}],
            })
            check("Pollinations synthesizes audio with a random seed and base64url input",
                  POLLINATIONS + "generate", {"text": "Moon", "voice": "", "model": False},
                  200, b"\xff\xea", poll_out, media=audio_type)
            replies[POLLINATIONS_HOST, SPEECH_PATH] = (200, {}, {"choices": []})
            check("Pollinations rejects a response without audio",
                  POLLINATIONS + "generate", {"text": "Moon"}, 500, "Internal Server Error", poll_out)

    print(f"{count - failures}/{count} cloud speech cases matched", flush=True)
    return bool(failures)


def main():
    from parity import ROOT, git, reference, running

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="fcfe08ee7cd0262a7ea2348576598fb1217de961")
    parser.add_argument("--node-modules", type=Path)
    parser.add_argument("--rust-binary", type=Path, default=ROOT / "rust/target/debug/sillytavern-rebuild")
    args = parser.parse_args()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env.update({"NODE_ENV": "production", "SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS": "false"})
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    with tempfile.TemporaryDirectory(prefix="st-cloud-speech-") as directory:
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
            return compare_cloud_speech(node, rust, baseline, temp, env)


if __name__ == "__main__":
    raise SystemExit(main())
