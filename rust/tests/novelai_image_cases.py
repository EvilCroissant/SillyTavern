"""Compare NovelAI image generation against an isolated HTTPS upstream."""

import base64
import json
import math


ROUTE = "/api/novelai/generate-image"
GENERATE = ("image.novelai.net", "/ai/generate-image")
UPSCALE = ("api.novelai.net", "/ai/upscale")
TOKEN = "synthetic-novelai-image"
RANDOM_SEED = "<random seed>"

DEFAULT_PARAMETERS = {
    "params_version": 3,
    "prefer_brownian": True,
    "negative_prompt": "",
    "height": 512,
    "width": 512,
    "scale": 9,
    "seed": 0,
    "sampler": "k_dpmpp_2m",
    "noise_schedule": "karras",
    "steps": 28,
    "n_samples": 1,
    "ucPreset": 0,
    "qualityToggle": False,
    "add_original_image": False,
    "controlnet_strength": 1,
    "deliberate_euler_ancestral_bug": False,
    "dynamic_thresholding": False,
    "legacy": False,
    "legacy_v3_extend": False,
    "sm": False,
    "sm_dyn": False,
    "uncond_scale": 1,
    "skip_cfg_above_sigma": None,
    "use_coords": False,
    "characterPrompts": [],
    "reference_image_multiple": [],
    "reference_information_extracted_multiple": [],
    "reference_strength_multiple": [],
}


def zip_reply(*files):
    from parity import archive_fixture

    return 200, {"Content-Type": "application/zip"}, archive_fixture(dict(files))


def outbound(target, payload):
    host, path = target
    return {"host": host, "path": path, "query": [], "method": "POST",
            "headers": {"authorization": f"Bearer {TOKEN}", "content-type": "application/json"},
            "body": payload}


def generate_request(*, prompt="", negative="", model="nai-diffusion", **parameters):
    return outbound(GENERATE, {
        "action": "generate",
        "input": prompt,
        "model": model,
        "parameters": DEFAULT_PARAMETERS | {
            "negative_prompt": negative,
            "v4_negative_prompt": {"caption": {"base_caption": negative, "char_captions": []}},
            "v4_prompt": {
                "caption": {"base_caption": prompt, "char_captions": []},
                "use_coords": False,
                "use_order": True,
            },
        } | parameters,
    })


