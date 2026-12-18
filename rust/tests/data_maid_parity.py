"""Compare Data Maid reports and cleanup behavior against the Node server."""

from contextlib import ExitStack
import hashlib
import json
import os
import re
from urllib.parse import urlencode


PREFIX = "/api/data-maid/"
MTIME = 1_700_000_000


def compare_data_maid(node, rust, node_data, rust_data):
    from parity import difference, snapshot

    clients = (node, rust)
    profiles = [data / "default-user" for data in (node_data, rust_data)]
    active_chat = [
        {"chat_metadata": {"chat_backgrounds": ["user/images/nested/retained%20wall.png"],
                           "attachments": [{"url": "user/files/attached.txt"}]}},
        {"extra": {"file": {"url": "user/files/in-message.txt"},
                   "media": [{"url": "user/images/in-message.png"}]}},
    ]
    chat = ("invalid JSON line\n" + "\n".join(map(json.dumps, active_chat))).encode()
    loose = {
        "images": {"user/images/nested/orphan.png": b"orphan image"},
        "files": {"user/files/a-orphan.txt": b"first orphan", "user/files/z-orphan.txt": b"second orphan"},
        "chats": {"chats/Data Maid Orphan/unused.jsonl": b"{}\n"},
        "groupChats": {"group chats/datamaid-unused.jsonl": b"{}\n"},
        "avatarThumbnails": {"thumbnails/avatar/datamaid-avatar.png": b"avatar thumb"},
        "backgroundThumbnails": {"thumbnails/bg/datamaid-background.png": b"background thumb"},
        "personaThumbnails": {"thumbnails/persona/datamaid-persona.png": b"persona thumb"},
        "chatBackups": {"backups/chat_datamaid_unused.jsonl": b"{}\n"},
        "settingsBackups": {"backups/settings_default-user_datamaid.json": b"{}"},
    }
    retained = {
        "characters/Data Maid Fixture.png": b"associated character",
        "chats/Data Maid Fixture/live.jsonl": chat,
        "groups/datamaid-active.json": b'{"chats":["datamaid-active"]}',
        "group chats/datamaid-active.jsonl": b"{}\n",
        "user/images/nested/retained wall.png": b"retained background",
        "user/images/in-message.png": b"retained image",
        "user/files/attached.txt": b"retained attachment",
        "user/files/in-message.txt": b"retained message file",
        "backups/settings_other_datamaid.json": b"{}",
    }
    fixtures = retained | {path: data for files in loose.values() for path, data in files.items()}
    with ExitStack() as cleanup:
        for profile in profiles:
            for path, data in fixtures.items():
                target = profile / path
                missing = []
                directory = target.parent
                while not directory.exists():
                    missing.append(directory)
                    directory = directory.parent
                for directory in reversed(missing):
                    directory.mkdir()
                    cleanup.callback(directory.rmdir)
                with target.open("xb") as output:
                    cleanup.callback(target.unlink, missing_ok=True)
                    output.write(data)
                os.utime(target, (MTIME, MTIME))
        return compare_data_maid_cases(clients, profiles, loose, retained, snapshot, difference)


