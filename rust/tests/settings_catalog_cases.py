"""Run Settings Catalog contract cases against the develop and rebuild servers."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from parity import ROOT, git, reference, running, snapshot


CATALOG = "/api/settings/catalog"


def exercise(server, data):
    profile = data / "default-user"
    presets = profile / "NovelAI Settings"
    for path in presets.glob("*.json"):
        path.unlink()
    files = {
        "Alpha.json": '{ "name": "ignored", "temperature": 0.5 }',
        "zeta.json": '{"name":"also ignored"}',
        "invalid.json": "broken",
    }
    for name, contents in files.items():
        (presets / name).write_text(contents)

    def post(path, body, status=200):
        reply = snapshot(server.send("POST", path, body))
        assert reply["status"] == status, (path, reply, status)
        return reply

    def catalog_post(collection, action, body, status=200):
        reply = post(f"{CATALOG}/{collection}/{action}", body, status)
        assert reply["headers"]["cache-control"] == "private, no-store"
        return reply["body"]

    def page(collection, query):
        for _ in range(100):
            reply = snapshot(server.send("POST", f"{CATALOG}/{collection}/query", query))
            assert reply["headers"]["cache-control"] == "private, no-store"
            if reply["status"] == 200:
                return reply["body"]
            assert reply["status"] == 202 and reply["body"]["state"] == "building", reply
            time.sleep(0.02)
        raise AssertionError(f"{collection} catalog did not become ready")

    settings = post("/api/settings/get", {"supportsLazyPresets": True, "supportsLazyQuickReplies": True})["body"]
    assert settings["lazyPresets"] is True and settings["lazyQuickReplies"] is True
    assert not ({"novelai_settings", "novelai_setting_names", "instruct", "quickReplyPresets"} & settings.keys())
    legacy = post("/api/settings/get", {"supportsLazyPresets": "true"})["body"]
    assert legacy["novelai_setting_names"] == ["Alpha", "zeta"]
    assert legacy["novelai_settings"] == [files["Alpha.json"], files["zeta.json"]]
    assert "lazyPresets" not in legacy and "quickReplyPresets" in legacy
    unknown = snapshot(server.send("GET", f"{CATALOG}/unrecognized/status"))
    assert unknown["status"] == 404 and "cache-control" not in unknown["headers"], unknown
    assert catalog_post("novelai", "query", {"limit": 0}, 400) == {"code": "INVALID_QUERY"}
    assert catalog_post("novelai", "query", {"limit": 1, "cursor": "?"}, 400) == {"code": "INVALID_CURSOR"}

    first = page("novelai", {"limit": 1})
    assert first["total"] == 2 and first["failed"] == [{"id": "invalid.json", "code": "INVALID_JSON"}], first
    [alpha] = first["items"]
    assert alpha == {
        "id": "Alpha.json", "name": "Alpha", "revision": alpha["revision"],
        "metadata": {"version": 1, "namePresent": True, "bodyKind": "json-string"},
    }
    marker = alpha["revision"]
    second = page("novelai", {"limit": 1, "cursor": first["nextCursor"]})
    assert second["generation"] == first["generation"] and second["nextCursor"] is None
    assert [item["name"] for item in second["items"]] == ["zeta"]
    assert catalog_post("novelai", "get", {"id": "Alpha.json", "revision": marker}) == {
        "id": "Alpha.json", "revision": marker, "body": files["Alpha.json"],
    }
    assert catalog_post("novelai", "get", {"id": "Alpha.json", "revision": None}, 400) == {"code": "INVALID_ENTITY_ID"}
    assert catalog_post("novelai", "get", {"id": "missing.json"}, 404) == {"code": "ENTITY_NOT_FOUND"}
    assert catalog_post("novelai", "get", {"id": "invalid.json"}, 422) == {"code": "INVALID_JSON"}

    def catalog_status(collection):
        reply = snapshot(server.send("GET", f"{CATALOG}/{collection}/status"))
        assert reply["status"] == 200 and reply["headers"]["cache-control"] == "private, no-store", reply
        return reply["body"]

    before_edit = catalog_status("novelai")
    assert before_edit["invalidationMode"] == "watch-hints", before_edit
    (presets / "zeta.json").write_text('{"name":"changed in place"}')
    deadline = time.monotonic() + 5
    while True:
        after_edit = catalog_status("novelai")
        if after_edit["state"] == "ready" and after_edit["generation"] != before_edit["generation"]:
            break
        assert time.monotonic() < deadline, after_edit
        time.sleep(0.02)
    assert after_edit["metrics"]["bodyReads"] - before_edit["metrics"]["bodyReads"] == 1, after_edit
    assert catalog_post("novelai", "get", {"id": "zeta.json"})["body"] == '{"name":"changed in place"}'

    assert post("/api/presets/save", {"apiId": "novel", "name": "Al:pha", "preset": {"temp": 1}})["body"] == {"name": "Alpha"}
    assert catalog_post("novelai", "get", {"id": "Alpha.json", "revision": marker}, 409) == {"code": "ENTITY_CHANGED"}
    rebuilt = page("novelai", {"limit": 1})
    assert rebuilt["generation"] != first["generation"]
    assert catalog_post("novelai", "query", {"limit": 1, "cursor": first["nextCursor"]}, 409) == {"code": "ENTITY_CATALOG_CHANGED"}
    assert catalog_post("novelai", "get", {"id": "Alpha.json"})["body"] == '{\n    "temp": 1\n}'
    assert post("/api/presets/delete", {"apiId": "novel", "name": "Alpha"})["body"] == "OK"
    assert [item["name"] for item in page("novelai", {})["items"]] == ["zeta"]

    quick_replies = profile / "QuickReplies"
    for path in quick_replies.glob("*.json"):
        path.unlink()
    modern = {"name": "Cur:rent", "version": 2, "qrList": [{"id": 1, "message": "hidden", "label": None}]}
    old = {"name": "Old", "quickReplySlots": [{"label": None, "autoExecute_chatLoad": True,
                                             "contextMenu": [{"preset": "Next", "chain": False}]}]}
    assert post("/api/quick-replies/save", modern)["body"] == "OK"
    (quick_replies / "Old.json").write_text(json.dumps(old))
    (quick_replies / "invalid.json").write_text("{}")
    results = page("quickreplies", {})
    assert results["total"] == 2 and results["failed"] == [{"id": "invalid.json", "code": "INVALID_QR_SET"}]
    assert [item["name"] for item in results["items"]] == ["Cur:rent", "Old"]
    current, legacy = [item["metadata"] for item in results["items"]]
    assert current["nativeSaveId"] == "Current.json" and current["sourceVersion"] == 2
    assert current["qrList"][0]["label"] is None and "message" not in current["qrList"][0]
    assert legacy["sourceVersion"] is None and legacy["qrList"][0]["label"] == ""
    assert legacy["qrList"][0]["executeOnChatChange"] is True
    assert legacy["qrList"][0]["contextList"] == [{"set": "Next", "isChained": False}]
    assert catalog_post("quickreplies", "get", {"id": "Current.json"})["body"] == modern
    assert post("/api/quick-replies/delete", {"name": modern["name"]})["body"] == "OK"

    body = catalog_status("quickreplies")
    assert body["state"] == "ready"
    assert body["invalidationMode"] == "watch-hints", body
    assert body["progress"] == {"done": 2, "total": 2, "failed": 1} or body["progress"] == {
        "done": 3, "total": 3, "failed": 1,
    }, body
    [manifest] = (data / "_cache/settings-catalog").glob("*/quickreplies/manifest.json")
    persisted = json.loads(manifest.read_bytes())
    assert persisted["version"] == 2 and persisted["projectionRevision"] == "2"
    names = ["_fixture", "Äther", "eclair", "éclair", "Éclair-Z", "中文", "😀"]
    for name in names:
        (presets / f"{name}.json").write_text("{}")
    page_names = [item["name"] for item in page("novelai", {})["items"]]
    settings_names = post("/api/settings/get", {})["body"]["novelai_setting_names"]
    assert page_names == settings_names
    assert set(page_names) == {*names, "zeta"}, page_names
    return current, legacy, body["invalidationMode"], page_names


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="develop")
    parser.add_argument("--node-modules", type=Path)
    args = parser.parse_args()
    target = ROOT / "rust/target"
    subprocess.run(["cargo", "build", "--locked", "--manifest-path", ROOT / "rust/Cargo.toml",
                    "--target-dir", target], check=True)
    env = {key: value for key, value in os.environ.items() if not key.startswith("SILLYTAVERN_")}
    env |= {"NODE_ENV": "production", "SILLYTAVERN_PERFORMANCE_LAZYLOADPRESETS": "true",
            "SILLYTAVERN_PERFORMANCE_LAZYLOADQUICKREPLIES": "true"}
    revision = git("rev-parse", args.revision)
    with tempfile.TemporaryDirectory(prefix="st-settings-catalog-") as directory:
        temp = Path(directory)
        with reference(temp / "develop", revision, args.node_modules) as baseline:
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            node_data, rust_data = temp / "node-data", temp / "rust-data"
            node_args = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                         "--browserLaunchEnabled", "false"]
            with running("Node settings catalog", node_args, baseline, temp, env) as node:
                node_result = exercise(node, node_data)
                bundle, = node_data.glob("_webpack/*/output/lib.js")
                rust_args = [target / "debug/sillytavern-rebuild", "--configPath", config,
                             "--dataRoot", rust_data, "--bundle", bundle]
                with running("Rust settings catalog", rust_args, ROOT, temp, env) as rust:
                    rust_result = exercise(rust, rust_data)
            assert node_result == rust_result
            print(f"Settings Catalog contracts passed (invalidation {node_result[2]})")


if __name__ == "__main__":
    main()