def compare_novelai_images(node_args, rust_args, baseline, temp, env):
    from parity import NO_BODY, ROOT, difference, https_upstream_fixture, image_fixture, running, snapshot

    directory = temp / "novelai-images"
    original_png = image_fixture(1, 1, b"\x60\x70\x80")
    upscaled_png = image_fixture(2, 1, b"\x60\x70\x80")
    original_base64 = base64.b64encode(original_png).decode("ascii")
    upscaled_base64 = base64.b64encode(upscaled_png).decode("ascii")
    generated = zip_reply(
        ("__MACOSX/ignored.png", upscaled_png),
        ("notes.txt", b"metadata"),
        ("preview.PNG", upscaled_png),
        ("nested/image.png", original_png),
        ("later.png", upscaled_png),
    )
    upscaled = zip_reply(("upscaled.png", upscaled_png))
    no_png = zip_reply(("metadata.txt", b"metadata"), ("__MACOSX/ignored.png", original_png))
    invalid_zip = (200, {"Content-Type": "application/zip"}, b"not a zip archive")
    count = failures = 0

    with https_upstream_fixture(directory, (GENERATE[0], UPSCALE[0])) as (proxy, ca, _, replies, trace):
        proxy_env = {key: value for key, value in env.items() if not key.lower().endswith("_proxy")}
        proxy_env.update({"NODE_EXTRA_CA_CERTS": str(ca), "HTTPS_PROXY": proxy, "NO_PROXY": "127.0.0.1"})
        commands = []
        profiles = []
        for name, args, root_flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            data = directory / name
            profile = data / "default-user"
            profile.mkdir(parents=True)
            profiles.append(profile)
            command = args.copy()
            command[command.index(root_flag) + 1] = data
            command.extend(["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                            "--requestProxyBypass", "127.0.0.1"])
            commands.append(command)

        with (running("Node NovelAI images", commands[0], baseline, temp, proxy_env) as node,
              running("Rust NovelAI images", commands[1], ROOT, temp, proxy_env) as rust):
            def check(name, payload, code, expected, *calls, random_seed=False):
                nonlocal count, failures
                count += 1
                records = []
                for server in (node, rust):
                    trace.clear()
                    response = snapshot(server.send("POST", ROUTE, payload))
                    if random_seed and trace:
                        parameters = trace[0]["body"]["parameters"]
                        seed = parameters.get("seed")
                        if type(seed) is int and 0 <= seed < 9_999_999_999:
                            parameters["seed"] = RANDOM_SEED
                    records.append([response, trace.copy()])
                node_result, rust_result = records
                if node_result != rust_result:
                    failures += 1
                    print(f"FAIL {name}: {difference(node_result, rust_result)}", flush=True)
                elif (node_result[0]["status"], node_result[0]["body"], node_result[1]) != (
                    code, expected, list(calls)
                ):
                    failures += 1
                    print(f"FAIL {name}: unexpected baseline {node_result!r}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            replies[GENERATE] = generated
            replies[UPSCALE] = upscaled
            check("NovelAI image requires a token", {}, 400, "Bad Request")
            for profile in profiles:
                (profile / "secrets.json").write_text(json.dumps({"api_key_novel": [
                    {"id": "active", "label": "Image fixture", "value": TOKEN, "active": True},
                ]}))

            check("NovelAI image defaults with no request body", NO_BODY, 200, original_base64,
                  generate_request(seed=RANDOM_SEED), random_seed=True)
            check("NovelAI image defaults with an empty JSON body", b"", 200, original_base64,
                  generate_request(seed=RANDOM_SEED), random_seed=True)
            check("NovelAI image defaults and first matching PNG", {}, 200, original_base64,
                  generate_request(seed=RANDOM_SEED), random_seed=True)
            check("NovelAI image null defaults and explicit zero seed",
                  dict.fromkeys(("prompt", "negative_prompt", "model", "height", "width",
                                 "scale", "sampler", "scheduler", "steps", "decrisper", "sm", "sm_dyn"))
                  | {"seed": 0, "upscale_ratio": 1}, 200, original_base64, generate_request())
            check("NovelAI image negative seed is randomized", {"seed": -1}, 200, original_base64,
                  generate_request(seed=RANDOM_SEED), random_seed=True)
            check("NovelAI image preserves a coercible seed", {"seed": "42", "upscale_ratio": "invalid"},
                  200, original_base64, generate_request(seed="42"))
            check("NovelAI image preserves explicit null seed", {"seed": None}, 200, original_base64,
                  generate_request(seed=None))
            check("NovelAI image V3 Variety+ and custom parameters", {
                "prompt": "林, moonlight", "negative_prompt": "fog", "model": "nai-diffusion-3",
                "width": 832, "height": 1216, "scale": 4.5, "seed": 17, "sampler": "k_euler",
                "scheduler": "exponential", "steps": 32, "decrisper": True, "sm": True,
                "sm_dyn": True, "variety_boost": True,
            }, 200, original_base64, generate_request(
                prompt="林, moonlight", negative="fog", model="nai-diffusion-3",
                width=832, height=1216, scale=4.5, seed=17, sampler="k_euler",
                noise_schedule="exponential", steps=32, dynamic_thresholding=True, sm=True,
                sm_dyn=True, skip_cfg_above_sigma=19,
            ))
            check("NovelAI image V4.5 Variety+ scales with image area", {
                "model": "nai-diffusion-4-5-full", "width": 512, "height": 768,
                "seed": 0, "variety_boost": True,
            }, 200, original_base64, generate_request(
                model="nai-diffusion-4-5-full", width=512, height=768,
                skip_cfg_above_sigma=math.sqrt(512 * 768 / 1_011_712) * 58,
            ))
            check("NovelAI image rejects an invalid Variety+ model", {
                "model": 45, "seed": 0, "variety_boost": True,
            }, 500, "Internal Server Error")

            upscale_body = {"seed": 0, "upscale_ratio": "2", "width": 640, "height": 768}
            generation = generate_request(width=640, height=768)
            enlargement = outbound(UPSCALE, {
                "image": original_base64, "width": 640, "height": 768, "scale": "2",
            })
            check("NovelAI image returns the upscaled PNG", upscale_body, 200, upscaled_base64,
                  generation, enlargement)
            check("NovelAI image omits missing dimensions when upscaling",
                  {"seed": 0, "upscale_ratio": 2}, 200, upscaled_base64,
                  generate_request(), outbound(UPSCALE, {"image": original_base64, "scale": 2}))
            for name, reply in (
                ("HTTP error", (429, {}, {"message": "rate limited"})),
                ("missing PNG", no_png),
                ("invalid ZIP", invalid_zip),
            ):
                replies[UPSCALE] = reply
                check(f"NovelAI image falls back after upscale {name}", upscale_body,
                      200, original_base64, generation, enlargement)
                replies[GENERATE] = reply
                check(f"NovelAI image fails on generation {name}", upscale_body,
                      500, "Internal Server Error", generation)
                replies[GENERATE] = generated

    print(f"{count - failures}/{count} NovelAI image cases matched", flush=True)
    return bool(failures)