def compare_data_maid_cases(clients, profiles, loose, retained, snapshot, difference):
    passed = failed = 0

    def check(label, responses, code, normalize=None, expected=None):
        nonlocal passed, failed
        actual = [snapshot(response) for response in responses]
        if normalize is not None:
            actual = [normalize(reply, profile) for reply, profile in zip(actual, profiles)]
        left, right = actual
        if left["status"] != code:
            failed += 1
            print(f"FAIL Data Maid {label}: expected status {code}, got {left['status']}")
        elif left != right:
            failed += 1
            print(f"FAIL Data Maid {label}: {difference(left, right)}")
        elif expected is not None and left["body"] != expected:
            failed += 1
            print(f"FAIL Data Maid {label}: unexpected body {left['body']}")
        else:
            passed += 1
            print(f"PASS Data Maid {label}")

    def send(method, route, payloads=None, queries=None, headers=None):
        responses = []
        for index, client in enumerate(clients):
            path = PREFIX + route
            if queries is not None:
                path += "?" + urlencode(queries[index], doseq=True)
            kwargs = {}
            if payloads is not None:
                kwargs["body"] = payloads[index]
            if headers is not None:
                kwargs["headers"] = headers[index]
            responses.append(client.send(method, path, **kwargs))
        return responses

    expected_report = {}
    for category, files in loose.items():
        records = []
        for path, data in files.items():
            parts = path.split("/")
            record = {"name": parts[-1], "hash": path, "size": len(data), "mtime": MTIME * 1000}
            if category in ("images", "chats"):
                record["parent"] = parts[-2]
            records.append(record)
        expected_report[category] = records
    retained_names = {path.rsplit("/", 1)[-1] for path in retained}

    def normalize_report(reply, profile):
        body = reply["body"]
        if not isinstance(body, dict) or not isinstance(body.get("report"), dict):
            return reply
        token = body.get("token")
        if isinstance(token, str):
            body["token"] = bool(re.fullmatch(r"[0-9a-f]{64}", token))
        for category, records in body["report"].items():
            if category not in loose:
                continue
            files = loose[category]
            fixtures = {hashlib.sha256(str(profile / path).encode()).hexdigest(): path for path in files}
            names = {entry["name"] for entry in expected_report[category]}
            observed = []
            for record in records:
                if record["name"] in names or record["name"] in retained_names:
                    record["hash"] = fixtures.get(record["hash"], "<incorrect hash>")
                    observed.append(record)
            body["report"][category] = observed
        return reply

    first = send("POST", "report")
    check("report finds nine categories and excludes referenced files", first, 200, normalize_report,
          expected={"token": True, "report": expected_report})
    try:
        reports = [json.loads(response[2]) for response in first]
        tokens = [report["token"] for report in reports]
        hashes = [next(entry["hash"] for entry in report["report"]["files"] if entry["name"] == "a-orphan.txt")
                  for report in reports]
    except (KeyError, StopIteration, TypeError, ValueError):
        print("FAIL Data Maid report did not return token and orphan attachment hash")
        return True
    queries = [dict(token=token, hash=digest) for token, digest in zip(tokens, hashes)]
    check("preview rejects a missing token", send("GET", "view", queries=[{"hash": "unknown"}] * 2), 400)
    check("preview rejects an unrecognized token", send("GET", "view", queries=[{"token": "unknown", "hash": "unknown"}] * 2), 403)
    check("preview rejects a hash outside the report", send("GET", "view", queries=[{"token": token, "hash": "unknown"} for token in tokens]), 404)
    preview = send("GET", "view", queries=queries)
    check("preview returns the original bytes and media type", preview, 200, expected="first orphan")
    check("preview honors HEAD", send("HEAD", "view", queries=queries), 200, expected="")
    tag = preview[0][1].get("ETag")
    if tag and preview[1][1].get("ETag") == tag:
        conditional = [{"If-None-Match": tag}] * 2
        check("preview honors conditional requests", send("GET", "view", queries=queries, headers=conditional),
              304, expected="")
    else:
        failed += 1
        print("FAIL Data Maid preview: expected the Node ETag from both servers")
    check("delete rejects an empty hash list", send("POST", "delete", [{"token": token, "hashes": []} for token in tokens]), 400)
    check("delete rejects a nonstring token", send("POST", "delete", [{"token": 17, "hashes": [digest]} for digest in hashes]), 403)
    delete = [dict(token=token, hashes=[digest, "unknown", digest]) for token, digest in zip(tokens, hashes)]
    check("delete ignores unknown and already-deleted hashes", send("POST", "delete", delete), 204)
    check("preview reports a deleted file missing", send("GET", "view", queries=queries), 404)
    for profile in profiles:
        if (profile / "user/files/a-orphan.txt").exists() or any(
            (profile / path).read_bytes() != data for path, data in retained.items()
        ):
            failed += 1
            print("FAIL Data Maid cleanup modified the wrong files")
    second = send("POST", "report")
    try:
        second_tokens = [json.loads(response[2])["token"] for response in second]
    except (KeyError, TypeError, ValueError):
        print("FAIL Data Maid second report did not return a token")
        return True
    check("new report invalidates the previous token", send("POST", "finalize", [{"token": token} for token in tokens]), 403)
    check("finalize rejects an absent token", send("POST", "finalize", [{}] * 2), 400)
    check("finalize coerces a nonstring token", send("POST", "finalize", [{"token": 17}] * 2), 403)
    finalize = [{"token": token} for token in second_tokens]
    check("finalize releases the current token", send("POST", "finalize", finalize), 204)
    check("finalize rejects token reuse", send("POST", "finalize", finalize), 403)
    print(f"{passed}/{passed + failed} Data Maid cases matched")
    return bool(failed)
