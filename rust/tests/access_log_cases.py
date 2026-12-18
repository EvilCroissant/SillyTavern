"""Compare first-connection access logs with develop."""

import re
import shutil
import time
from pathlib import Path


def compare_access_log(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, running

    folder = temp / "access-log-parity"
    folder.mkdir()
    installed = folder / "rust-app"
    installed.mkdir()
    for asset in ("default", "public"):
        (installed / asset).symlink_to(ROOT / asset, target_is_directory=True)
    binary = installed / Path(rust_args[0]).name
    shutil.copy2(rust_args[0], binary)
    bundle = rust_args[rust_args.index("--bundle") + 1]
    config = folder / "config.yaml"
    shutil.copyfile(baseline / "default/config.yaml", config)
    expected = [
        "2000-01-01T00:00:00.000Z old address",
        "127.0.0.1 readiness",
        "127.0.0.1 (forwarded: 192.0.2.1) real address",
        "127.0.0.1 (forwarded: 192.0.2.3) forwarded address",
    ]
    timestamp = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z ")
    launch_env = env | {
        "SILLYTAVERN_HOSTWHITELIST_ENABLED": "true",
        "SILLYTAVERN_HOSTWHITELIST_HOSTS": '["127.0.0.1"]',
        "SILLYTAVERN_ENABLEFORWARDEDWHITELIST": "false",
        "SILLYTAVERN_LOGGING_ENABLEACCESSLOG": "true",
    }
    options = ["--listen", "--listenAddressIPv4", "127.0.0.1", "--enableIPv6", "false"]
    failures = 0
    for name, cwd in (("Node", baseline), ("Rust", installed)):
        data = folder / f"{name}-data"
        data.mkdir()
        (data / "access.log").write_text(expected[0] + "\n")
        if name == "Node":
            command = [*node_args[:2], "--configPath", config, "--dataRoot", data]
        else:
            command = [binary, "--configPath", config, "--dataRoot", data, "--bundle", bundle]

        with running(f"{name} access log", command + options, cwd, folder, launch_env,
                     ready_headers={"User-Agent": "readiness"}) as server:
            def request(agent, expected_status=200, **headers):
                status = server.send("GET", "/csrf-token", headers={"User-Agent": agent, **headers})[0]
                assert status == expected_status, (name, agent, status, expected_status)

            request("same peer")
            request("real address", **{"X-Real-IP": "192.0.2.1",
                                       "X-Forwarded-For": "192.0.2.2, 192.0.2.3"})
            request("repeat real address", **{"X-Real-IP": "192.0.2.1"})
            request("forwarded address", **{"X-Forwarded-For": "192.0.2.2, 192.0.2.3"})
            request("rejected host", 403, Host="not-allowed.invalid", **{"X-Real-IP": "192.0.2.4"})
            logfile = data / "access.log"
            deadline = time.monotonic() + 2
            while len(logfile.read_text().splitlines()) < len(expected) and time.monotonic() < deadline:
                time.sleep(0.02)
        first, *entries = logfile.read_text().splitlines()
        result = [first, *(timestamp.sub("", line) for line in entries)]
        if result == expected:
            print(f"PASS {name} preserves prior log entries and records accepted connections once", flush=True)
        else:
            failures += 1
            print(f"FAIL {name} access log: {result!r}", flush=True)

        launch_env_disabled = launch_env | {"SILLYTAVERN_LOGGING_ENABLEACCESSLOG": "false"}
        with running(f"{name} access log disabled", command + options, cwd, folder, launch_env_disabled,
                     ready_headers={"X-Real-IP": "192.0.2.5"}):
            pass
        if logfile.read_text().splitlines() == [first, *entries]:
            print(f"PASS {name} honors the access logging toggle", flush=True)
        else:
            failures += 1
            print(f"FAIL {name} wrote entries with access logging disabled", flush=True)
    return bool(failures)
