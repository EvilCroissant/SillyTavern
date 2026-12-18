"""Compare HTTP responses from the Node baseline and the Rust server."""

import argparse
import base64
import copy
import gzip
import hashlib
import http.cookiejar
import http.server
import io
import json
import os
from pathlib import Path
import re
import shutil
import socket
import ssl
import subprocess
import struct
import tempfile
import threading
import time
from contextlib import contextmanager
from email.utils import parsedate_to_datetime
from urllib import error, request
from urllib.parse import parse_qsl, quote, unquote, urlencode, urlsplit
from zipfile import ZIP_DEFLATED, ZipFile
import zlib

from cors_proxy_cases import compare_cors_proxy
from data_maid_parity import compare_data_maid
from horde_image_cases import compare_horde_images
from model_metadata_cases import compare_model_metadata
from novelai_image_cases import compare_novelai_images


ROOT = Path(__file__).resolve().parents[2]
NO_BODY = object()
HEADERS = ("content-type", "location", "x-chat-file-exists", "cache-control",
           "content-encoding", "x-content-type-options", "x-frame-options", "content-disposition",
           "access-control-allow-origin", "access-control-allow-headers", "access-control-allow-methods",
           "access-control-allow-credentials", "access-control-expose-headers", "access-control-max-age",
           "www-authenticate", "retry-after", "x-supports-tokenization")


class NoRedirect(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Server:
    def __init__(self, port, ssl_context=None, host="127.0.0.1"):
        scheme = "https" if ssl_context else "http"
        authority = f"[{host}]" if ":" in host else host
        self.url = f"{scheme}://{authority}:{port}"
        self.port = port
        handlers = [request.ProxyHandler({}), NoRedirect(),
                    request.HTTPCookieProcessor(http.cookiejar.CookieJar())]
        if ssl_context:
            handlers.append(request.HTTPSHandler(context=ssl_context))
        self.opener = request.build_opener(*handlers)
        self.csrf = None

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
        return self.process.wait(timeout=5)

    def send(self, method, path, body=NO_BODY, headers=None, csrf=True):
        headers = dict(headers or {})
        if self.csrf and csrf and method == "POST":
            headers["X-CSRF-Token"] = self.csrf
        if body is NO_BODY:
            data = None
        else:
            headers.setdefault("Content-Type", "application/json")
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
        try:
            response = self.opener.open(request.Request(self.url + path, data, headers, method=method), timeout=20)
        except error.HTTPError as failure:
            response = failure
        with response:
            self.last_reason = response.reason
            return response.status, response.headers, response.read()


def git(*args):
    return subprocess.check_output(["git", "-C", ROOT, *args], text=True).strip()


@contextmanager
def reference(directory, revision, node_modules):
    git("worktree", "add", "--detach", str(directory), revision)
    dependencies = directory / "node_modules"
    try:
        if node_modules is None:
            subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=directory, check=True)
        else:
            shutil.copytree(node_modules, dependencies, symlinks=True)
        yield directory
    finally:
        try:
            if dependencies.exists():
                shutil.rmtree(dependencies)
        finally:
            git("worktree", "remove", str(directory))


@contextmanager
def extension_git_http(project_root):
    class GitHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.git()

        def do_POST(self):
            self.git()

        def log_message(self, *args):
            pass

        def git(self):
            url = urlsplit(self.path)
            size = int(self.headers.get("Content-Length", "0"))
            env = os.environ | {
                "GIT_PROJECT_ROOT": str(project_root),
                "GIT_HTTP_EXPORT_ALL": "1",
                "REQUEST_METHOD": self.command,
                "PATH_INFO": unquote(url.path),
                "QUERY_STRING": url.query,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "CONTENT_LENGTH": str(size),
                "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
                "REMOTE_ADDR": "127.0.0.1",
            }
            output = subprocess.run(["git", "http-backend"], env=env,
                                    input=self.rfile.read(size), capture_output=True)
            head, separator, body = output.stdout.partition(b"\r\n\r\n")
            if not separator or output.returncode:
                self.send_error(500, "git-http-backend failed")
                return
            headers = [line.decode().split(": ", 1) for line in head.split(b"\r\n")]
            status = next((int(value.split(" ", 1)[0]) for name, value in headers if name == "Status"), 200)
            self.send_response(status)
            for name, value in headers:
                if name.lower() not in ("status", "content-length"):
                    self.send_header(name, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), GitHandler) as listener:
        worker = threading.Thread(target=listener.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{listener.server_port}"
        finally:
            listener.shutdown()
            worker.join()


def git_fixture(directory, name, manifest=None):
    work = directory / name
    work.mkdir()

    def run(*args, cwd=work):
        return subprocess.check_output(["git", "-C", cwd, *args], stderr=subprocess.STDOUT, text=True).strip()

    run("init", "--initial-branch=main")
    run("config", "user.name", "Parity Fixture")
    run("config", "user.email", "fixture@example.invalid")

    def commit(message, manifest, source):
        (work / "manifest.json").write_text(json.dumps(manifest))
        (work / "index.js").write_text(source)
        run("add", "--", "manifest.json", "index.js")
        run("commit", "-m", message)
        return run("rev-parse", "HEAD")

    manifest = {"version": "1.0.0", "author": None, "js": "index.js"} if manifest is None else manifest
    stable = commit("Initial manifest", manifest, "export const fixture = 1;\n")
    run("switch", "-c", "preview")
    preview = commit("Preview manifest", {"version": "2.0.0", "display_name": "Preview"}, "export const fixture = 2;\n")
    run("switch", "main")
    remote = directory / f"{name}.git"
    run("clone", "--bare", work, remote)

    def advance():
        new = commit("Updated manifest", {"version": "1.1.0"}, "export const fixture = 3;\n")
        run("fetch", work, "main:main", cwd=remote)
        return new

    return stable, preview, advance


@contextmanager
def model_fixture():
    replies = {}
    trace = []
    lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def handle(self):
            try:
                super().handle()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def do_GET(self):
            self.serve()

        def do_POST(self):
            self.serve()

        def do_HEAD(self):
            self.serve()

        def do_OPTIONS(self):
            self.serve()

        def log_message(self, *args):
            pass

        def serve(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length)) if length else None
            values = {}
            for key in ("authorization", "content-type", "x-api-key", "api-key", "x-model-fixture", "http-referer",
                        "x-title", "x-fixture-key", "x-tenant", "accept-language", "anthropic-version", "anthropic-beta",
                        "x-goog-api-key"):
                if value := self.headers.get(key):
                    values[key] = value
            with lock:
                trace.append({"method": self.command, "path": self.path, "headers": values, "body": body})
            status, headers, reply = replies.get(self.path, (404, {}, b"fixture not found"))
            try:
                code, reason = status if isinstance(status, tuple) else (status, None)
                self.send_response(code, reason)
                for key, value in headers.items():
                    self.send_header(key, value)
                if isinstance(reply, tuple):
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    for chunk in reply:
                        if isinstance(chunk, float):
                            time.sleep(chunk)
                            continue
                        self.wfile.write(f"{len(chunk):X}\r\n".encode() + chunk + b"\r\n")
                        self.wfile.flush()
                    self.wfile.write(b"0\r\n\r\n")
                else:
                    if isinstance(reply, (dict, list)):
                        self.send_header("Content-Type", "application/json")
                        reply = json.dumps(reply, ensure_ascii=False).encode()
                    self.send_header("Content-Length", str(len(reply)))
                    self.end_headers()
                    if self.command != "HEAD":
                        self.wfile.write(reply)
            except (BrokenPipeError, ConnectionResetError):
                pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as listener:
        worker = threading.Thread(target=listener.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{listener.server_port}", replies, trace
        finally:
            listener.shutdown()
            worker.join()


@contextmanager
def https_upstream_fixture(directory, hosts):
    directory.mkdir()
    ca = directory / "ca.pem"
    ca_key = directory / "ca.key"
    leaf = directory / "leaf.pem"
    key = directory / "leaf.key"
    csr = directory / "leaf.csr"
    extensions = directory / "leaf.ext"
    extensions.write_text("basicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName="
                          + ",".join(f"DNS:{host}" for host in hosts) + "\n")

    def openssl(*args):
        subprocess.run(["openssl", *args], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=SillyTavern parity fixture CA", "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", ca_key, "-out", ca)
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", key, "-out", csr)
    openssl("x509", "-req", "-in", csr, "-CA", ca, "-CAkey", ca_key, "-CAcreateserial",
            "-out", leaf, "-days", "1", "-extfile", extensions)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(leaf, key)
    context.set_alpn_protocols(["http/1.1"])
    replies = {}
    trace = []

    class Quiet(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

    class Handler(Quiet):
        def do_GET(self):
            self.reply()

        def do_POST(self):
            self.reply()

        def do_DELETE(self):
            self.reply()

        def read_request_body(self):
            if self.headers.get("Transfer-Encoding", "").lower() != "chunked":
                return self.rfile.read(int(self.headers.get("Content-Length", "0")))
            chunks = []
            while True:
                size = int(self.rfile.readline().split(b";", 1)[0], 16)
                if size == 0:
                    while self.rfile.readline() not in (b"\r\n", b""):
                        pass
                    return b"".join(chunks)
                chunks.append(self.rfile.read(size))
                if self.rfile.read(2) != b"\r\n":
                    raise ValueError("Invalid chunk in fixture request")

        def reply(self):
            self.close_connection = True
            target = urlsplit(self.path)
            host = self.headers.get("Host")
            raw = self.read_request_body()
            content_type = self.headers.get("Content-Type", "")
            body = None
            if raw:
                text = raw.decode("utf-8")
                if content_type.startswith("application/json"):
                    body = json.loads(text)
                elif content_type.startswith("application/x-www-form-urlencoded"):
                    body = parse_qsl(text, keep_blank_values=True)
                else:
                    body = text
            trace_headers = {name: self.headers.get(name) for name in
                             ("authorization", "content-type", "referer", "x-goog-api-key",
                              "client-agent", "apikey")
                             if self.headers.get(name) is not None}
            if self.headers.get("Accept") == "application/json":
                trace_headers["accept"] = "application/json"
            record = {"host": host, "path": target.path, "query": parse_qsl(target.query, keep_blank_values=True),
                      "method": self.command, "headers": trace_headers, "body": body}
            trace.append(record)
            response = replies.get((host, target.path), (404, {}, b"fixture path missing"))
            code, headers, response = response(record) if callable(response) else response
            self.send_response(code)
            for name, value in headers.items():
                self.send_header(name, value)
            if isinstance(response, (dict, list)):
                self.send_header("Content-Type", "application/json")
                response = json.dumps(response, ensure_ascii=False).encode()
            self.send_header("Content-Length", str(len(response)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(response)

    class Proxy(Quiet):
        def do_CONNECT(self):
            self.close_connection = True
            if self.path not in [f"{host}:443" for host in hosts]:
                self.send_error(403)
                return
            self.send_response_only(200, "Connection established")
            self.end_headers()
            self.wfile.flush()
            try:
                with context.wrap_socket(self.connection, server_side=True) as tls:
                    tls.settimeout(15)
                    Handler(tls, self.client_address, self.server)
            except (OSError, TimeoutError):
                pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as listener:
        worker = threading.Thread(target=listener.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{listener.server_port}", ca, key, replies, trace
        finally:
            listener.shutdown()
            worker.join()


def server_command(args):
    """Use the native CLI syntax of each executable for shared scenarios."""
    if args[0] == "node":
        return args
    flags = {
        "--basicAuthMode": "--basic-auth-mode", "--browserLaunchEnabled": "--browser-launch-enabled",
        "--certPath": "--cert-path", "--configPath": "--config-path", "--corsProxy": "--cors-proxy",
        "--dataRoot": "--data-root", "--enableIPv4": "--enable-ipv4", "--enableIPv6": "--enable-ipv6",
        "--heartbeatInterval": "--heartbeat-interval", "--keyPassphrase": "--key-passphrase",
        "--keyPath": "--key-path", "--listenAddressIPv4": "--listen-address-ipv4",
        "--requestProxyBypass": "--request-proxy-bypass", "--requestProxyEnabled": "--request-proxy-enabled",
        "--requestProxyUrl": "--request-proxy-url",
    }
    return [flags.get(arg, arg) for arg in args]


@contextmanager
def running(name, args, cwd, temporary, env, ready_headers=None, ssl_context=None, host="127.0.0.1"):
    env = {"SILLYTAVERN_BROWSERLAUNCH_ENABLED": "false", **env}
    if args[:2] == ["node", "server.js"] and "--dataRoot" in args:
        compiled = cwd / "dist/_webpack"
        data_root = cwd / args[args.index("--dataRoot") + 1]
        cache = data_root / "_webpack"
        if compiled.is_dir() and not cache.exists():
            # Webpack can update its cache, so each data fixture needs a private copy.
            shutil.copytree(compiled, cache)
    if args[0] != "node":
        for key in ("EXTRA_CA_CERTS", "USE_ENV_PROXY"):
            if "NODE_" + key in env:
                env["SILLYTAVERN_" + key] = env.pop("NODE_" + key)
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family) as sock:
        sock.bind((host, 0))
        port = sock.getsockname()[1]
    log = temporary / f"{name}.log"
    with log.open("wb") as output:
        process = subprocess.Popen(server_command([*args, "--port", str(port)]), cwd=cwd, env=env,
                                   stdout=output, stderr=subprocess.STDOUT)
    try:
        server = Server(port, ssl_context, host)
        server.process = process
        server.log = log
        # A fresh worktree may need to compile the frontend before listening.
        deadline = time.monotonic() + 120
        while process.poll() is None and time.monotonic() < deadline:
            try:
                status, _, body = server.send("GET", "/csrf-token", headers=ready_headers)
                if status == 200:
                    server.csrf = json.loads(body)["token"]
                    break
            except (ConnectionError, TimeoutError, error.URLError):
                pass
            time.sleep(0.1)
        else:
            raise RuntimeError(f"{name} failed to start\n{log.read_text(errors='replace')[-4000:]}")
        yield server
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def snapshot(reply, ignore=()):
    status, raw_headers, body = reply
    headers = {name: raw_headers[name] for name in HEADERS if name in raw_headers}
    if headers.get("content-encoding") == "gzip":
        body = gzip.decompress(body)
    content_type = headers.get("content-type", "")
    if content_type.startswith("application/json") and body:
        body = json.loads(body)
        for record in body if isinstance(body, list) else (body,):
            if isinstance(record, dict):
                if status == 404 and isinstance(record.get("message"), str):
                    record["message"] = re.sub(
                        r"(?<=Source chat file: ).*?/default-user/", "<data>/default-user/", record["message"]
                    )
                if isinstance(record.get("json_data"), str):
                    try:
                        record["json_data"] = json.loads(record["json_data"])
                    except json.JSONDecodeError:
                        pass
                    if isinstance(record["json_data"], dict):
                        for name in ("chat", "create_date"):
                            if name in ignore:
                                replace_dynamic_field(record["json_data"], name)
                for name in ignore:
                    replace_dynamic_field(record, name)
    elif len(body) > 512:
        body = {"length": len(body), "sha256": hashlib.sha256(body).hexdigest()}
    else:
        body = body.decode(errors="replace")
    return {"status": status, "headers": headers, "body": body}


def session_cookie_snapshot(headers):
    cookies = []
    for raw in headers.get_all("Set-Cookie", []):
        name_value, *attributes = raw.split("; ")
        name, _, value = name_value.partition("=")
        normalized = []
        for attribute in attributes:
            if attribute.startswith("expires="):
                expires = parsedate_to_datetime(attribute.removeprefix("expires=")).timestamp()
                expected = time.time() + 400 * 86_400
                attribute = "expires=400 days" if abs(expires - expected) < 5 else "expires=unexpected"
            normalized.append(attribute)
        cookies.append({"name": name, "present": bool(value), "attributes": normalized})
    return cookies


def replace_dynamic_field(record, name):
    if name not in record:
        return
    value = record[name]
    patterns = {
        "token": r"[a-f0-9]{64}",
        "chat": r"^(.+) - \d{4}-\d{2}-\d{2}@\d{2}h\d{2}m\d{2}s\d{3}ms(?: imported)?$",
        "create_date": r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z",
        "send_date": r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z",
    }
    if name in patterns:
        match = re.fullmatch(patterns[name], value) if isinstance(value, str) else None
        record[name] = match.group(1) if match and name == "chat" else bool(match)
    else:
        record[name] = "number" if type(value) in (int, float) else type(value).__name__


def difference(node, rust, path="response"):
    if type(node) is type(rust) and isinstance(node, dict):
        for key in sorted(node.keys() | rust.keys()):
            if key not in node or key not in rust:
                return f"{path}.{key}: present in {'Node' if key in node else 'Rust'} only"
            if node[key] != rust[key]:
                return difference(node[key], rust[key], f"{path}.{key}")
    if type(node) is type(rust) and isinstance(node, list) and len(node) == len(rust):
        for index, (left, right) in enumerate(zip(node, rust)):
            if left != right:
                return difference(left, right, f"{path}[{index}]")
    return f"{path}: Node {repr(node)[:100]}, Rust {repr(rust)[:100]}"


def multipart_form(fields, upload=None, filename="avatar.png", content_type="image/png"):
    boundary = "parity-fixture"
    parts = [f'--{boundary}\r\nContent-Disposition: form-data; name="{key}"\r\n\r\n{value}\r\n'.encode()
             for key, value in fields]
    if upload is not None:
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="avatar"; '
                     f'filename="{filename}"\r\nContent-Type: {content_type}\r\n\r\n'.encode())
        parts.extend((upload, b"\r\n"))
    parts.append(f"--{boundary}--\r\n".encode())
    return b"".join(parts), {"Content-Type": f"multipart/form-data; boundary={boundary}"}


def archive_fixture(entries):
    output = io.BytesIO()
    with ZipFile(output, "w", compression=ZIP_DEFLATED) as archive:
        for name, data in entries.items():
            archive.writestr(name, data if isinstance(data, bytes) else json.dumps(data))
    return output.getvalue()


def image_fixture(width, height, color):
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    pixels = (b"\0" + color * width) * height
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


def seed_embedding_fixture(data_root):
    """An ONNX Gather graph maps three token IDs to two-dimensional vectors."""
    def varint(value):
        if value < 128:
            return bytes([value])
        return bytes([(value & 127) | 128]) + varint(value >> 7)

    def field(number, value):
        if isinstance(value, int):
            return varint(number << 3) + varint(value)
        if isinstance(value, str):
            value = value.encode()
        return varint((number << 3) | 2) + varint(len(value)) + value

    def tensor_info(name, dtype, dimensions):
        shape = b"".join(field(1, field(1 if isinstance(dim, int) else 2, dim)) for dim in dimensions)
        return field(1, name) + field(2, field(1, field(1, dtype) + field(2, shape)))

    graph_node = (field(1, "table") + field(1, "input_ids") +
                  field(2, "last_hidden_state") + field(4, "Gather"))
    table = (field(1, 3) + field(1, 2) + field(2, 1) + field(8, "table") +
             field(9, struct.pack("<6f", 0, 1, 1, 0, 0, 1)))
    graph = (field(1, graph_node) + field(2, "embedding_fixture") + field(5, table) +
             field(11, tensor_info("input_ids", 7, (1, "sequence"))) +
             field(12, tensor_info("last_hidden_state", 1, (1, "sequence", 2))))
    model_path = data_root / "_cache/fixture/embedding"
    (model_path / "onnx").mkdir(parents=True)
    (model_path / "onnx/model_quantized.onnx").write_bytes(
        field(1, 8) + field(7, graph) + field(8, field(2, 13)))
    for name, value in {
        "config.json": {"model_type": "bert"},
        "tokenizer_config.json": {"tokenizer_class": "BertTokenizer", "model_max_length": 8,
                                  "unk_token": "[UNK]", "pad_token": "[UNK]"},
        "tokenizer.json": {"version": "1.0", "added_tokens": [], "normalizer": None,
                           "post_processor": None, "decoder": None,
                           "pre_tokenizer": {"type": "Whitespace"},
                           "model": {"type": "WordPiece", "unk_token": "[UNK]",
                                     "continuing_subword_prefix": "##", "max_input_chars_per_word": 100,
                                     "vocab": {"[UNK]": 0, "first": 1, "second": 2}}},
    }.items():
        (model_path / name).write_text(json.dumps(value))


def compare(node, rust, snapshot_path, lazy_characters, node_data, rust_data):
    count = failures = 0
    baseline = {}

    def check(name, method, path, body=NO_BODY, *, status=200, expected=NO_BODY,
              ignore=(), headers=None, csrf=True):
        nonlocal count, failures
        count += 1
        left, right = (snapshot(server.send(method, path, body, headers, csrf), ignore)
                       for server in (node, rust))
        baseline[name] = left
        if left["status"] != status or expected is not NO_BODY and left["body"] != expected:
            print(f"FAIL {name}: unexpected baseline {left}", flush=True)
            failures += 1
        elif left != right or (name == "csrf token" and left["body"] != {"token": True}):
            print(f"FAIL {name}: {difference(left, right)}", flush=True)
            failures += 1
        else:
            print(f"PASS {name}", flush=True)

    def check_pair(name, method, path, bodies, *, status=200, expected=NO_BODY,
                   normalize=None):
        nonlocal count, failures
        count += 1
        replies = [snapshot(server.send(method, path, body))
                   for server, body in zip((node, rust), bodies)]
        normalized = [normalize(reply) if normalize else reply for reply in replies]
        left, right = normalized
        baseline[name] = left
        if left["status"] != status or expected is not NO_BODY and left["body"] != expected:
            print(f"FAIL {name}: unexpected baseline {left}", flush=True)
            failures += 1
        elif left != right:
            print(f"FAIL {name}: {difference(left, right)}", flush=True)
            failures += 1
        else:
            print(f"PASS {name}", flush=True)
        return replies

    def check_avatar_size(label, path, dimensions):
        nonlocal count, failures
        count += 1
        for name, server in (("Node", node), ("Rust", rust)):
            code, _, data = server.send("GET", path)
            found = struct.unpack(">II", data[16:24]) if data.startswith(b"\x89PNG\r\n\x1a\n") and len(data) >= 24 else None
            if code != 200 or found != dimensions:
                failures += 1
                print(f"FAIL {label}: {name} status {code}, dimensions {found}, expected {dimensions}", flush=True)
                return
        print(f"PASS {label}", flush=True)

    def check_import(name, path, fields, upload, expected, *, status=200, group=False):
        nonlocal count, failures
        count += 1
        form, headers = multipart_form(fields, upload, "test-chat", "application/octet-stream")
        replies = []
        for server in (node, rust):
            response = snapshot(server.send("POST", path, form, headers))
            body = response["body"]
            if isinstance(body, dict) and (group and isinstance(body.get("res"), str) or body.get("res") is True):
                filename = body["res"] + ".jsonl" if group else next(iter(body.get("fileNames", [])), None)
                if filename:
                    date = r"\d{4}-\d{2}-\d{2}@\d{2}h\d{2}m\d{2}s\d{3}ms"
                    pattern = date + r"\.jsonl" if group else "Character - " + date + r" imported\.jsonl"
                    response["valid_filename"] = re.fullmatch(pattern, filename) is not None
                    body["res"] = True
                    if "fileNames" in body:
                        body["fileNames"] = ["<imported>"]
                    response["chat"] = snapshot(
                        server.send("POST", "/api/chats/group/get" if group else "/api/chats/get",
                                    {"id": filename.removesuffix(".jsonl")} if group else
                                    {"avatar_url": "default_Seraphina.png", "file_name": filename}),
                        ("send_date",) if isinstance(expected, list)
                        and any(record.get("send_date") is True for record in expected) else (),
                    )
            replies.append(response)
        left, right = replies
        baseline[name] = left
        chat = left.get("chat", {})
        result = chat.get("body", left["body"])
        if left["status"] != status or left.get("valid_filename", True) is not True or result != expected:
            failures += 1
            print(f"FAIL {name}: unexpected baseline {left}", flush=True)
        elif left != right:
            failures += 1
            print(f"FAIL {name}: {difference(left, right)}", flush=True)
        else:
            print(f"PASS {name}", flush=True)

    def normalize_folder_ids(reply):
        result = copy.deepcopy(reply)
        body = result["body"]

        def normalize(value):
            if isinstance(value, dict):
                for key, child in value.items():
                    if key == "id":
                        value[key] = "<folder-id>"
                    else:
                        normalize(child)
            elif isinstance(value, list):
                for child in value:
                    normalize(child)

        normalize(body)
        if isinstance(body, dict) and isinstance(body.get("imageFolderMap"), dict):
            body["imageFolderMap"] = {
                filename: ["<folder-id>" for _ in ids]
                for filename, ids in body["imageFolderMap"].items()
            }
        return result

    def normalize_image_metadata(reply):
        result = copy.deepcopy(reply)

        def normalize(value):
            if isinstance(value, dict):
                for key, child in value.items():
                    if key in ("mtime", "addedTimestamp"):
                        value[key] = "<timestamp>"
                    else:
                        normalize(child)
            elif isinstance(value, list):
                for child in value:
                    normalize(child)

        normalize(result["body"])
        return result

    check("home page", "GET", "/")
    check("fresh data directory rejects a non-whitelisted forwarded address", "GET", "/csrf-token",
          status=403, headers={"X-Forwarded-For": "192.0.2.49"})
    check("configured browser origin", "GET", "/version",
          headers={"Origin": "null"}, ignore=("gitBranch", "gitRevision", "commitDate", "isLatest"))
    check("unlisted browser origin", "GET", "/version",
          headers={"Origin": "https://unlisted.invalid"}, ignore=("gitBranch", "gitRevision", "commitDate", "isLatest"))
    check("CORS preflight reflects requested headers", "OPTIONS", "/api/settings/get", status=204,
          headers={"Origin": "null", "Access-Control-Request-Method": "POST",
                   "Access-Control-Request-Headers": "x-csrf-token, content-type"})
    check("frontend bundle", "GET", "/lib.js")
    check("frontend script", "GET", "/script.js")
    check("unknown asset", "GET", "/parity-missing.txt", status=404)
    check("unknown API", "POST", "/api/parity-missing", {}, status=404)
    for data in (node_data, rust_data):
        (data / "default-user/assets/parity-submission.svg").write_bytes(b"<svg/>")
    asset_url = "/assets/parity-submission.svg"
    check("user asset GET", "GET", asset_url, expected="<svg/>")
    check("user asset HEAD", "HEAD", asset_url, expected="")
    check("user asset POST", "POST", asset_url, expected="<svg/>")
    check("user asset POST requires CSRF", "POST", asset_url, status=403, csrf=False)

    image_bytes = image_fixture(5, 3, b"\x10\x20\x30")
    background_name = "Parity Background.png"
    background_upload, background_headers = multipart_form(
        [], image_bytes, background_name, "image/png")
    check("upload background", "POST", "/api/backgrounds/upload", background_upload,
          headers=background_headers, expected=background_name)
    check("list uploaded background", "POST", "/api/backgrounds/all")
    check("list background folders", "POST", "/api/backgrounds/folders", {},
          expected={"folders": [], "imageFolderMap": {}})
    background_relative = f"backgrounds/{background_name}"
    check_pair("filter image metadata by prefix", "POST", "/api/image-metadata/all",
               [{"prefix": background_relative}] * 2, normalize=normalize_image_metadata)
    check_pair("get one image metadata record", "POST", "/api/image-metadata",
               [{"path": background_relative, "type": "bg"}] * 2,
               normalize=normalize_image_metadata)
    check_pair("get image metadata in a batch", "POST", "/api/image-metadata",
               [{"paths": [background_relative, "../outside.png"], "type": "bg"}] * 2,
               normalize=normalize_image_metadata)

    created_folders = check_pair(
        "create virtual background folder", "POST", "/api/image-metadata/folders/create",
        [{"name": "Parity Folder"}] * 2,
        expected={"id": "<folder-id>", "name": "Parity Folder", "thumbnailFile": ""},
        normalize=normalize_folder_ids)
    folder_ids = [reply["body"].get("id") for reply in created_folders]
    count += 1
    if all(isinstance(folder_id, str) and re.fullmatch(
            r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}", folder_id)
           for folder_id in folder_ids):
        print("PASS virtual folder IDs are UUID v4", flush=True)
    else:
        failures += 1
        print(f"FAIL virtual folder IDs are UUID v4: {folder_ids}", flush=True)
    check_pair("list virtual background folders", "POST", "/api/image-metadata/folders/get",
               [{}] * 2,
               expected=[{"id": "<folder-id>", "name": "Parity Folder", "thumbnailFile": ""}],
               normalize=normalize_folder_ids)
    check_pair("assign background to folder", "POST", "/api/image-metadata/folders/assign",
               [{"id": folder_ids[0], "paths": [background_relative]},
                {"id": folder_ids[1], "paths": [background_relative]}],
               expected={"ok": True})
    check_pair("folder assignment appears in background listing", "POST", "/api/backgrounds/folders",
               [{}] * 2,
               expected={"folders": [{"id": "<folder-id>", "name": "Parity Folder", "thumbnailFile": ""}],
                         "imageFolderMap": {background_name: ["<folder-id>"]}},
               normalize=normalize_folder_ids)
    check_pair("set virtual folder thumbnail", "POST", "/api/image-metadata/folders/set-thumbnails",
               [{"updates": [{"id": folder_ids[0], "thumbnailFile": background_name}]},
                {"updates": [{"id": folder_ids[1], "thumbnailFile": background_name}]}],
               expected={"ok": True})
    check_pair("rename virtual background folder", "POST", "/api/image-metadata/folders/update",
               [{"id": folder_ids[0], "name": "Parity Collection"},
                {"id": folder_ids[1], "name": "Parity Collection"}],
               expected={"id": "<folder-id>", "name": "Parity Collection",
                         "thumbnailFile": background_name},
               normalize=normalize_folder_ids)
    check_pair("unassign background from folder", "POST", "/api/image-metadata/folders/unassign",
               [{"id": folder_ids[0], "paths": [background_relative]},
                {"id": folder_ids[1], "paths": [background_relative]}],
               expected={"ok": True})
    check_pair("delete virtual background folder", "POST", "/api/image-metadata/folders/delete",
               [{"id": folder_ids[0]}, {"id": folder_ids[1]}], expected={"ok": True})
    check_pair("virtual background folder deletion clears assignments", "POST",
               "/api/backgrounds/folders", [{}] * 2,
               expected={"folders": [], "imageFolderMap": {}})
    check("reject updating a missing virtual folder", "POST", "/api/image-metadata/folders/update",
          {"id": "missing-folder", "name": "Missing"}, status=404,
          expected={"error": "Folder 'missing-folder' not found."})
    check("clean up metadata with no orphans", "POST", "/api/image-metadata/cleanup",
          expected={"removed": [], "count": 0})
    renamed_background = "Parity Background Renamed.png"
    check("rename background", "POST", "/api/backgrounds/rename",
          {"old_bg": background_name, "new_bg": renamed_background}, expected="ok")
    check("list renamed background", "POST", "/api/backgrounds/all")
    check("delete background", "POST", "/api/backgrounds/delete",
          {"bg": renamed_background}, expected="ok")
    check("reject deleting a missing background", "POST", "/api/backgrounds/delete",
          {"bg": renamed_background}, status=400)

    image_base64 = base64.b64encode(image_bytes).decode()
    image_folder = "Parity Folder"
    image_name = "Parity Image.png"
    image_path = f"/user/images/{image_folder}/{image_name}"
    image_api = "/api/images"
    check("upload a user image to a folder", "POST", f"{image_api}/upload",
          {"image": image_base64, "format": "png", "filename": image_name, "ch_name": image_folder},
          expected={"path": image_path})
    check("list images by folder", "POST", f"{image_api}/list",
          {"folder": image_folder, "sortField": "name"}, expected=[image_name])
    check("reject image folder in URL and body", "POST", f"{image_api}/list/{image_folder.replace(' ', '%20')}",
          {"folder": "Another Folder"}, status=400,
          expected={"error": "Folder specified in both URL and body"})
    check("list user image folders", "POST", f"{image_api}/folders", {}, expected=[image_folder])
    check("delete URL-encoded user image path", "POST", f"{image_api}/delete",
          {"path": image_path.replace(" ", "%20")}, expected="OK")
    check("list deleted user image", "POST", f"{image_api}/list",
          {"folder": image_folder}, expected=[])

    avatar_name = "Parity Persona.png"
    avatar_upload, avatar_headers = multipart_form(
        [("overwrite_name", avatar_name)], image_bytes, "avatar.png", "image/png")
    check("upload and overwrite a persona avatar", "POST", "/api/avatars/upload",
          avatar_upload, headers=avatar_headers, expected={"path": avatar_name})
    check_avatar_size("generated persona thumbnail dimensions",
                      f"/thumbnail?{urlencode({'type': 'persona', 'file': avatar_name})}", (96, 144))
    crop = urlencode({"crop": json.dumps({"x": 0, "y": 0, "width": 5, "height": 3, "want_resize": True})})
    cropped_avatar, cropped_headers = multipart_form(
        [("overwrite_name", avatar_name)], image_bytes, "avatar.png", "image/png")
    check("overwrite persona avatar with crop", "POST", f"/api/avatars/upload?{crop}",
          cropped_avatar, headers=cropped_headers, expected={"path": avatar_name})
    thumbnail_paths = [directory / f"default-user/thumbnails/persona/{avatar_name}"
                       for directory in (node_data, rust_data)]
    count += 1
    if any(path.exists() for path in thumbnail_paths):
        failures += 1
        print("FAIL persona overwrite invalidates the cached thumbnail", flush=True)
    else:
        print("PASS persona overwrite invalidates the cached thumbnail", flush=True)
    check_avatar_size("cropped persona avatar dimensions",
                      f"/User%20Avatars/{quote(avatar_name)}", (512, 768))
    check_avatar_size("regenerated persona thumbnail dimensions",
                      f"/thumbnail?{urlencode({'type': 'persona', 'file': avatar_name})}", (96, 144))
    check("delete persona avatar", "POST", "/api/avatars/delete", {"avatar": avatar_name},
          expected={"result": "ok"})
    check("deleted persona avatar is not served", "GET",
          f"/User%20Avatars/{quote(avatar_name)}", status=404)
    check("csrf token", "GET", "/csrf-token", ignore=("token",))
    count += 1
    replies = [Server(server.port).send("GET", "/csrf-token") for server in (node, rust)]
    left, right = (snapshot(reply, ("token",)) | {"cookies": session_cookie_snapshot(reply[1])}
                   for reply in replies)
    expected_attributes = ["path=/", "expires=400 days", "samesite=lax", "httponly"]
    if (left != right or len(left["cookies"]) != 2
            or any(cookie["attributes"] != expected_attributes or not cookie["present"]
                   for cookie in left["cookies"])):
        failures += 1
        print(f"FAIL fresh CSRF session cookies: {difference(left, right)}", flush=True)
    else:
        print("PASS fresh CSRF session cookies", flush=True)
    check("csrf required", "POST", "/api/ping", {}, status=403, csrf=False)
    check("ping", "POST", "/api/ping", {}, status=204)
    check("version", "GET", "/version", ignore=("gitBranch", "gitRevision", "commitDate", "isLatest"))
    check("current user", "GET", "/api/users/me", ignore=("created",))
    check("settings", "POST", "/api/settings/get", {})
    check("gzip settings save", "POST", "/api/settings/save",
          gzip.compress(b'{"username":"Parity fixture"}'), headers={"Content-Encoding": "gzip"})
    check("saved settings", "POST", "/api/settings/get", {})
    check("create settings snapshot", "POST", "/api/settings/make-snapshot", {}, status=204)
    count += 1
    try:
        for server in (node, rust):
            status, _, content = server.send("POST", "/api/settings/get-snapshots", {})
            if status != 200:
                raise ValueError(f"snapshot list status {status}")
            entries = json.loads(content)
            if not entries:
                raise ValueError("snapshot list is empty")
            for entry in entries:
                if (not re.fullmatch(r"settings_default-user_\d{8}-\d{6}\.json", entry["name"])
                        or type(entry["date"]) not in (int, float) or type(entry["size"]) is not int):
                    raise ValueError("unexpected snapshot metadata")
            latest = max(entries, key=lambda entry: entry["name"])
            status, _, content = server.send("POST", "/api/settings/load-snapshot", {"name": latest["name"]})
            if status != 200 or len(content) != latest["size"] or json.loads(content) != {"username": "Parity fixture"}:
                raise ValueError("latest snapshot did not preserve the saved settings")
    except (KeyError, TypeError, ValueError) as failure:
        print(f"FAIL list settings snapshots: {failure}", flush=True)
        failures += 1
    else:
        print("PASS list settings snapshots", flush=True)
    check("invalid settings snapshot", "POST", "/api/settings/load-snapshot",
          {"name": "invalid.json"}, status=400)
    check("missing settings snapshot", "POST", "/api/settings/restore-snapshot",
          {"name": "settings_default-user_missing.json"}, status=404)
    fixture_name = "settings_default-user_20260101-000000.json"
    for data_root in (node_data, rust_data):
        fixture = data_root / "default-user/backups" / fixture_name
        fixture.write_text('{"username":"From snapshot"}')
    check("load settings snapshot", "POST", "/api/settings/load-snapshot", {"name": fixture_name})
    check("restore settings snapshot", "POST", "/api/settings/restore-snapshot",
          {"name": fixture_name}, status=204)
    check("settings after snapshot restore", "POST", "/api/settings/get", {})
    check("quick replies", "POST", "/api/quick-replies/list", {})
    check("characters", "POST", "/api/characters/all", {}, ignore=("date_added",))
    if lazy_characters:
        check("priority characters", "POST", "/api/characters/all",
              {"priorityAvatars": ["default_Seraphina.png"]}, ignore=("date_added",))
        check("remaining characters", "POST", "/api/characters/all",
              {"excludeAvatars": ["default_Seraphina.png"]})
        check("no priority characters found", "POST", "/api/characters/all",
              {"priorityAvatars": ["missing.png"]})
    check("character detail", "POST", "/api/characters/get", {"avatar_url": "default_Seraphina.png"},
          ignore=("date_added",))
    for card_format in ("json", "png"):
        check(f"export default character as {card_format}", "POST", "/api/characters/export",
              {"avatar_url": "default_Seraphina.png", "format": card_format})
    def import_card(label, file_type, data, preserved=None, status=200):
        fields = [("file_type", file_type)]
        if preserved is not None:
            fields.append(("preserved_name", preserved))
        body, headers = multipart_form(fields, data, f"character.{file_type}", "application/octet-stream")
        check(label, "POST", "/api/characters/import", body, headers=headers, status=status)

    import_card("import legacy JSON character", "json", b'{"name":"Imported JSON","description":"Legacy text","creator_notes":"Creator\'s notes go here.Keep this."}')
    import_card("import Gradio JSON character", "json",
                b'{"char_name":"Imported Gradio","char_persona":"Persona","char_greeting":"Greeting"}')
    import_card("import YAML character", "yaml", b"name: Imported YAML\ncontext: Description\ngreeting: Hello\n")
    import_card("import PNG character", "png", (ROOT / "default/content/default_Seraphina.png").read_bytes(),
                "Imported PNG.png")
    card = {"spec": "chara_card_v2", "spec_version": "2.0", "chat": "private-chat",
            "data": {"name": "Risu Import", "extensions": {"fav": True, "risuai": {
                "emotions": [["happy", "dGVzdCBzcHJpdGU="]], "exported": True,
            }}}}
    import_card("import Risu character sprite", "json", json.dumps(card).encode())
    check("imported Risu sprite bytes", "GET", "/characters/Risu%20Import/happy.png")
    for name in ("Imported JSON", "Imported Gradio", "Imported YAML", "Imported PNG", "Risu Import"):
        check(f"read {name}", "POST", "/api/characters/get", {"avatar_url": f"{name}.png"},
              ignore=("date_added", "create_date", "chat"))
    import_card("reject unrecognized character JSON", "json", b'{"unknown":true}', status=400)
    import_card("reject invalid character PNG", "png", b"not a PNG")
    import_card("reject missing character upload", "json", None, status=400)
    icon = image_fixture(7, 11, b"\x9a\x42\x6f")
    charx = archive_fixture({
        "card.json": {"spec": "chara_card_v3", "spec_version": "3.0", "data": {
            "name": "CharX Import", "assets": [
                {"type": "icon", "name": "alt", "uri": "embedded://assets/alt.png"},
                {"type": "icon", "name": "main", "uri": "embeded://assets/icon.png"},
                {"type": "emotion", "name": "Very Happy.png", "uri": "__asset:assets/icon.png"},
                {"type": "background", "name": "Night Hall", "uri": "embedded://assets/icon.png"},
                {"type": "misc", "name": "Gallery Pic", "uri": "embedded://assets/icon.png"},
            ],
        }},
        "assets/icon.png": icon,
        "assets/alt.png": image_fixture(3, 3, b"\x10\x20\x30"),
    })
    import_card("import CharX character archive", "charx", b"prefix" + charx)
    check("read CharX character", "POST", "/api/characters/get", {"avatar_url": "CharX Import.png"},
          ignore=("date_added", "create_date", "chat"))
    check_avatar_size("CharX main avatar selection", "/characters/CharX%20Import.png", (7, 11))
    check("CharX expression asset", "GET", "/characters/CharX%20Import/very-happy.png")
    check("CharX background asset", "GET", "/characters/CharX%20Import/backgrounds/night_hall.png")
    check("CharX gallery asset", "GET", "/user/images/CharX%20Import/gallery_pic.png")
    byaf = archive_fixture({
        "manifest.json": {"characters": ["character/card.json"], "scenarios": ["scenario.json"],
                          "author": {"name": "Fixture"} },
        "character/card.json": {"name": "BYAF Import", "displayName": "Archive Card",
                                "persona": "Hi {user}.", "loreItems": [{"key": "a,b", "value": "{character}"}],
                                "images": [{"path": "main.png"}, {"path": "alt.png", "label": "Other"}]},
        "character/main.png": icon,
        "character/alt.png": icon,
        "background.png": icon,
        "scenario.json": {"title": "Scenario", "narrative": "Talk to {character}.",
                          "backgroundImage": "background.png",
                          "firstMessages": [{"text": "Hello"}],
                          "messages": [{"type": "human", "createdAt": 20, "text": "Hi"},
                                       {"type": "ai", "outputs": [
                                           {"text": "Earlier", "createdAt": 21, "activeTimestamp": 21},
                                           {"text": "Later", "createdAt": 22, "activeTimestamp": 22},
                                       ]}]},
    })
    import_card("import BYAF character archive", "byaf", byaf)
    byaf_avatar = {"avatar_url": "Archive Card.png"}
    check("read BYAF character and projected lore", "POST", "/api/characters/get", byaf_avatar,
          ignore=("date_added", "date_last_chat", "create_date", "chat"))
    check_avatar_size("BYAF avatar dimensions", "/characters/Archive%20Card.png", (7, 11))
    check("BYAF alternate icon", "GET", "/characters/BYAF%20Import/Other%20%281%29.png")
    check("BYAF scenario background", "GET", "/user/images/Archive%20Card/Archive%20Card_bg%20%281%29.png")
    count += 1
    byaf_chats = []
    for server in (node, rust):
        status, _, data = server.send("POST", "/api/characters/get", byaf_avatar)
        if status != 200 or not isinstance(json.loads(data).get("chat"), str):
            break
        name = json.loads(data)["chat"]
        byaf_chats.append(snapshot(server.send("POST", "/api/chats/get", dict(byaf_avatar, file_name=name))))
    if len(byaf_chats) != 2 or byaf_chats[0] != byaf_chats[1] or byaf_chats[0]["status"] != 200:
        failures += 1
        print(f"FAIL BYAF imported chat: {difference(*byaf_chats) if len(byaf_chats) == 2 else byaf_chats}", flush=True)
    else:
        baseline["BYAF imported chat"] = byaf_chats[0]
        print("PASS BYAF imported chat", flush=True)
    import_card("reject corrupt character archive", "charx", b"not a ZIP")
    check("missing character", "POST", "/api/characters/get", {"avatar_url": "missing.png"}, status=404)
    check("missing character field", "POST", "/api/characters/get", {}, status=500)
    check("empty chat", "POST", "/api/chats/get", {})
    chat = {"avatar_url": "default_Seraphina.png", "file_name": "parity-chat"}
    records = [{"chat_metadata": {"integrity": "parity"}}, {"name": "User", "is_user": True, "mes": "Test 聊天"}]
    check("missing chat", "POST", "/api/chats/get", chat)
    check("save chat", "POST", "/api/chats/save", dict(chat, chat=records))
    check("saved chat", "POST", "/api/chats/get", chat)
    for kind, endpoint, identifiers in (("character", "/api/chats", dict(chat, file_name="new-chat")),
                                         ("group", "/api/chats/group", {"id": "new-group"})):
        check(f"{kind} save header only", "POST", endpoint + "/save", dict(identifiers, chat=records[:1]))
        check(f"{kind} read header only", "POST", endpoint + "/get", identifiers, expected=records[:1])
        check(f"{kind} fill new chat header", "POST", endpoint + "/save", dict(identifiers, chat=records, new_chat=True))
        check(f"{kind} reject new chat replacing messages with same slug", "POST", endpoint + "/save",
              dict(identifiers, chat=records[:1], new_chat=True), status=400, expected={"error": "integrity"})
        check(f"{kind} preserve existing messages", "POST", endpoint + "/get", identifiers, expected=records)
        check(f"{kind} delete new chat", "POST", endpoint + "/delete", dict(identifiers, chatfile="new-chat.jsonl"))
    backup = "chat_parity-fixture_20260101-000000.jsonl"
    backup_contents = b'{"chat_metadata":{}}\n{"name":"Backup","mes":"From fixture","send_date":100}'
    for data_root in (node_data, rust_data):
        (data_root / "default-user/backups" / backup).write_bytes(backup_contents)
    check("download chat backup", "POST", "/api/backups/chat/download", {"name": backup})
    check("reject settings file from chat backups", "POST", "/api/backups/chat/download",
          {"name": "settings_default-user_20260101-000000.json"}, status=400)
    check("missing chat backup", "POST", "/api/backups/chat/download",
          {"name": "chat_missing.jsonl"}, status=404)
    before = b'\xef\xbb\xbf{"chat_metadata":{"integrity":"previous"}}\n{"name":"Old","mes":"\xff"}'
    overwrite = dict(chat, file_name="overwrite")
    for data_root in (node_data, rust_data):
        (data_root / "default-user/chats/default_Seraphina/overwrite.jsonl").write_bytes(before)
    check("reject chat overwrite without matching integrity", "POST", "/api/chats/save",
          dict(overwrite, chat=records), status=400)
    check("confirm chat overwrite", "POST", "/api/chats/save", dict(overwrite, chat=records, force=True))
    count += 1
    backups = []
    for server, data_root in ((node, node_data), (rust, rust_data)):
        status, _, raw = server.send("POST", "/api/backups/chat/get", {})
        matches = list((data_root / "default-user/backups").glob("chat_pre_overwrite_default_seraphina_*.jsonl"))
        rows = json.loads(raw) if status == 200 else []
        fixture = next((row for row in rows if row["file_name"] == backup), None)
        names = [row["file_name"] for row in rows]
        leading = next((name for name in names if name.startswith("chat_default_seraphina_")), None)
        restored = server.send("POST", "/api/backups/chat/download", {"name": matches[0].name}) if len(matches) == 1 else (404, {}, b"")
        if fixture is None or not leading or restored[0] != 200 or restored[2] != before or matches[0].name not in names:
            break
        backups.append(fixture)
    if len(backups) != 2 or backups[0] != backups[1]:
        failures += 1
        print(f"FAIL list and recover chat backups: {backups}", flush=True)
    else:
        baseline["list and recover chat backups"] = backups[0]
        print("PASS list and recover chat backups", flush=True)
    check("delete chat backup", "POST", "/api/backups/chat/delete", {"name": backup})
    check("download deleted chat backup", "POST", "/api/backups/chat/download", {"name": backup}, status=404)
    check("export raw chat", "POST", "/api/chats/export",
          dict(chat, file="parity-chat.jsonl", exportfilename="parity-chat.jsonl", format="jsonl"))
    check("export text chat", "POST", "/api/chats/export",
          dict(chat, file="parity-chat.jsonl", exportfilename="parity-chat.txt", format="txt"))
    for directory in (node_data, rust_data):
        (directory / "default-user/chats/default_Seraphina/invalid-lines.jsonl").write_bytes(
            b'{"chat_metadata":{}}\ninvalid\n\n{"name":"User","mes":"After invalid line"}')
    check("text export skips invalid lines", "POST", "/api/chats/export",
          dict(chat, file="invalid-lines.jsonl", exportfilename="valid.txt", format="txt"),
          expected={"message": "Chat saved to valid.txt", "result": "User: After invalid line\n\n"})
    check("delete malformed chat fixture", "POST", "/api/chats/delete", dict(chat, chatfile="invalid-lines.jsonl"))
    check("export missing chat", "POST", "/api/chats/export",
          dict(chat, file="missing.jsonl", exportfilename="parity-chat.txt", format="txt"), status=404)
    check("delete overwritten fixture chat", "POST", "/api/chats/delete", dict(chat, chatfile="overwrite.jsonl"))
    check("invalid chat", "POST", "/api/chats/save", dict(chat, chat={}), status=400)
    check("delete chat", "POST", "/api/chats/delete", dict(chat, chatfile="parity-chat.jsonl"))
    large_chat = dict(chat, file_name="parity-large")
    large_records = [records[0], {"name": "User", "mes": "段落\n" * 100_000}]
    check("save chat with a message over 512 KiB", "POST", "/api/chats/save",
          dict(large_chat, chat=large_records))
    check("load chat with a message over 512 KiB", "POST", "/api/chats/get", large_chat)
    check("delete large chat", "POST", "/api/chats/delete",
          dict(large_chat, chatfile="parity-large.jsonl"))
    image = image_fixture(19, 13, b"\x12\x43\x65")
    form, headers = multipart_form((
        ("ch_name", "Parity Card"), ("description", "A synthetic test card"),
        ("tags", "test, parity"), ("creator_notes", "Fixture author notes"),
        ("talkativeness", "0.7"), ("fav", "false"), ("alternate_greetings", ""),
        ("alternate_greetings", "你好"),
    ), image)
    check("create character", "POST", "/api/characters/create", form, headers=headers)
    character = {"avatar_url": "Parity Card.png"}
    card_timestamps = ("chat", "create_date", "date_added")
    check("created character", "POST", "/api/characters/get", character, ignore=card_timestamps)
    form, headers = multipart_form((
        ("avatar_url", character["avatar_url"]), ("ch_name", "Parity Card"),
        ("description", "Edited using the character form"), ("chat", "Existing chat"),
        ("create_date", "2026-12-01T00:00:00.000Z"), ("json_data", '{"custom":"preserved"}'),
    ))
    check("edit character form", "POST", "/api/characters/edit", form, headers=headers)
    check("character after form edit", "POST", "/api/characters/get", character, ignore=("date_added",))
    form, headers = multipart_form(tuple(character.items()), image)
    check("replace character avatar", "POST", "/api/characters/edit-avatar", form, headers=headers)
    check("character after avatar replacement", "POST", "/api/characters/get", character, ignore=("date_added",))
    check("edit character attribute", "POST", "/api/characters/edit-attribute",
          dict(character, ch_name="Parity Card", field="description", value="Updated description"))
    check("merge character attributes", "POST", "/api/characters/merge-attributes",
          {"avatar": character["avatar_url"], "data": {"description": "Merged description"}})
    check("skip character in filtered merge", "POST", "/api/characters/merge-attributes",
          {"avatars": [character["avatar_url"]], "data": {"data": {"description": "Must stay untouched"}},
           "filter": {"path": "data.missing_property"}})
    check("invalid avatar in bulk merge", "POST", "/api/characters/merge-attributes",
          {"avatars": [character["avatar_url"], 7], "data": {"name": "Must stay untouched"}}, status=400)
    check("merged character", "POST", "/api/characters/get", character, ignore=("date_added",))
    check("duplicate character", "POST", "/api/characters/duplicate", character)
    duplicate = {"avatar_url": "Parity Card_1.png"}
    check("duplicate numbered character", "POST", "/api/characters/duplicate", duplicate)
    check("delete numbered duplicate", "POST", "/api/characters/delete", {"avatar_url": "Parity Card_2.png"})
    check("delete duplicate character", "POST", "/api/characters/delete", duplicate)
    check("save character chat", "POST", "/api/chats/save",
          dict(character, file_name="parity-chat", chat=records))
    replacement = {"spec": "chara_card_v2", "spec_version": "2.0",
                   "data": {"name": "Parity Card", "description": "Replaced card"}}
    import_card("replace a character by its existing filename", "json", json.dumps(replacement).encode(),
                character["avatar_url"])
    check_avatar_size("replacement keeps custom avatar size", "/characters/Parity%20Card.png", (19, 13))
    check("read replacement character", "POST", "/api/characters/get", character,
          ignore=("date_added", "create_date", "chat", "date_last_chat"))
    check("read chat after replacing character", "POST", "/api/chats/get",
          dict(character, file_name="parity-chat"))
    check("rename character", "POST", "/api/characters/rename", dict(character, new_name="Renamed Card"))
    renamed = {"avatar_url": "Renamed Card.png"}
    check("renamed character chat", "POST", "/api/chats/get", dict(renamed, file_name="parity-chat"))
    check("delete character", "POST", "/api/characters/delete", dict(renamed, delete_chats=True))
    check("deleted character", "POST", "/api/characters/get", renamed, status=404)
    check("deleted character chat", "POST", "/api/chats/get", dict(renamed, file_name="parity-chat"))
    import_fields = (("avatar_url", "default_Seraphina.png"), ("character_name", "Character"), ("user_name", "User"))
    header = {"chat_metadata": {}}
    chub = {"name": "User", "mes": {"message": "Imported text"}, "swipes": ["A", {"message": "B"}]}
    check_import("import Chub JSONL chat", "/api/chats/import", (*import_fields, ("file_type", "jsonl")),
                 (json.dumps(header) + "\n" + json.dumps(chub)).encode(),
                 [header, {"name": "User", "mes": "Imported text", "swipes": ["A", "B"]}])
    check_import("import Agnai chat", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"messages":[{"userId":"synthetic","msg":"Imported text"}]}',
                 [{"chat_metadata": {}, "user_name": "unused", "character_name": "unused"},
                  {"name": "User", "is_user": True, "send_date": True, "mes": "Imported text", "extra": {}}])
    imported_header = {"chat_metadata": {}, "user_name": "unused", "character_name": "unused"}
    check_import("import Oobabooga chat", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"data_visible":[["Prompt","Reply"],["","Follow-up"]]}',
                 [imported_header,
                  {"name": "User", "is_user": True, "send_date": True, "mes": "Prompt", "extra": {}},
                  {"name": "Character", "is_user": False, "send_date": True, "mes": "Reply", "extra": {}},
                  {"name": "Character", "is_user": False, "send_date": True, "mes": "Follow-up", "extra": {}}])
    check_import("import Kobold Lite chat", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"savedsettings":{"chatname":"Tester","chatopponent":"Opponent||$||Other"},"actions":["{{[OUTPUT]}} Reply"],"prompt":"{{[INPUT]}} Prompt"}',
                 [imported_header,
                  {"name": "Tester", "is_user": True, "send_date": True, "mes": "Prompt", "extra": {}},
                  {"name": "Opponent", "is_user": False, "send_date": True, "mes": "Reply", "extra": {}}])
    check_import("import RisuAI chat", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"type":"risuChat","data":{"message":[{"role":"user","name":"Custom","time":"0","data":"Message"}]}}',
                 [imported_header, {"name": "Custom", "is_user": True, "send_date": "1970-01-01T00:00:00.000Z",
                                    "mes": "Message", "extra": {}}])
    check_import("import empty CAI histories", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"histories":{"histories":[]}}', {"res": True, "fileNames": []})
    check_import("import CAI history with no messages", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"histories":{"histories":[{"msgs":[]}]}}', [imported_header])
    check_import("import invalid CAI histories", "/api/chats/import", (*import_fields, ("file_type", "json")),
                 b'{"histories":{"histories":[{"msgs":null}]}}', {"error": True})
    count += 1
    histories = [{"msgs": [{"src": {"is_human": human}, "text": text}]} for human, text in ((True, "first"), (False, "second"))]
    form, headers = multipart_form((*import_fields, ("file_type", "json")),
                                   json.dumps({"histories": {"histories": histories}}).encode(), "multi.json")
    for server in (node, rust):
        status, _, data = server.send("POST", "/api/chats/import", form, headers)
        filenames = json.loads(data).get("fileNames", [])
        imported = [snapshot(server.send("POST", "/api/chats/get", dict(chat, file_name=filename)), ("send_date",))["body"]
                    for filename in filenames]
        if status != 200 or len(set(filenames)) != 2 or imported != [
            [imported_header, {"name": "User", "is_user": True, "send_date": True, "mes": "first", "extra": {}}],
            [imported_header, {"name": "Character", "is_user": False, "send_date": True, "mes": "second", "extra": {}}],
        ]:
            failures += 1
            print(f"FAIL separate CAI histories on {server.url}: {filenames}, {imported}", flush=True)
            break
    else:
        print("PASS separate CAI histories use distinct files", flush=True)
    injected = {"chat_metadata": {"script_injects": {"x": {"value": "keep", "filter": "discard"}, "y": {"filter": False}}}}
    imported = {"chat_metadata": {"script_injects": {"x": {"value": "keep"}, "y": {}}}}
    upload = (json.dumps(injected) + "\n" + json.dumps(records[1])).encode()
    check_import("remove imported character chat filters", "/api/chats/import", (*import_fields, ("file_type", "jsonl")),
                 upload, [imported, records[1]])
    check_import("remove imported group chat filters", "/api/chats/group/import", (),
                 upload, [imported, records[1]], group=True)
    check_import("import invalid JSONL chat", "/api/chats/import", (*import_fields, ("file_type", "jsonl")),
                 b'{"unexpected":true}', {"error": True})
    check_import("import group chat", "/api/chats/group/import", (),
                 "\n".join(json.dumps(row) for row in records).encode(), records, group=True)
    check("groups", "POST", "/api/groups/all", {})
    check("invalid group edit", "POST", "/api/groups/edit", {}, status=400)
    check("world info", "POST", "/api/worldinfo/list", {})
    check("world info detail", "POST", "/api/worldinfo/get", {"name": "Eldoria"})
    check("world info revalidation response", "GET", "/api/worldinfo/get?name=Eldoria")
    count += 1
    for label, server in (("Node", node), ("Rust", rust)):
        status, headers, _ = server.send("GET", "/api/worldinfo/get?name=Eldoria")
        vary = {field.strip().lower() for field in headers.get("Vary", "").split(",")}
        etag = headers.get("ETag")
        if status != 200 or not {"cookie", "authorization"} <= vary or not etag:
            failures += 1
            print(f"FAIL world info revalidation: {label} omitted ETag or Vary", flush=True)
            break
        status, _, content = server.send("GET", "/api/worldinfo/get?name=Eldoria",
                                         headers={"If-None-Match": etag})
        if status != 304 or content:
            failures += 1
            print(f"FAIL world info revalidation: {label} returned {status}", flush=True)
            break
    else:
        print("PASS world info revalidation", flush=True)
    check("invalid world info", "POST", "/api/worldinfo/get", {}, status=400)
    check("credential state", "POST", "/api/secrets/read", {})
    check("credential exposure setting", "POST", "/api/secrets/settings", {})
    check("deny viewing stored credentials by default", "POST", "/api/secrets/view", {}, status=403)
    check("deny fetching a private credential", "POST", "/api/secrets/find",
          {"key": "api_key_claude"}, status=403)
    check("reject credential write without key", "POST", "/api/secrets/write",
          {"value": "synthetic"}, status=400)
    check("reject non-boolean credential activation", "POST", "/api/secrets/write",
          {"key": "api_key_claude", "value": "synthetic", "activate": "false"}, status=400)
    check("reject credential rotation without ID", "POST", "/api/secrets/rotate",
          {"key": "api_key_claude"}, status=400)
    check("find unconfigured exportable URL", "POST", "/api/secrets/find",
          {"key": "libre_url"}, status=404)
    count += 1
    traces = []
    key = "api_key_claude"
    for server in (node, rust):
        def write_fixture(payload):
            status, _, data = server.send("POST", "/api/secrets/write", payload)
            return json.loads(data)["id"] if status == 200 else None

        first = write_fixture({"key": key, "value": "example-fixture-ABC"})
        second = write_fixture({"key": key, "value": "", "label": "Inactive fixture", "activate": False})
        url_value = "http://127.0.0.1:12345/translation"
        public = write_fixture({"key": "libre_url", "value": url_value})
        if not all(isinstance(identifier, str) and re.fullmatch(
                r"[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}", identifier)
                   for identifier in (first, second, public)):
            break
        ids = {first: "first", second: "second", public: "public"}

        def entries():
            status, _, data = server.send("POST", "/api/secrets/read", {})
            rows = json.loads(data).get(key) if status == 200 else None
            if rows:
                for row in rows:
                    row["id"] = ids.get(row.get("id"), "unexpected")
            return rows

        steps = [entries()]
        for action, payload in (
            ("rename", {"key": key, "id": second, "label": "Renamed"}),
            ("rotate", {"key": key, "id": second}),
            ("delete", {"key": key}),
            ("delete", {"key": key, "id": first}),
        ):
            status, _, data = server.send("POST", f"/api/secrets/{action}", payload)
            steps.append([status, data.decode(), entries()])
        exported = snapshot(server.send("POST", "/api/secrets/find", {"key": "libre_url", "id": public}))
        missing = snapshot(server.send("POST", "/api/secrets/find", {"key": "libre_url", "id": first}))
        traces.append({"steps": steps, "exported": exported, "missing": missing})
    first_row = {"id": "first", "value": "*******ABC", "label": "Unlabeled", "active": True}
    second_row = {"id": "second", "value": "**********", "label": "Inactive fixture", "active": False}
    expected = [
        [first_row, second_row],
        [204, "", [first_row, dict(second_row, label="Renamed")]],
        [204, "", [dict(first_row, active=False), dict(second_row, label="Renamed", active=True)]],
        [204, "", [first_row]],
        [204, "", None],
    ]
    if (len(traces) != 2 or traces[0] != traces[1] or traces[0]["steps"] != expected
            or traces[0]["exported"]["body"] != {"value": url_value}
            or traces[0]["missing"]["body"] != {"value": ""}):
        failures += 1
        print("FAIL credential lifecycle: unexpected synthetic credential state", flush=True)
    else:
        baseline["credential lifecycle"] = traces[0]
        print("PASS credential lifecycle", flush=True)
    messages = [{"role": "user", "content": "Hello world!"}, {"role": "assistant", "content": "你好"}]
    check("token count", "POST", "/api/tokenizers/openai/count?model=gpt-4o", messages)
    check("token batch", "POST", "/api/tokenizers/openai/count-batch?model=gpt-4o", messages)
    check("token count with unknown model", "POST", "/api/tokenizers/openai/count?model=unknown", messages)
    check("token count with Llama", "POST", "/api/tokenizers/openai/count?model=llama", messages)
    check("invalid token count input", "POST", "/api/tokenizers/openai/count?model=gpt-4o", {})
    check("invalid token batch input", "POST", "/api/tokenizers/openai/count-batch?model=gpt-4o", {}, status=400)
    tokenizer_path = "/api/tokenizers"
    sample = "Hello 世界 👩‍💻\n\n é"
    for route in ("gpt2", "llama", "nerdstash_v2", "claude", "llama3", "qwen2", "command-r", "openai"):
        query = "?model=gpt-4o" if route == "openai" else ""
        label = f"{route} encodes Unicode and token chunks"
        check(label, "POST", f"{tokenizer_path}/{route}/encode{query}", {"text": sample})
        check(f"{route} decodes Unicode token IDs", "POST", f"{tokenizer_path}/{route}/decode{query}",
              {"ids": baseline[label]["body"]["ids"]})
    check("tokenizer accepts an uppercase name", "POST", f"{tokenizer_path}/GPT2/encode", {"text": sample})
    check("tokenizer accepts an optional trailing slash", "POST", f"{tokenizer_path}/gpt2/encode/", {"text": sample})
    check("token count accepts an optional trailing slash", "POST",
          f"{tokenizer_path}/openai/count/?model=gpt-4o", messages)
    for model in ("claude-3-7-sonnet", "llama-3-instruct", "qwen2", "deepseek", "gemini", "gpt-3.5-turbo-0301"):
        messages = [{"role": "user", "content": sample}, {"role": "assistant", "name": "示例", "content": "好"}]
        for operation in ("count", "count-batch"):
            check(f"{model} {operation}", "POST", f"{tokenizer_path}/openai/{operation}?model={model}", messages)
    check("empty token batch", "POST", f"{tokenizer_path}/openai/count-batch?model=command-a", [])
    check("Claude token count uses the established fallback on invalid messages", "POST",
          f"{tokenizer_path}/openai/count?model=claude", [None])
    check("GPT encoding refuses a reserved token string", "POST", f"{tokenizer_path}/openai/encode?model=gpt-4o",
          {"text": "<|endoftext|>"})
    check("Llama 3 decoding retains special tokens", "POST", f"{tokenizer_path}/openai/decode?model=llama-3",
          {"ids": [128000]})
    check("unsupported tokenizer returns the standard API error page", "POST",
          f"{tokenizer_path}/unknown/encode", {}, status=404)
    for directory in (node_data, rust_data):
        cache = directory / "_cache"
        if (cache / "qwen2.json.gz").exists() or not (cache / "qwen2.json").is_file():
            failures += 1
            print("FAIL compressed cached tokenizer was not unpacked", flush=True)

    stats = "/api/stats"
    check("stats load the existing JSON file", "POST", f"{stats}/get", {})
    check("stats update", "POST", f"{stats}/update", {"manual": {"user_word_count": 17}})
    check("stats serve the in-memory update", "POST", f"{stats}/get", {}, ignore=("timestamp",))
    stat_file = "Stats Fixture.png"
    stat_lines = [
        {"chat_metadata": {}},
        {"is_user": True, "mes": "User words 中文", "send_date": "2024-7-12@01h31m37s",
         "gen_started": 1000, "gen_finished": 2000},
        {"mes": "A character reply", "gen_started": "2024-07-12T01:31:37Z",
         "gen_finished": "2024-07-12T01:31:37.500Z",
         "swipes": ["A character reply", "Another reply"],
         "swipe_info": [{}, {"gen_started": 2000, "gen_finished": 2200}]},
    ]
    first_chat = "".join(json.dumps(line, ensure_ascii=False) + "\n" for line in stat_lines).encode()
    duplicate = json.dumps(stat_lines[1] | {"send_date": 1}).encode() + b"\n"
    second_chat = duplicate + b'not JSON\n'
    fixed_mtime = 1_700_000_000
    for directory in (node_data, rust_data):
        profile = directory / "default-user"
        (profile / "characters" / stat_file).write_bytes(b"")
        chat_directory = profile / "chats" / "Stats Fixture"
        chat_directory.mkdir()
        for name, content in (("2.jsonl", second_chat), ("1.jsonl", first_chat)):
            file = chat_directory / name
            file.write_bytes(content)
        for file in (profile / "chats").glob("*/*"):
            os.utime(file, (fixed_mtime, fixed_mtime))
    check("stats recreate reads chat timestamps, duplicate messages and swipes", "POST", f"{stats}/recreate", {})
    stats_label = "stats return recreated character statistics"
    check(stats_label, "POST", f"{stats}/get", {}, ignore=("timestamp",))
    expected_stats = {"total_gen_time": 1700, "user_word_count": 2, "non_user_word_count": 5,
                      "user_msg_count": 1, "non_user_msg_count": 2, "total_swipe_count": 1,
                      "chat_size": len(first_chat) + len(second_chat), "date_last_chat": fixed_mtime * 1000,
                      "date_first_chat": 1720747897000}
    if baseline[stats_label]["body"].get(stat_file) != expected_stats:
        failures += 1
        print(f"FAIL unexpected reconstructed stats: {baseline[stats_label]['body'].get(stat_file)}", flush=True)
    for directory in (node_data, rust_data):
        stored = json.loads((directory / "default-user/stats.json").read_text())
        if stored.get(stat_file) != expected_stats:
            failures += 1
            print("FAIL reconstructed stats were not saved", flush=True)
    shutdown_stats = {"modified-before-shutdown": {"user_msg_count": 3}}
    check("queue updated stats for shutdown", "POST", f"{stats}/update", shutdown_stats)
    count += 1
    for label, server, data_root in (("Node", node, node_data), ("Rust", rust, rust_data)):
        shutdown_chat = {"avatar_url": "Shutdown Fixture.png", "file_name": "pending"}
        messages = [{"chat_metadata": {}}, {"name": "User", "mes": "first version", "send_date": 1}]
        initial, _, _ = server.send("POST", "/api/chats/save", dict(shutdown_chat, chat=messages))
        messages[1]["mes"] = "pending at shutdown"
        updated, _, _ = server.send("POST", "/api/chats/save", dict(shutdown_chat, chat=messages))
        try:
            exit_code = server.stop()
        except subprocess.TimeoutExpired:
            exit_code = None
        versions = (data_root / "default-user/backups").glob("chat_shutdown_fixture_*.jsonl")
        written = any(b"pending at shutdown" in path.read_bytes() for path in versions)
        if (initial, updated, exit_code, written) != (200, 200, 0, True):
            failures += 1
            print(f"FAIL flush pending chat backup on shutdown: {label}, "
                  f"saves {initial}/{updated}, exit {exit_code}, backup {written}", flush=True)
            break
        stored = json.loads((data_root / "default-user/stats.json").read_text())
        if stored.get("modified-before-shutdown") != shutdown_stats["modified-before-shutdown"]:
            failures += 1
            print(f"FAIL {label} did not save updated stats at shutdown", flush=True)
            break
    else:
        print("PASS flush pending chat backup on shutdown", flush=True)

    if snapshot_path:
        snapshot_path.write_text(json.dumps(baseline, indent=2, ensure_ascii=False) + "\n")
    print(f"{count - failures}/{count} cases matched")
    return bool(failures)


def compare_admission(node, rust, node_data, rust_data, authorization, secrets):
    count = failures = 0
    auth = {"Authorization": authorization}

    def check(name, method, path, status, *, headers=None, body=NO_BODY, expected=NO_BODY, vary=None):
        nonlocal count, failures
        count += 1
        replies = []
        for server in (node, rust):
            reply = server.send(method, path, body, headers)
            record = snapshot(reply, ("token",))
            if vary is not None:
                record["vary"] = sorted(part.strip().lower() for part in reply[1].get("Vary", "").split(",")
                                        if part.strip())
            replies.append(record)
        left, right = replies
        if (left["status"] != status or expected is not NO_BODY and left["body"] != expected
                or vary is not None and left["vary"] != sorted(vary)):
            failures += 1
            print(f"FAIL {name}: unexpected baseline {left}", flush=True)
        elif left != right:
            failures += 1
            print(f"FAIL {name}: {difference(left, right)}", flush=True)
        else:
            print(f"PASS {name}", flush=True)

    path = "/csrf-token"
    token = {"token": True}
    check("admission accepts correct Basic credentials", "GET", path, 200, headers=auth, expected=token)
    check("admission challenges missing Basic credentials", "GET", path, 401)
    check("admission challenges other authentication schemes", "GET", path, 401,
          headers={"Authorization": "Bearer fixture"})
    check("admission accepts unpadded Basic credentials", "GET", path, 200,
          headers={"Authorization": authorization.rstrip("=")}, expected=token)
    check("CORS preflight precedes authentication and host validation", "OPTIONS", path, 204,
          headers={"Host": "not-allowed.invalid", "Origin": "https://browser.invalid",
                   "Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "Other"},
          expected="", vary=("origin",))
    check("custom CORS preflight with an unlisted origin", "OPTIONS", path, 204,
          headers={"Origin": "https://different.invalid", "Access-Control-Request-Method": "POST"},
          expected="", vary=("origin",))
    check("admission rejects unknown host", "GET", path, 403,
          headers=dict(auth, Host="not-allowed.invalid"))
    check("admission rejects unknown host on HEAD", "HEAD", path, 403,
          headers=dict(auth, Host="not-allowed.invalid"), expected="")
    for host in ("tavern.invalid:8000", "example.invalid", "sub.example.invalid:8000", "[::1]:8000"):
        check(f"admission accepts host {host}", "GET", path, 200,
              headers=dict(auth, Host=host), expected=token)
    for ip in ("192.0.2.93", "198.51.100.20", "203.0.113.11", "2001:db8::beef:192.0.2.9", "001.002.003.004"):
        check(f"admission accepts forwarded address {ip}", "GET", path, 200,
              headers=auth | {"X-Forwarded-For": f"{ip}, 127.0.0.1"}, expected=token)
    check("admission rejects a forwarded address outside the whitelist", "GET", path, 403,
          headers=auth | {"X-Forwarded-For": "198.51.100.22"})
    check("admission checks X-Real-IP before X-Forwarded-For", "GET", path, 403,
          headers=auth | {"X-Real-IP": "198.51.100.22", "X-Forwarded-For": "127.0.0.1"})
    check("admission checks configured Cloudflare address header", "GET", path, 403,
          headers=auth | {"CF-Connecting-IP": "198.51.100.22", "X-Forwarded-For": "127.0.0.1"})
    check("credential exposure setting", "POST", "/api/secrets/settings", 200,
          headers=auth, body={}, expected={"allowKeysExposure": True})
    exposed = {key: records[0]["value"] for key, records in secrets.items()}
    check("active credential entries", "POST", "/api/secrets/view", 200,
          headers=auth, body={}, expected=exposed)
    check("private fetch when configured", "POST", "/api/secrets/find", 200,
          headers=auth, body={"key": "api_key_claude"}, expected={"value": exposed["api_key_claude"]})
    wrong = {"Authorization": "Basic " + base64.b64encode(b"fixture-user:incorrect").decode()}
    check("admission counts a failed Basic authentication", "GET", path, 401, headers=wrong)
    check("admission clears failures on successful authentication", "GET", path, 200, headers=auth, expected=token)
    check("admission permits the first failure after reset", "GET", path, 401, headers=wrong)
    check("admission permits failures up to the configured limit", "GET", path, 401, headers=wrong)
    check("admission rate limits excess failures", "GET", path, 429, headers=wrong, expected="Too Many Requests")
    check("admission rate limit applies to valid credentials too", "GET", path, 429,
          headers=auth, expected="Too Many Requests")
    print(f"{count - failures}/{count} admission and credential cases matched", flush=True)
    return bool(failures)


def compare_https(node_args, rust_args, baseline, temp, env):
    cert = temp / "fixture-cert.pem"
    key = temp / "fixture-key.pem"
    encrypted = temp / "fixture-encrypted-key.pem"
    password = "synthetic-tls-password"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                    "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=127.0.0.1",
                    "-addext", "subjectAltName=IP:127.0.0.1"],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    subprocess.run(["openssl", "pkcs8", "-topk8", "-in", key, "-out", encrypted,
                    "-passout", f"pass:{password}"], check=True)
    trust = ssl.create_default_context(cafile=cert)
    count = failures = 0
    for private_key, key_password in ((key, ""), (encrypted, password)):
        if key_password:
            options = ["--ssl", "--certPath", cert, "--keyPath", private_key,
                       "--keyPassphrase", key_password]
            tls_env = env
            label = "HTTPS with encrypted PEM from CLI"
        else:
            options = []
            tls_env = env | {"SILLYTAVERN_SSL_ENABLED": "true", "SILLYTAVERN_SSL_CERTPATH": str(cert),
                             "SILLYTAVERN_SSL_KEYPATH": str(private_key)}
            label = "HTTPS with unencrypted PEM from configuration"
        with running(f"Node {label}", node_args + options, baseline, temp, tls_env, ssl_context=trust) as node:
            with running(f"Rust {label}", rust_args + options, ROOT, temp, tls_env, ssl_context=trust) as rust:
                count += 1
                replies = [Server(server.port, trust).send("GET", "/csrf-token") for server in (node, rust)]
                left, right = (session_cookie_snapshot(reply[1]) for reply in replies)
                attributes = ["path=/", "expires=400 days", "samesite=lax", "secure", "httponly"]
                if (left != right or len(left) != 2
                        or any(cookie["attributes"] != attributes or not cookie["present"] for cookie in left)):
                    failures += 1
                    print(f"FAIL {label} secure session cookies: {difference(left, right)}", flush=True)
                else:
                    print(f"PASS {label} secure session cookies", flush=True)
                for version, flag, cipher_options, expected in (
                    ("TLS 1.2", "-tls1_2", ["-cipher", "ECDHE-RSA-AES128-SHA256"], "ECDHE-RSA-AES128-SHA256"),
                    ("TLS 1.3", "-tls1_3", [], "TLS_AES_256_GCM_SHA384"),
                ):
                    count += 1
                    negotiated = []
                    for server in (node, rust):
                        process = subprocess.run(
                            ["openssl", "s_client", "-brief", flag, "-CAfile", cert, "-verify_ip",
                             "127.0.0.1", "-verify_return_error", "-connect", f"127.0.0.1:{server.port}",
                             *cipher_options], input="", capture_output=True, text=True, timeout=10,
                        )
                        match = re.search(r"Ciphersuite:\s*(\S+)", process.stderr)
                        negotiated.append(match[1] if process.returncode == 0 and match else process.stderr.strip())
                    if negotiated == [expected, expected]:
                        print(f"PASS {label} {version} cipher negotiation", flush=True)
                    else:
                        failures += 1
                        print(f"FAIL {label} {version} cipher negotiation: {negotiated}", flush=True)
                for method, path, status, with_csrf in (
                    ("GET", "/", 200, False),
                    ("GET", "/csrf-token", 200, False),
                    ("POST", "/api/ping", 204, True),
                    ("POST", "/api/ping", 403, False),
                    ("GET", "/csrf-token", 403, False),
                ):
                    count += 1
                    headers = {"X-Forwarded-For": "192.0.2.49"} if method == "GET" and status == 403 else None
                    body = {} if method == "POST" else NO_BODY
                    left, right = (snapshot(server.send(method, path, body, headers, with_csrf), ("token",))
                                   for server in (node, rust))
                    name = f"{label} {method} {path} ({status})"
                    if left["status"] != status:
                        failures += 1
                        print(f"FAIL {name}: baseline status {left['status']}", flush=True)
                    elif left != right:
                        failures += 1
                        print(f"FAIL {name}: {difference(left, right)}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)
    options = ["--ssl", "--certPath", cert, "--keyPath", encrypted, "--keyPassphrase", "incorrect"]
    count += 1
    codes = [subprocess.run(server_command(args + options), cwd=cwd, env=env, capture_output=True, timeout=20).returncode
             for args, cwd in ((node_args, baseline), (rust_args, ROOT))]
    if codes == [1, 1]:
        print("PASS TLS startup rejects an incorrect private key passphrase", flush=True)
    else:
        failures += 1
        print(f"FAIL TLS startup rejects an incorrect private key passphrase: exit codes {codes}", flush=True)
    for certificate, private_key, message in (
        ("", key, "Error: SSL certificate path is required when using HTTPS. Check your config"),
        (cert, "", "Error: SSL key path is required when using HTTPS. Check your config"),
        (temp / "missing-certificate.pem", key, "Error: SSL certificate path does not exist"),
        (cert, temp / "missing-key.pem", "Error: SSL key path does not exist"),
    ):
        count += 1
        options = ["--ssl", "--certPath", certificate, "--keyPath", private_key]
        colored_env = env | {"FORCE_COLOR": "1"}
        outputs = [subprocess.run(server_command(args + options), cwd=cwd, env=colored_env, capture_output=True, timeout=20)
                   for args, cwd in ((node_args, baseline), (rust_args, ROOT))]
        diagnostic = f"\x1b[31m{message}\x1b[39m".encode()
        if all(result.returncode == 1 and diagnostic in result.stderr.splitlines() for result in outputs):
            print(f"PASS TLS startup reports {message.removeprefix('Error: ')}", flush=True)
        else:
            failures += 1
            print(f"FAIL TLS startup diagnostic {message}: {[(r.returncode, r.stderr[-380:]) for r in outputs]}", flush=True)
    count += 1
    http_override_env = env | {"SILLYTAVERN_SSL_ENABLED": "true"}
    with running("Node --no-ssl", node_args + ["--no-ssl"], baseline, temp, http_override_env) as node:
        with running("Rust --no-ssl", rust_args + ["--ssl", "false"], ROOT, temp, http_override_env) as rust:
            left, right = (snapshot(server.send("GET", "/csrf-token"), ("token",)) for server in (node, rust))
            if left != right or left["status"] != 200:
                failures += 1
                print(f"FAIL CLI --no-ssl overrides enabled TLS: {difference(left, right)}", flush=True)
            else:
                print("PASS CLI --no-ssl overrides enabled TLS", flush=True)
    print(f"{count - failures}/{count} HTTPS cases matched", flush=True)
    return bool(failures)


def compare_network(node_args, rust_args, node_data, rust_data, baseline, temp, env):
    count = failures = 0
    env = env | {"FORCE_COLOR": "0"}
    has_ipv6 = False
    try:
        with socket.socket(socket.AF_INET6) as sock:
            sock.bind(("::1", 0))
            has_ipv6 = True
    except OSError:
        print("SKIP IPv6 comparison: the operating system cannot bind ::1", flush=True)
    dual_args = ["--enableIPv4", "auto", "--enableIPv6", str(has_ipv6).lower(),
                 "--heartbeatInterval", "0.08"]
    with running("Node network", node_args + dual_args, baseline, temp, env) as node:
        with running("Rust network", rust_args + dual_args, ROOT, temp, env) as rust:
            count += 1
            for data in (node_data, rust_data):
                path = data / "heartbeat.json"
                first = json.loads(path.read_text())
                deadline = time.monotonic() + 2
                while time.monotonic() < deadline:
                    time.sleep(0.04)
                    try:
                        last = json.loads(path.read_text())
                    except json.JSONDecodeError:
                        continue
                    if last != first:
                        break
                else:
                    last = {}
                if (first.keys() != {"timestamp"} or last.keys() != {"timestamp"}
                        or type(first["timestamp"]) is not int or type(last["timestamp"]) is not int
                        or not 0 < last["timestamp"] - first["timestamp"] <= 3000):
                    failures += 1
                    print(f"FAIL heartbeat timestamp advances in {data.name}", flush=True)
                    break
            else:
                print("PASS heartbeat timestamp advances", flush=True)
            count += 1
            def startup_lines(server):
                return [line.removeprefix("\x1b]2;SillyTavern WebServer\x1b\\").replace(str(server.port), "<port>")
                        for line in server.log.read_text(errors="replace").splitlines()
                        if line.startswith(("IPv4 support", "IPv6 support", "Go to:"))
                        or "SillyTavern is listening on" in line]

            if startup_lines(node) == startup_lines(rust) and len(startup_lines(node)) >= 3:
                print("PASS listener addresses, protocol detection and browser URL are reported", flush=True)
            else:
                failures += 1
                print(f"FAIL startup output: {startup_lines(node)!r} != {startup_lines(rust)!r}", flush=True)
            if has_ipv6:
                count += 1
                left, right = (snapshot(Server(server.port, host="::1").send("GET", "/csrf-token"), ("token",))
                               for server in (node, rust))
                if left != right or left["status"] != 200:
                    failures += 1
                    print(f"FAIL simultaneous IPv4 and IPv6 listening: {difference(left, right)}", flush=True)
                else:
                    print("PASS simultaneous IPv4 and IPv6 listening on the same port", flush=True)
    if has_ipv6:
        count += 1
        v6_args = ["--enableIPv4", "false", "--enableIPv6", "auto"]
        with running("Node IPv6", node_args + v6_args, baseline, temp, env, host="::1") as node:
            with running("Rust IPv6", rust_args + v6_args, ROOT, temp, env, host="::1") as rust:
                left, right = (snapshot(server.send("GET", "/csrf-token"), ("token",)) for server in (node, rust))
                if left != right or left["status"] != 200:
                    failures += 1
                    print(f"FAIL IPv6-only listening in auto mode: {difference(left, right)}", flush=True)
                else:
                    print("PASS IPv6-only listening in auto mode", flush=True)
    count += 1
    off_args = ["--enableIPv4", "false", "--enableIPv6", "false"]
    commands = (node_args, baseline), (rust_args, ROOT)
    disabled = [subprocess.run(server_command(args + off_args), cwd=cwd, env=env, capture_output=True, timeout=20)
                for args, cwd in commands]
    message = b"error: You can't disable all internet protocols: at least IPv6 or IPv4 must be enabled."
    if all(result.returncode == 1 and message in result.stderr.splitlines() for result in disabled):
        print("PASS startup rejects disabling both IP protocols", flush=True)
    else:
        failures += 1
        print(f"FAIL startup rejects disabling both IP protocols: {[(x.returncode, x.stderr[-380:]) for x in disabled]}", flush=True)
    count += 1
    with socket.socket() as occupied:
        occupied.bind(("127.0.0.1", 0))
        occupied.listen()
        port = occupied.getsockname()[1]
        conflict_args = ["--enableIPv4", "true", "--enableIPv6", "false", "--port", str(port)]
        colored = env | {"FORCE_COLOR": "1"}
        conflicts = [subprocess.run(server_command(args + conflict_args), cwd=cwd, env=colored, capture_output=True, timeout=20)
                     for args, cwd in commands]
    def port_diagnostic(result):
        return result.returncode, [
            line for line in result.stderr.splitlines()
            if line.startswith((b"Warning: failed to start server", b"Address "))
            or b"Startup aborted because" in line
        ]

    node_conflict, rust_conflict = map(port_diagnostic, conflicts)
    if node_conflict == rust_conflict and node_conflict[0] == 1 and len(node_conflict[1]) == 3:
        print("PASS occupied IPv4 port reports the original colored diagnostic and exit code", flush=True)
    else:
        failures += 1
        print(f"FAIL occupied port diagnostic: {node_conflict!r} != {rust_conflict!r}", flush=True)
    count += 1
    local_args = ["--listen", "false", "--whitelist", "false", "--basicAuthMode", "false",
                  "--enableIPv4", "true", "--enableIPv6", "false"]
    local_env = env | {"SILLYTAVERN_LISTEN": "true", "SILLYTAVERN_BASICAUTHMODE": "true"}
    with running("Node local overrides", node_args + local_args, baseline, temp, local_env) as node:
        with running("Rust local overrides", rust_args + local_args, ROOT, temp, local_env) as rust:
            headers = {"X-Forwarded-For": "192.0.2.9"}
            left, right = (snapshot(server.send("GET", "/csrf-token", headers=headers), ("token",))
                           for server in (node, rust))
            if left != right or left["status"] != 200:
                failures += 1
                print(f"FAIL CLI listen and whitelist overrides: {difference(left, right)}", flush=True)
            else:
                print("PASS CLI listen and whitelist overrides", flush=True)
    print(f"{count - failures}/{count} listener and heartbeat cases matched", flush=True)
    return bool(failures)


def compare_accounts(node, rust, node_data, rust_data):
    count = failures = 0

    def check(label, method, path, expected_status, *, clients=None, body=NO_BODY,
              expected=NO_BODY, ignore=(), headers=None, csrf=True):
        nonlocal count, failures
        count += 1
        replies = [client.send(method, path, body, headers, csrf) for client in (clients or (node, rust))]
        left, right = (snapshot(reply, ignore) for reply in replies)
        if left["status"] != expected_status or expected is not NO_BODY and left["body"] != expected:
            failures += 1
            print(f"FAIL {label}: unexpected baseline {left}", flush=True)
        elif left != right:
            failures += 1
            print(f"FAIL {label}: {difference(left, right)}", flush=True)
        else:
            print(f"PASS {label}", flush=True)
        return replies

    def fresh_clients():
        clients = [Server(server.port) for server in (node, rust)]
        for client in clients:
            status, _, raw = client.send("GET", "/csrf-token")
            if status != 200:
                raise RuntimeError(f"Account fixture failed to obtain CSRF token: {status}")
            client.csrf = json.loads(raw)["token"]
        return clients

    def submission(label, path, expected_status, **kwargs):
        return check(label, "POST", "/api/" + path, expected_status, **kwargs)

    def console_codes(label):
        codes = []
        for server in (node, rust):
            log = re.sub(r"\x1b\[[0-9;]*m", "", server.log.read_text(errors="replace"))
            match = re.findall(rf"{label} code is: (\d{{6}})", log)
            if not match:
                raise RuntimeError(f"Missing {label} code in local fixture log")
            codes.append(match[-1])
        return codes

    def submit_codes(label, endpoint, code_type, clients, body, expected_status, expected):
        nonlocal count, failures
        count += 1
        replies = [snapshot(client.send("POST", "/api/users/" + endpoint, body | {"code": code}))
                   for client, code in zip(clients, console_codes(code_type))]
        left, right = replies
        if left != right or left["status"] != expected_status or left["body"] != expected:
            failures += 1
            print(f"FAIL {label}: {difference(left, right)}", flush=True)
        else:
            print(f"PASS {label}", flush=True)

    check("accounts redirect anonymous home with query", "GET", "/?launch=1&from=test", 302)
    check("accounts serve the original login page when auto-login is disabled", "GET", "/login?noauto=1", 200)
    check("accounts serve public scripts before login", "GET", "/script.js", 200)
    check("accounts deny private assets before login", "GET", "/characters/default_Seraphina.png", 403, expected="Forbidden")
    check("accounts deny missing assets before login", "GET", "/does-not-exist.txt", 403, expected="Forbidden")
    check("accounts deny private API before login", "GET", "/api/users/me", 403, expected="Forbidden")
    check("accounts deny version before login", "GET", "/version", 403, expected="Forbidden")
    submission("accounts list enabled users anonymously", "users/list", 200, body={}, ignore=("created",))
    submission("accounts still validate CSRF before requiring login", "settings/get", 403, body={}, csrf=False)
    check("accounts auto-login with a single passwordless user", "GET", "/login", 302, expected="Found. Redirecting to /")
    check("accounts auto-login enables private API", "GET", "/api/users/me", 200, ignore=("created",))
    check("accounts serve unchanged index after login", "GET", "/", 200)
    fixture = {"handle": "Élodie Example", "name": "Élodie", "password": "fixture-café", "admin": False}
    handle = "elodie-example"
    submission("accounts slugify with diacritics", "users/slugify", 200, body={"text": "Élodie  Example!"}, expected=handle)
    submission("accounts slugify Latin Extended-A and later Unicode blocks", "users/slugify", 200,
               body={"text": "aḗb ĸł"}, expected="a-b-kl")
    submission("accounts create a password-protected user", "users/create", 200, body=fixture, expected={"handle": handle})
    submission("accounts reject duplicate handles", "users/create", 409, body=fixture, expected={"error": "User already exists"})
    submission("accounts list users for the admin", "users/get", 200, body={}, ignore=("created",))
    submission("accounts reject disabling oneself", "users/disable", 400,
               body={"handle": "default-user"}, expected={"error": "Cannot disable yourself"})
    consumer = fresh_clients()
    check("accounts show login when more than one user exists", "GET", "/login", 200, clients=consumer)
    submission("accounts reject an incorrect password", "users/login", 403, body={"handle": handle, "password": "wrong"},
               clients=consumer, expected={"error": "Incorrect credentials"})
    submission("accounts accept a canonically equivalent Unicode password", "users/login", 200,
               body={"handle": handle, "password": "fixture-cafe\u0301"}, clients=consumer, expected={"handle": handle})
    sso_client = fresh_clients()
    header = {"Remote-User": "ELODIE-EXAMPLE"}
    check("accounts apply SSO at the login page", "GET", "/api/users/me", 403, clients=sso_client, headers=header)
    check("accounts accept a trusted Authelia identity", "GET", "/login", 302, clients=sso_client,
          headers=header, expected="Found. Redirecting to /")
    check("accounts read the session created by SSO", "GET", "/api/users/me", 200, clients=sso_client, ignore=("created",))
    check("accounts load the signed-in secondary user", "GET", "/api/users/me", 200, clients=consumer, ignore=("created",))
    submission("accounts reject admin calls from a regular user", "users/get", 403, body={},
               clients=consumer, expected="Forbidden")
    for action, verb in (
        ("install", "install global extensions"),
        ("update", "update global extensions"),
        ("branches", "list branches of global extensions"),
        ("switch", "switch branches of global extensions"),
        ("delete", "delete global extensions"),
        ("move", "move extensions"),
    ):
        extension = {"global": True, "extensionName": "fixture-not-installed", "branch": "main",
                     "source": "local", "destination": "global", "url": "http://127.0.0.1/unused.git"}
        submission(f"extensions restrict {action} to administrators for global files",
                   f"extensions/{action}", 403, body=extension, clients=consumer,
                   expected=f"Forbidden: No permission to {verb}.")
    submission("accounts reject edits to another profile", "users/change-name", 403,
               body={"handle": "default-user", "name": "Forbidden"}, clients=consumer, expected={"error": "Unauthorized"})
    submission("accounts update a display name", "users/change-name", 204, body={"handle": handle, "name": "Updated"}, clients=consumer)
    submission("accounts store a custom avatar", "users/change-avatar", 204,
               body={"handle": handle, "avatar": "data:image/png;base64,AA=="}, clients=consumer)
    check("accounts return updated profile and avatar", "GET", "/api/users/me", 200, clients=consumer, ignore=("created",))
    submission("accounts write administrator settings", "settings/save", 200, body={"username": "Admin fixture"})
    submission("accounts write secondary settings", "settings/save", 200,
               body={"username": "Second fixture"}, clients=consumer)
    chat = {"avatar_url": "Account Fixture.png", "file_name": "isolation"}
    messages = [{"chat_metadata": {}}, {"name": "User", "mes": "Private fixture", "send_date": 1}]
    submission("accounts save chat in the administrator profile", "chats/save", 200, body=chat | {"chat": messages})
    submission("accounts isolate chats across users", "chats/get", 200, body=chat, clients=consumer, expected=[])
    submission("accounts read the owning user's chat", "chats/get", 200, body=chat, expected=messages)
    own_chat = {"avatar_url": "Secondary Fixture.png", "file_name": "debounced"}
    own_messages = [{"chat_metadata": {}}, {"name": "User", "mes": "first account backup", "send_date": 1}]
    submission("accounts save secondary chat for a scheduled backup", "chats/save", 200, clients=consumer,
               body=own_chat | {"chat": own_messages})
    own_messages[1]["mes"] = "second account backup"
    submission("accounts queue a newer secondary chat backup", "chats/save", 200, clients=consumer,
               body=own_chat | {"chat": own_messages})
    count += 1
    for data in (node_data, rust_data):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            backups = (data / handle / "backups").glob("chat_secondary_fixture_*.jsonl")
            if any(b"second account backup" in file.read_bytes() for file in backups):
                break
            time.sleep(0.05)
        else:
            failures += 1
            print(f"FAIL secondary chat backup fires while {data.name} is running", flush=True)
            break
    else:
        print("PASS secondary chat backup fires while server is running", flush=True)

    count += 1
    for data in (node_data, rust_data):
        admin = json.loads((data / "default-user/settings.json").read_text())
        secondary = json.loads((data / handle / "settings.json").read_text())
        if admin.get("username") != "Admin fixture" or secondary.get("username") != "Second fixture":
            failures += 1
            print(f"FAIL per-user settings persistence in {data.name}", flush=True)
            break
    else:
        print("PASS per-user settings persistence", flush=True)

    submission("accounts promote an existing user", "users/promote", 204, body={"handle": handle})
    submission("accounts observe promotion without re-login", "users/get", 200, body={}, clients=consumer, ignore=("created",))
    submission("accounts demote an existing user", "users/demote", 204, body={"handle": handle})
    submission("accounts observe demotion without re-login", "users/get", 403, body={}, clients=consumer)
    previous = fresh_clients()
    submission("accounts permit a second session", "users/login", 200, body={"handle": handle, "password": fixture["password"]},
               clients=previous, expected={"handle": handle})
    submission("accounts change the current password", "users/change-password", 204,
               body={"handle": handle, "oldPassword": fixture["password"], "newPassword": "new-passphrase"}, clients=consumer)
    check("accounts preserve the password-changing session", "GET", "/api/users/me", 200, clients=consumer, ignore=("created",))
    check("accounts invalidate a session with the old account version", "GET", "/api/users/me", 403,
          clients=previous, expected="Forbidden")
    submission("accounts reject backup of another profile by a regular user", "users/backup", 403,
               body={"handle": "default-user"}, clients=consumer, expected={"error": "Unauthorized"})
    count += 1
    archives = []
    for server, data in zip(consumer, (node_data, rust_data)):
        profile = data / handle
        (profile / "secrets.json").write_text('{"synthetic":"fixture"}')
        (profile / "backups/secrets_migration_1.json").write_text('{"synthetic":"legacy fixture"}')
        (profile / "user/files/fixture.txt").write_text("account backup fixture")
        status, headers, raw = server.send("POST", "/api/users/backup", {"handle": handle})
        attachment = headers.get("Content-Disposition", "")
        with ZipFile(io.BytesIO(raw)) as archive:
            names = {entry.filename for entry in archive.infolist() if not entry.is_dir()}
            archives.append((status, headers.get("Content-Type"),
                             bool(re.fullmatch(r'attachment; filename="elodie-example-\d{8}-\d{6}\.zip"', attachment)),
                             {"settings.json", "user/files/fixture.txt"} <= names,
                             {"secrets.json", "backups/secrets_migration_1.json"}.isdisjoint(names),
                             archive.read("user/files/fixture.txt")))
    if archives == [(200, "application/zip", True, True, True, b"account backup fixture")] * 2:
        print("PASS accounts ZIP backup contains own files and excludes private credentials", flush=True)
    else:
        failures += 1
        print(f"FAIL accounts ZIP backup contents or headers: {archives}", flush=True)
    submission("accounts reject settings reset with wrong password", "users/reset-settings", 403,
               body={"password": "incorrect"}, clients=consumer, expected={"error": "Incorrect password"})
    submission("accounts restore default settings", "users/reset-settings", 204,
               body={"password": "new-passphrase"}, clients=consumer)
    submission("accounts generate a reset code", "users/reset-step1", 204, clients=consumer)
    submission("accounts reject an incorrect reset code", "users/reset-step2", 400,
               clients=consumer, body={"code": "invalid", "password": "new-passphrase"},
               expected={"error": "Incorrect code"})
    submit_codes("accounts reset their own files with a valid code", "reset-step2", "account reset",
                 consumer, {"password": "new-passphrase"}, 204, "")
    count += 1
    if all((data / handle / "settings.json").is_file()
           and not (data / handle / "user/files/fixture.txt").exists()
           and (data / "default-user/chats/Account Fixture/isolation.jsonl").is_file()
           for data in (node_data, rust_data)):
        print("PASS accounts reset reseeds defaults and preserves other users' data", flush=True)
    else:
        failures += 1
        print("FAIL accounts reset reseeding or isolation", flush=True)
    submission("accounts log out the secondary account", "users/logout", 204, body={}, clients=consumer)
    check("accounts deny private API after logout", "GET", "/api/users/me", 403, clients=consumer)
    recovery = fresh_clients()
    submission("accounts generate a password recovery code", "users/recover-step1", 204,
               clients=recovery, body={"handle": handle})
    submission("accounts reject an incorrect recovery code", "users/recover-step2", 403,
               clients=recovery, body={"handle": handle, "code": "invalid"}, expected={"error": "Incorrect code"})
    submit_codes("accounts replace the password with a valid recovery code", "recover-step2", "password recovery",
                 recovery, {"handle": handle, "newPassword": "recovered-passphrase"}, 204, "")
    submit_codes("accounts reject reuse of the recovery code", "recover-step2", "password recovery",
                 recovery, {"handle": handle, "newPassword": "another-passphrase"}, 403, {"error": "Incorrect code"})
    submission("accounts accept the recovered password", "users/login", 200, clients=recovery,
               body={"handle": handle, "password": "recovered-passphrase"}, expected={"handle": handle})
    submission("accounts disable an existing user", "users/disable", 204, body={"handle": handle})
    disabled = fresh_clients()
    submission("accounts reject login of a disabled user", "users/login", 403,
               body={"handle": handle, "password": "recovered-passphrase"}, clients=disabled, expected={"error": "User is disabled"})
    submission("accounts enable an existing user", "users/enable", 204, body={"handle": handle})
    submission("accounts allow login after re-enabling", "users/login", 200,
               body={"handle": handle, "password": "recovered-passphrase"}, clients=disabled, expected={"handle": handle})
    submission("accounts purge a secondary account", "users/delete", 204, body={"handle": handle, "purge": True})
    check("accounts reject sessions of deleted users", "GET", "/api/users/me", 403, clients=disabled)
    print(f"{count - failures}/{count} account and data isolation cases matched", flush=True)
    return bool(failures)


def compare_account_auth(node_args, rust_args, node_data, rust_data, baseline, temp, env):
    user = {"handle": "fixture-existing", "name": "Fixture Existing", "created": 1_700_000_000_000,
            "salt": "c3ludGhldGljLXNhbHQ=", "admin": True, "enabled": True}
    password = "existing-fixture"
    user["password"] = subprocess.check_output(
        ["node", "-e", 'process.stdout.write(require("node:crypto").scryptSync(process.argv[1], process.argv[2], 64).toString("base64"))',
         password, user["salt"]], text=True,
    )
    key = f"user:{user['handle']}"
    for data in (node_data, rust_data):
        store = data / "_storage"
        store.mkdir(parents=True)
        (store / hashlib.sha256(key.encode()).hexdigest()).write_text(json.dumps({"key": key, "value": user, "ttl": None}))
        (data / "cookie-secret.txt").write_text("existing-synthetic-cookie-secret")
    authorization = "Basic " + base64.b64encode(f"{user['handle']}:{password}".encode()).decode()
    ready = {"Authorization": authorization}
    settings = env | {
        "SILLYTAVERN_ENABLEUSERACCOUNTS": "true", "SILLYTAVERN_ENABLEDISCREETLOGIN": "true",
        "SILLYTAVERN_LISTEN": "true", "SILLYTAVERN_LISTENADDRESS_IPV4": "127.0.0.1",
        "SILLYTAVERN_BASICAUTHMODE": "true", "SILLYTAVERN_PERUSERBASICAUTH": "true",
        "SILLYTAVERN_EXTENSIONS_ENABLED": "false",
    }
    count = failures = 0
    with running("Node per-user Basic Auth", node_args, baseline, temp, settings, ready) as node:
        with running("Rust per-user Basic Auth", rust_args, ROOT, temp, settings, ready) as rust:
            def check(label, method, path, code, body=NO_BODY, headers=None):
                nonlocal count, failures
                count += 1
                left, right = (snapshot(server.send(method, path, body, headers))
                               for server in (node, rust))
                if left != right or left["status"] != code:
                    failures += 1
                    print(f"FAIL {label}: {difference(left, right)}", flush=True)
                else:
                    print(f"PASS {label}", flush=True)

            check("per-user Basic Auth requires credentials", "GET", "/login", 401)
            check("per-user Basic Auth rejects global credentials", "GET", "/login", 401,
                  headers={"Authorization": "Basic " + base64.b64encode(b"user:password").decode()})
            check("discreet accounts suppress public user listing", "POST", "/api/users/list", 204, {}, ready)
            check("per-user Basic Auth creates an account session on login", "GET", "/login", 302, headers=ready)
            check("per-user Basic Auth reuses existing Node account storage", "GET", "/api/users/me", 200, headers=ready)
            check("extensions discovery follows feature flag", "GET", "/api/extensions/discover", 404, headers=ready)
            check("extensions install follows feature flag", "POST", "/api/extensions/install", 404, {}, ready)
            check("disabled extensions do not expose private files", "GET",
                  "/scripts/extensions/third-party/fixture/index.js", 404, headers=ready)
            count += 1
            sessions = []
            for src, dest in ((node, rust), (rust, node)):
                jar = next(handler.cookiejar for handler in src.opener.handlers
                           if isinstance(handler, request.HTTPCookieProcessor))
                cookies = "; ".join(f"{cookie.name}={cookie.value}" for cookie in jar)
                headers = {"Cookie": cookies, "Authorization": authorization, "X-CSRF-Token": src.csrf}
                result = dest.send("POST", "/api/ping", {}, headers=headers, csrf=False)
                sessions.append(result[0])
            if sessions == [204, 204]:
                print("PASS Node and Rust accept each other's signed authenticated sessions", flush=True)
            else:
                failures += 1
                print(f"FAIL Node and Rust session interoperability: {sessions}", flush=True)
    print(f"{count - failures}/{count} existing-account and per-user Basic Auth cases matched", flush=True)
    return bool(failures)


def compare_extensions(node, rust, node_data, rust_data, baseline, temp, builtin=False):
    count = failures = 0
    prefix = "builtin-" if builtin else "system-"
    name = "parity-" + prefix + temp.name.rsplit("-", 1)[-1]
    payload = {"extensionName": name}
    global_payload = payload | {"global": True}
    local = [(data / "default-user/extensions") for data in (node_data, rust_data)]
    public = [root / "public/scripts/extensions/third-party" for root in (baseline, temp)]
    clients = (node, rust)
    root = temp / f"git-{prefix}"
    root.mkdir()
    stable, preview, advance = git_fixture(root, name)
    bad_name = f"{name}-broken"
    helper_name = f"{name}-helper"
    if not builtin:
        git_fixture(root, bad_name, [])

    def check(label, method, path, code, body=NO_BODY, expected=NO_BODY):
        nonlocal count, failures
        count += 1
        replies = [client.send(method, path, body) for client in clients]
        records = []
        for index, reply in enumerate(replies):
            record = snapshot(reply)
            location = str(local[index])
            if isinstance(record["body"], str):
                record["body"] = record["body"].replace(location, "<extensions>")
            elif isinstance(record["body"], dict) and "extensionPath" in record["body"]:
                record["body"]["extensionPath"] = record["body"]["extensionPath"].replace(location, "<extensions>")
            records.append(record)
        left, right = records
        label = f"{prefix}{label}"
        if left["status"] != code or expected is not NO_BODY and left["body"] != expected:
            failures += 1
            print(f"FAIL {label}: unexpected baseline {left}", flush=True)
        elif left != right:
            failures += 1
            print(f"FAIL {label}: {difference(left, right)}", flush=True)
        else:
            print(f"PASS {label}", flush=True)
        return records

    def post(label, route, status, body=payload, expected=NO_BODY):
        return check(label, "POST", f"/api/extensions/{route}", status, body, expected)

    def discover(label, kind):
        nonlocal count, failures
        records = check(label, "GET", "/api/extensions/discover", 200)
        for record in records:
            result = [item["type"] for item in record["body"] if item["name"] == f"third-party/{name}"]
            if result != ([kind] if kind else []):
                count += 1
                failures += 1
                print(f"FAIL {prefix}{label}: fixture types {result}", flush=True)
                break

    try:
        with extension_git_http(root) as base:
            url = f"{base}/{name}.git"
            if builtin:
                post("clone explicit preview branch", "install", 200, {"url": url, "branch": "preview"},
                     {"version": "2.0.0", "display_name": "Preview", "extensionPath": f"<extensions>/{name}", "folderName": name})
                count += 1
                for directory in local:
                    status = subprocess.check_output(
                        ["git", "-C", directory / name, "rev-parse", "--is-shallow-repository", "HEAD"], text=True
                    ).splitlines()
                    if status != ["true", preview]:
                        failures += 1
                        print(f"FAIL builtin shallow preview checkout: {status}", flush=True)
                        break
                else:
                    print("PASS builtin shallow preview checkout", flush=True)
                post("delete explicitly cloned extension", "delete", 200,
                     expected=f"Extension has been deleted at <extensions>/{name}")
                print(f"{count - failures}/{count} builtin extension Git cases matched", flush=True)
                return bool(failures)
            discover("discover builtin extensions", None)
            post("reject malformed extension URL", "install", 400, {"url": "invalid"})
            post("reject unsupported extension URL scheme", "install", 400, {"url": "file:///fixture"})
            post("reject extension URL without a name", "install", 400, {"url": base})
            post("return not found for a missing extension", "version", 404,
                 expected=f"Directory does not exist at <extensions>/{name}")
            post("install shallow Git extension", "install", 200, {"url": url},
                 {"version": "1.0.0", "author": None, "extensionPath": f"<extensions>/{name}", "folderName": name})
            post("reject duplicate extension", "install", 409, {"url": url},
                 f"Directory already exists at <extensions>/{name}")
            post("reject invalid manifest and discard cloned extension", "install", 500, {"url": f"{base}/{bad_name}.git"})
            count += 1
            if any((directory / bad_name).exists() for directory in local):
                failures += 1
                print("FAIL system invalid manifest cleanup", flush=True)
            else:
                print("PASS system invalid manifest cleanup", flush=True)
            discover("discover user extension", "local")
            asset_url = f"/scripts/extensions/third-party/{name}/index.js"
            check("serve private extension script", "GET", asset_url, 200, expected="export const fixture = 1;\n")
            count += 1
            for server in clients:
                status, headers, _ = server.send("GET", asset_url)
                tag = headers.get("ETag", "")
                vary = {value.strip().lower() for value in headers.get("Vary", "").split(",")}
                cached = server.send("GET", asset_url, headers={"If-None-Match": tag})
                if (status != 200 or headers.get("Cache-Control") != "private, no-cache"
                        or "cookie" not in vary or "Last-Modified" in headers
                        or not re.fullmatch(r'"[a-f0-9]{64}"', tag)
                        or cached[0] != 304 or cached[2]):
                    failures += 1
                    print("FAIL system private extension revalidation", flush=True)
                    break
            else:
                print("PASS system private extension revalidation", flush=True)
            post("read current version", "version", 200,
                 expected={"currentBranchName": "main", "currentCommitHash": stable, "isUpToDate": True, "remoteUrl": url})
            new = advance()
            post("detect remote advance", "version", 200,
                 expected={"currentBranchName": "main", "currentCommitHash": stable, "isUpToDate": False, "remoteUrl": url})
            post("pull latest extension commit", "update", 200,
                 expected={"shortCommitHash": new[:7], "extensionPath": f"<extensions>/{name}",
                           "isUpToDate": False, "remoteUrl": url})
            post("report extension already updated", "update", 200,
                 expected={"shortCommitHash": new[:7], "extensionPath": f"<extensions>/{name}",
                           "isUpToDate": True, "remoteUrl": url})
            post("list local and remote extension branches", "branches", 200,
                 expected=[
                     {"current": True, "commit": new[:7], "name": "main", "label": "Updated manifest"},
                     {"current": False, "commit": new[:7], "name": "origin/main", "label": "Updated manifest"},
                     {"current": False, "commit": preview[:7], "name": "origin/preview", "label": "Preview manifest"},
                 ])
            post("switch through a remote-tracking branch", "switch", 204, payload | {"branch": "origin/preview"}, "")
            check("serve asset from switched branch", "GET", asset_url, 200, expected="export const fixture = 2;\n")
            post("reject an absent branch", "switch", 404, payload | {"branch": "missing"},
                 "Branch missing does not exist locally")
            post("switch back to local main", "switch", 204, payload | {"branch": "main"}, "")
            post("move local extension to global scope", "move", 204, payload | {"source": "local", "destination": "global"}, "")
            discover("discover moved extension in global scope", "global")
            check("serve public extension script", "GET", asset_url, 200, expected="export const fixture = 3;\n")
            for folder in local:
                (folder / name).mkdir()
                (folder / name / "manifest.json").write_text('{"version":"manual"}')
                (folder / name / "index.js").write_text("export const fixture = 9;\n")
            discover("prefer user entry in discovery when extension names collide", "local")
            check("resolve public file before profile file on collision", "GET", asset_url, 200,
                  expected="export const fixture = 3;\n")
            check("authenticated POST resolves the profile extension first", "POST", asset_url, 200,
                  expected="export const fixture = 9;\n")
            post("read non-Git manual extension version", "version", 200,
                 expected={"currentBranchName": "", "currentCommitHash": "", "isUpToDate": True, "remoteUrl": ""})
            post("refuse move over existing extension", "move", 409,
                 payload | {"source": "global", "destination": "local"}, "Destination directory already exists.")
            post("remove manually installed extension", "delete", 200,
                 expected=f"Extension has been deleted at <extensions>/{name}")
            check("authenticated POST falls back to the global extension", "POST", asset_url, 200,
                  expected="export const fixture = 3;\n")
            post("move global extension back to profile", "move", 204,
                 payload | {"source": "global", "destination": "local"}, "")
            post("uninstall cloned extension", "delete", 200,
                 expected=f"Extension has been deleted at <extensions>/{name}")
            for folder in local:
                (folder / name).mkdir()
            discover("skip a directory with no manifest", None)
            post("delete a leftover extension directory", "delete", 200,
                 expected=f"Extension has been deleted at <extensions>/{name}")
            post("missing global extension uses relative path", "version", 404, global_payload,
                 f"Directory does not exist at public/scripts/extensions/third-party/{name}")
            events = ",".join("eventTypes." + key for key in (
                "MESSAGE_SWIPED", "MESSAGE_SENT", "MESSAGE_RECEIVED", "MESSAGE_EDITED", "MESSAGE_UPDATED",
                "USER_MESSAGE_RENDERED", "CHARACTER_MESSAGE_RENDERED",
            ))
            helper = "\n".join((
                "var owners=new Map;",
                "function id(){return this.id}",
                "function make(map,key,factory){let item=map.get(key);if(item)return item;let value=factory();return map.set(key,value),value}",
                "function groups(){return make(owners,id.call(this),()=>new Map)}",
                "function entries(event){return make(groups.call(this),event,()=>new Map)}",
                "function makeHandle(event,wrapper){return {stop:()=>fRemove.call(this,event,wrapper)}}",
                "function register(event,fn,options={}){return make(entries.call(this,event),fn,()=>{"
                "let wrapper=(...args)=>{if(!entries.call(this,event)?.has(fn)){source.removeListener(event,wrapper);return}"
                f"if([{events}].some(fn=>fn===event)&&(args[0]=parseInt(args[0]),isNaN(args[0])))return;"
                "let result=fn(...args);return options.once&&fRemove.call(this,event,fn),result};return wrapper})}",
                "function fOn(event,fn){let wrapper=register.call(this,event,fn);return source.on(event,wrapper),makeHandle.call(this,event,wrapper)}",
                "function fOnce(event,fn){let wrapper=register.call(this,event,fn,{once:!0});return source.once(event,wrapper),makeHandle.call(this,event,wrapper)}",
                "function fFirst(event,fn){let wrapper=register.call(this,event,fn);return source.makeFirst(event,wrapper),makeHandle.call(this,event,wrapper)}",
                "function fLast(event,fn){let wrapper=register.call(this,event,fn);return source.makeLast(event,wrapper),makeHandle.call(this,event,wrapper)}",
                "function fRemove(event,fn){let entriesForEvent=entries.call(this,event);if(entriesForEvent){let wrapper=entriesForEvent.get(fn);"
                "wrapper&&(entriesForEvent.delete(fn),source.removeListener(event,wrapper))}}",
                "function fClearEvent(event){entries.call(this,event)?.forEach((wrapper,fn)=>{fRemove.call(this,event,fn)})}",
                "function fClearListener(fn){groups.call(this).forEach((entry,event)=>{fRemove.call(this,event,fn)})}",
                "function fClearAll(){groups.call(this).forEach((entry,event)=>{entry.forEach((entry,fn)=>{fRemove.call(this,event,fn)})}),"
                "owners.delete(id.call(this))}",
                "const api={_eventOn:fOn,_eventOnce:fOnce,_eventMakeFirst:fFirst,_eventMakeLast:fLast,"
                "_eventRemoveListener:fRemove,_eventClearEvent:fClearEvent,_eventClearListener:fClearListener,_eventClearAll:fClearAll};",
                "//# sourceMappingURL=index.js.map", "",
            ))
            manifest = {"homePage": "https://github.com/N0VI028/JS-Slash-Runner", "js": "dist/index.js"}
            helper_url = f"/scripts/extensions/third-party/{helper_name}/dist/index.js"
            for directory in local:
                (directory / helper_name / "dist").mkdir(parents=True)
                (directory / helper_name / "manifest.json").write_text(json.dumps(manifest))
                (directory / helper_name / "dist/index.js").write_text(helper)
            check("serve the same transformed Tavern Helper source", "GET", helper_url, 200)
            count += 1
            for server, directory in zip(clients, local):
                _, headers, body = server.send("GET", helper_url)
                tag = headers.get("ETag", "")
                revalidated = server.send("GET", helper_url, headers={"If-None-Match": tag})
                if (b"__tavernSprintHelperEventRegistry" not in body or b"sourceMappingURL=" in body
                        or not re.fullmatch(r'"[a-f0-9]{64}"', tag) or revalidated[0] != 304 or revalidated[2]):
                    failures += 1
                    print("FAIL system Tavern Helper transformation and conditional request", flush=True)
                    break
            else:
                print("PASS system Tavern Helper transformation and conditional request", flush=True)
            changed = helper.replace("options.once&&", "options.once||")
            for directory in local:
                (directory / helper_name / "dist/index.js").write_text(changed)
            records = check("keep unrecognized helper source intact after edit", "GET", helper_url, 200)
            count += 1
            expected = hashlib.sha256(changed.encode()).hexdigest()
            if any(record["body"].get("sha256") != expected for record in records):
                failures += 1
                print("FAIL system unrecognized helper source was modified", flush=True)
            else:
                print("PASS system unrecognized helper source was sent byte-for-byte", flush=True)
    finally:
        for folder in local + public:
            for fixture in (name, bad_name, helper_name):
                directory = folder / fixture
                if directory.is_dir():
                    shutil.rmtree(directory)
    print(f"{count - failures}/{count} extension management and asset cases matched", flush=True)
    return bool(failures)


def compare_models(node, rust, address, replies, trace, node_data, rust_data):
    count = failures = 0
    text = "/api/backends/text-completions"
    kobold = "/api/backends/kobold"
    known_models = {"data": [{"id": "fixture-model", "owned_by": "local"}]}
    reply = {"choices": [{"text": "A reply"}]}
    replies.update({
        "/generic/v1/models": (200, {}, known_models),
        "/generic/v1/completions": (200, {}, reply),
        "/redirect/v1/models": (302, {"Location": "/generic/v1/models"}, b""),
        "/bad/v1/models": (502, {}, b"offline"),
        "/gzip/v1/models": (200, {"Content-Type": "application/json", "Content-Encoding": "gzip"}, gzip.compress(json.dumps(known_models).encode())),
        "/malformed/v1/models": (200, {}, {"data": {"invalid": True}}),
        "/ooba/v1/models": (200, {}, known_models),
        "/ooba/v1/internal/model/info": (200, {}, {"model_name": "loaded.gguf"}),
        "/lmstudio/v1/models": (200, {"X-Powered-By": "Express"}, known_models),
        "/ollama/api/tags": (200, {}, {"models": [{"name": "llama:latest", "size": 123}]}),
        "/hf/info": (200, {}, {"model_id": "hf-fixture"}),
        "/tabby/v1/model/list": (200, {}, known_models),
        "/tabby/v1/model": (400, {}, b"no loaded model"),
        "/llama/props?model=Llama%20%E8%81%8A%E5%A4%A9%2FA": (200, {}, {"chat_template": "test\u0000", "other": None}),
        "/llama/props": (200, {}, {"chat_template": "test\u0000"}),
        "/missing-template/props": (200, {}, {"template": "other"}),
        "/llama/slots": (200, {}, [{"id": 7, "is_processing": False}]),
        "/llama/slots/7?action=save": (200, {}, {"saved": True}),
        "/llama/slots/7?action=restore": (200, {}, {"restored": True}),
        "/llama/slots/7?action=erase": (200, {}, {"erased": True}),
        "/llama/slots/8?action=erase": (503, {}, b"busy"),
        "/studio-vector/fixture-v1/models/embed:batchEmbedContents": (200, {}, {"embeddings": [{"values": [1, 0]}]}),
        "/vertex-vector/v1/publishers/google/models/embed:predict": (200, {}, {"predictions": [{"embeddings": {"values": [1, 0]}}]}),
        "/llama/v1/embeddings": (200, {}, {"data": [
            {"index": 1, "embedding": [0, 1]},
            {"index": 0, "embedding": [1, 0]},
        ]}),
        "/auth/v1/completions": (401, {}, b"upstream rejected"),
        "/sse/v1/completions": (200, {"Content-Type": "text/event-stream"}, (b"data: one\n\n", 0.025, b"data: [DONE]\n\n")),
        "/ollama/api/generate": (200, {}, {"response": "local caption"}),
        "/ollama/api/pull": (200, {}, {"status": "success"}),
        "/ollama-failure/api/pull": (404, {}, b"missing model"),
        "/ollama-empty/api/generate": (200, {}, {"response": ""}),
        "/ollama-sse/api/generate": (200, {}, (b'{"response":"', 0.04, "你好".encode() + b'","thinking":"plan"}\n', 0.04, b'{"done":true}\n')),
        "/vllm/v1/completions": (200, {}, reply),
        "/tabby/v1/auth/permission": (200, {}, {"permission": "admin"}),
        "/tabby/v1/download": (202, {}, b""),
        "/user-tabby/v1/auth/permission": (200, {}, {"permission": "user"}),
        "/api/extra/embeddings": (200, {}, {"model": "fixture", "data": [[{"index": 2, "embedding": [2]}], {"index": 0, "embedding": [0]}]}),
        "/api/extra/transcribe?fixture=1": (200, {}, {"text": "transcript", "segments": []}),
        "/api/extra/transcribe?fixture=fail": (403, {}, b"audio rejected"),
        "/kobold/api/v1/info/version": (200, {}, {"result": "1.2.3"}),
        "/kobold/api/extra/version": (200, {}, {"result": "4.5.6"}),
        "/kobold/api/v1/model": (200, {}, {"result": "fixture.gguf"}),
        "/kobold-readonly/api/v1/model": (200, {}, {"result": "ReadOnly"}),
        "/kobold/api/v1/generate": (200, {}, {"results": [{"text": "Kobold reply"}]}),
        "/kobold-busy/api/v1/generate": (503, {}, {"detail": {"msg": "Queue full"}}),
        "/kobold/api/extra/generate/stream": (200, {"Content-Type": "text/event-stream"}, (b"data: token\n\n", 0.025, b"data: [DONE]\n\n")),
        "/kobold-cancel/api/extra/generate/stream": (200, {"Content-Type": "text/event-stream"}, (b"data: token\n\n", 2.0, b"data: [DONE]\n\n")),
        "/kobold-cancel/api/extra/abort": (200, {}, {"ok": True}),
        "/kobold/api/extra/tokencount": (200, {}, {"value": 3, "ids": [10, 11, 12]}),
        "/token-tabby/v1/token/encode": (200, {}, {"length": 2, "tokens": [1, 2]}),
        "/token-llama/tokenize": (200, {}, {"tokens": [3, 4, 5]}),
        "/token-vllm/tokenize": (200, {}, {"tokens": [6], "count": 1}),
        "/token-aphrodite/v1/tokenize": (200, {}, {"count": 0, "ids": []}),
        "/token-ooba/v1/internal/encode": (200, {}, {"ids": [7]}),
    })

    def check(label, endpoint, payload, code=200, expected=NO_BODY, sent=None, headers=None):
        nonlocal count, failures
        count += 1
        records = []
        captures = []
        for server in (node, rust):
            start = len(trace)
            records.append(snapshot(server.send("POST", endpoint, payload, headers)))
            captures.append(trace[start:])
        left, right = records
        # Kobold's independent capability probes can complete in any order.
        normalized = [sorted(received, key=lambda call: call["path"]) if endpoint == f"{kobold}/status" else received
                      for received in captures]
        if left["status"] != code or expected is not NO_BODY and left["body"] != expected:
            failures += 1
            print(f"FAIL {label}: unexpected baseline {left}", flush=True)
        elif left != right:
            failures += 1
            print(f"FAIL {label}: {difference(left, right)}", flush=True)
        elif normalized[0] != normalized[1]:
            failures += 1
            print(f"FAIL {label} outbound contract: {difference(*normalized)}", flush=True)
        elif sent is not None and not sent(captures[0]):
            failures += 1
            print(f"FAIL {label}: unexpected outbound {captures[0]}", flush=True)
        else:
            print(f"PASS {label}", flush=True)

    def api(path, kind, **fields):
        return {"api_server": address + path, "api_type": kind, **fields}

    def last(path, body=NO_BODY, **headers):
        return lambda records: bool(records) and records[-1]["path"] == path and (
            body is NO_BODY or records[-1]["body"] == body
        ) and all(records[-1]["headers"].get(key.replace("_", "-")) == value for key, value in headers.items())

    none = lambda records: not records
    token = "/api/tokenizers/remote"
    check("remote Kobold count uses the API root directly", f"{token}/kobold/count",
          {"url": address + "/kobold/api/", "text": None}, expected={"count": 3, "ids": [10, 11, 12]},
          sent=last("/kobold/api/extra/tokencount", {"prompt": "null"},
                    authorization=None, x_model_fixture=None))
    remote_cases = (
        ("tabby", "/token-tabby", "/v1/token/encode", {"text": "你好", "add_bos_token": False,
          "encode_special_tokens": False}, {"count": 2, "ids": [1, 2]}, "Bearer synthetic-tabby"),
        ("koboldcpp", "", "/api/extra/tokencount", {"prompt": "你好", "special": False},
          {"error": True}, "Bearer synthetic-kobold"),
        ("llamacpp", "/token-llama", "/tokenize", {"model": "t", "content": "你好"},
          {"count": 3, "ids": [3, 4, 5]}, "Bearer synthetic-llamacpp"),
        ("vllm", "/token-vllm", "/tokenize", {"model": "t", "prompt": "你好"},
          {"count": 1, "ids": [6]}, None),
        ("aphrodite", "/token-aphrodite", "/v1/tokenize", {"model": "t", "prompt": "你好"},
          {"count": 0, "ids": []}, None),
        ("ooba", "/token-ooba", "/v1/internal/encode", {"text": "你好"}, {"ids": [7]}, None),
    )
    for kind, base, suffix, payload, expected, authorization in remote_cases:
        check(f"{kind} remote tokenization preserves path, payload and response",
              f"{token}/textgenerationwebui/encode",
              {"url": address + base + "/v1/", "api_type": kind, "model": "t", "text": "你好"},
              expected=expected, sent=last(base + suffix, payload, authorization=authorization,
                                           x_model_fixture="shared"))
    check("unsupported remote tokenizer sends no requests", f"{token}/textgenerationwebui/encode",
          {"url": address, "api_type": "generic"}, 400, "Bad Request", sent=none)
    check("text models generic status", f"{text}/status", api("/generic/v1/", "generic"),
          expected={"result": "fixture-model", **known_models}, sent=last("/generic/v1/models", authorization="Bearer synthetic-active"))
    check("text models same-host redirect", f"{text}/status", api("/redirect", "generic"),
          expected={"result": "fixture-model", **known_models}, sent=last("/generic/v1/models", authorization="Bearer synthetic-active"))
    check("text models decompress upstream model list", f"{text}/status", api("/gzip", "generic"),
          expected={"result": "fixture-model", **known_models})
    check("text models upstream unavailable", f"{text}/status", api("/bad", "generic"), 400, "Bad Request")
    check("text models malformed list", f"{text}/status", api("/malformed", "generic"), 400, "Bad Request")
    check("text models ooba probes tokenization", f"{text}/status", api("/ooba", "ooba"),
          expected={"result": "loaded.gguf", **known_models}, sent=last("/ooba/v1/internal/model/info"))
    check("text models LM Studio avoids ooba probes", f"{text}/status", api("/lmstudio", "ooba"),
          expected={"result": "fixture-model", **known_models}, sent=lambda records: len(records) == 1)
    check("text models Ollama maps tags", f"{text}/status", api("/ollama", "ollama"),
          expected={"result": "llama:latest", "data": [{"id": "llama:latest", "name": "llama:latest", "size": 123}]})
    check("text models HuggingFace normalizes model list", f"{text}/status", api("/hf", "huggingface"),
          expected={"result": "Valid", "data": []})
    check("text models Tabby reports no loaded model", f"{text}/status", api("/tabby", "tabby"),
          expected={"result": "None", **known_models})
    check("text models props rejects a missing URL", f"{text}/props", {}, 400, "Bad Request", sent=none)
    check("text models props repairs llama.cpp terminator and computes hash", f"{text}/props",
          api("/llama/v1", "llamacpp", model="Llama 聊天/A"),
          expected={"chat_template": "test\n", "chat_template_hash": hashlib.sha256(b"test\n").hexdigest(), "other": None})
    check("text models props rejects missing chat template", f"{text}/props", api("/missing-template", "llamacpp"),
          500, "Internal Server Error")
    check("text models generic credentials and request allowlist", f"{text}/generate",
          api("/generic/v1", "generic", model="fixture", prompt="Hello", stream=False,
              secret_id="selected-fixture", stop=["a", "b", "c", "d", "e"], extra="ignored", seed=None),
          expected=reply, sent=last("/generic/v1/completions",
                                    {"model": "fixture", "prompt": "Hello", "stream": False, "stop": ["a", "b", "c", "d"], "seed": None},
                                    authorization="Bearer synthetic-selected", x_model_fixture="shared"))
    check("text models non-stream upstream error envelope", f"{text}/generate", api("/auth", "generic", prompt="Hello"),
          expected={"error": True, "status": 401, "response": "upstream rejected"})
    check("text models stream forwards byte sequence", f"{text}/generate", api("/sse", "generic", stream=True),
          expected="data: one\n\ndata: [DONE]\n\n")
    check("text models stream maps upstream 401 to 400", f"{text}/generate", api("/auth", "generic", stream=True),
          400, "upstream rejected")
    check("text models reject a missing server field", f"{text}/generate", {}, 400, "Bad Request", sent=none)
    check("text models private-address filter enforces configured addresses", f"{text}/generate",
          {"api_server": address.replace("127.0.0.1", "127.0.0.2"), "api_type": "generic"},
          expected={"error": True, "status": "UNKNOWN", "response":
                    f"request to {address.replace('127.0.0.1', '127.0.0.2')}/v1/completions failed, reason: "
                    "Blocked request to private IP address: 127.0.0.2. To allow it, add the address or its range to privateAddressWhitelist.allowedRanges in config.yaml."},
          sent=none)
    check("text models vLLM sampler allowlist", f"{text}/generate",
          api("/vllm", "vllm", prompt="fixture", guided_regex=".*", extra=True),
          expected=reply, sent=last("/vllm/v1/completions", {"prompt": "fixture", "guided_regex": ".*"}))
    check("text models reject Mancer URLs outside the provider", f"{text}/generate",
          api("/mancer", "mancer", prompt="fixture"), 400, "Bad Request", sent=none)
    check("text models Ollama options and config", f"{text}/generate",
          api("/ollama", "ollama", model="llama", prompt="fixture", num_batch=1, min_p=0.1, extra=True),
          expected={"response": "local caption"},
          sent=last("/ollama/api/generate", {"model": "llama", "prompt": "fixture", "stream": False,
                                           "keep_alive": 420, "raw": True, "options": {"num_batch": 24, "min_p": 0.1}}))
    check("text models Ollama JSON converted to SSE", f"{text}/generate", api("/ollama-sse", "ollama", model="llama", stream=True),
          expected='data: {"choices":[{"text":"你好","thinking":"plan"}]}\n\n'
                   'data: {"choices":[{"text":"","thinking":""}]}\n\ndata: [DONE]\n\n')
    check("Ollama pull success", f"{text}/ollama/download", api("/ollama/", "ollama", name="fixture"),
          expected={"ok": True}, sent=last("/ollama/api/pull", {"name": "fixture", "stream": False}))
    check("Ollama pull failure", f"{text}/ollama/download", api("/ollama-failure", "ollama", name="fixture"),
          500, {"error": True})
    check("Ollama caption request", f"{text}/ollama/caption-image",
          {"server_url": address + "/ollama/v1", "model": "vision", "image": "aW1hZ2U=", "prompt": "explain"},
          expected={"caption": "local caption"}, sent=last("/ollama/api/generate",
          {"model": "vision", "images": ["aW1hZ2U="], "prompt": "explain", "stream": False}))
    check("Ollama empty caption", f"{text}/ollama/caption-image", {"server_url": address + "/ollama-empty", "model": "vision"},
          500, {"error": True})
    check("llama.cpp tool props preserves raw template", f"{text}/llamacpp/props", {"server_url": address + "/llama/v1"},
          expected={"chat_template": "test\u0000"})
    check("llama.cpp slot info", f"{text}/llamacpp/slots", {"server_url": address + "/llama", "action": "info"},
          expected=[{"id": 7, "is_processing": False}])
    for action, result in (("save", "saved"), ("restore", "restored"), ("erase", "erased")):
        arguments = {"server_url": address + "/llama", "action": action, "id_slot": 7, "filename": "fixture.bin"}
        check(f"llama.cpp slot {action}", f"{text}/llamacpp/slots", arguments, expected={result: True},
              sent=last(f"/llama/slots/7?action={action}", {} if action == "erase" else {"filename": "fixture.bin"}))
    check("llama.cpp slot failure", f"{text}/llamacpp/slots", {"server_url": address + "/llama", "action": "erase", "id_slot": "8"},
          500, {"error": True})
    check("llama.cpp rejects non-numeric slot", f"{text}/llamacpp/slots", {"server_url": address + "/llama", "action": "erase", "id_slot": "none"},
          400, "Bad Request", sent=none)
    check("Tabby permits administrator downloads", f"{text}/tabby/download", api("/tabby/", "tabby", model="fixture"),
          expected={"ok": True}, sent=last("/tabby/v1/download", authorization="Bearer synthetic-tabby", x_api_key="synthetic-tabby"))
    check("Tabby rejects non-admin download", f"{text}/tabby/download", api("/user-tabby", "tabby", model="fixture"),
          403, {"error": True}, sent=lambda records: len(records) == 1)
    check("Kobold status probes versions and model", f"{kobold}/status", {"api_server": address + "/kobold/api"},
          expected={"koboldUnitedVersion": "1.2.3", "koboldCppVersion": "4.5.6", "model": "fixture.gguf"})
    check("Kobold status omits unavailable cpp version", f"{kobold}/status", {"api_server": address + "/kobold-readonly/api"},
          expected={"koboldUnitedVersion": "0.0.0", "model": "no_connection"})
    kobold_options = {"prompt": "fixture", "use_story": False, "use_memory": False,
                      "use_authors_note": False, "use_world_info": False}
    check("Kobold GUI settings omit local sampling", f"{kobold}/generate",
          {"api_server": address + "/kobold/api", "prompt": "fixture", "gui_settings": True, "top_p": 0.8, "max_length": 10},
          expected={"results": [{"text": "Kobold reply"}]}, sent=last("/kobold/api/v1/generate", kobold_options | {"max_length": 10}))
    check("Kobold local sampler settings and stop", f"{kobold}/generate",
          {"api_server": address + "/kobold/api", "prompt": "fixture", "top_p": 0.8, "stop_sequence": ["end"], "singleline": 1},
          expected={"results": [{"text": "Kobold reply"}]},
          sent=last("/kobold/api/v1/generate", kobold_options | {"top_p": 0.8, "stop_sequence": ["end"], "singleline": True},
                    x_model_fixture="shared"))
    check("Kobold normalizes structured upstream errors", f"{kobold}/generate", {"api_server": address + "/kobold-busy/api"},
          400, {"error": {"message": "Queue full"}})
    check("Kobold streaming forwards SSE", f"{kobold}/generate", {"api_server": address + "/kobold/api", "streaming": True},
          expected="data: token\n\ndata: [DONE]\n\n")
    check("Kobold embeddings sort indices and flatten rows", f"{kobold}/embed",
          {"server": address + "/configured/prefix", "items": ["b", "a"]},
          expected={"model": "fixture", "embeddings": [[0], [2]]},
          sent=last("/api/extra/embeddings", {"input": ["b", "a"]}, authorization="Bearer synthetic-kobold"))
    wave = b"RIFFsynthetic"
    audio, audio_headers = multipart_form([("server", address + "/prefix?fixture=1")], wave, "fixture.wav", "audio/wav")
    check("Kobold transcription converts a multipart file", f"{kobold}/transcribe-audio", audio,
          expected={"text": "transcript", "segments": []}, headers=audio_headers,
          sent=last("/api/extra/transcribe?fixture=1", {"prompt": "", "audio_data": base64.b64encode(wave).decode()},
                    authorization="Bearer synthetic-kobold"))
    audio, audio_headers = multipart_form([("server", address + "/prefix?fixture=fail")], wave, "fixture.wav", "audio/wav")
    check("Kobold transcription forwards upstream rejection", f"{kobold}/transcribe-audio", audio,
          500, "audio rejected", headers=audio_headers)
    audio, audio_headers = multipart_form([("server", address)])
    check("Kobold transcription requires an audio file", f"{kobold}/transcribe-audio", audio, 400, "Bad Request", sent=none, headers=audio_headers)

    vector = "/api/vector"
    vector_body = {
        "collectionId": "Vector Fixture", "source": "webllm", "model": "fixture",
        "embeddings": {"query": [1, 0], "first": [1, 0], "second": [0, 1]},
    }
    check("vector rejects missing collection", f"{vector}/list", {"source": "webllm"}, 400, "Bad Request")
    check("vector inserts Vectra-compatible items", f"{vector}/insert", vector_body | {
        "items": [{"hash": 11, "text": "first", "index": 0},
                  {"hash": 12, "text": "second", "index": 1}],
    }, expected="OK")
    check("vector lists stored hashes", f"{vector}/list", vector_body, expected=[11, 12])
    check("vector query preserves Vectra scores and hash ordering", f"{vector}/query",
          vector_body | {"searchText": "query", "topK": 2, "threshold": 0.1},
          expected={"metadata": [{"hash": 11, "text": "first", "index": 0}], "hashes": [11, 12]})
    index_path = "default-user/vectors/webllm/Vector Fixture/fixture/index.json"
    node_index, rust_index = (directory / index_path for directory in (node_data, rust_data))
    node_bytes, rust_bytes = node_index.read_bytes(), rust_index.read_bytes()
    node_index.write_bytes(rust_bytes)
    rust_index.write_bytes(node_bytes)
    check("Node and Rust query each other's stored vector indexes", f"{vector}/query",
          vector_body | {"searchText": "query", "topK": 2, "threshold": 0.1},
          expected={"metadata": [{"hash": 11, "text": "first", "index": 0}], "hashes": [11, 12]})
    check("vector query merges collections before top K", f"{vector}/query-multi",
          vector_body | {"collectionIds": ["Vector Fixture", "Empty Fixture"], "searchText": "query",
                         "topK": 2, "threshold": 0.1},
          expected={"Vector Fixture": {"hashes": [11], "metadata": [
              {"hash": 11, "text": "first", "index": 0}]}})
    check("vector deletes by numeric hash", f"{vector}/delete", vector_body | {"hashes": [11]}, expected="OK")
    check("vector list reflects deletion", f"{vector}/list", vector_body, expected=[12])
    check("vector purge removes a collection", f"{vector}/purge", {"collectionId": "Vector Fixture"}, expected="OK")

    local_vector = {
        "collectionId": "Provider Fixture", "source": "llamacpp", "model": "fixture",
        "apiUrl": address + "/llama/v1",
        "items": [{"hash": 21, "text": "first", "index": 0},
                  {"hash": 22, "text": "second", "index": 1}],
    }
    check("vector llama.cpp provider sorts embeddings and applies configured headers",
          f"{vector}/insert", local_vector, expected="OK",
          sent=last("/llama/v1/embeddings", {"input": ["first", "second"], "model": "fixture"},
                    authorization="Bearer synthetic-llamacpp", x_model_fixture="shared"))
    check("vector Google Studio sends the configured API version and model", f"{vector}/insert",
          local_vector | {"source": "palm", "model": "embed", "reverse_proxy": address + "/studio-vector",
                          "proxy_password": "fixture-studio", "items": local_vector["items"][:1]},
          expected="OK", sent=last("/studio-vector/fixture-v1/models/embed:batchEmbedContents",
                                  {"requests": [{"model": "models/embed", "content": {"parts": [{"text": "first"}]}}]},
                                  x_goog_api_key="fixture-studio"))
    check("vector Vertex uses the media authentication contract", f"{vector}/insert",
          local_vector | {"source": "vertexai", "api": "vertexai", "model": "embed",
                          "reverse_proxy": address + "/vertex-vector", "proxy_password": "fixture-vertex",
                          "items": local_vector["items"][:1]},
          expected="OK", sent=last("/vertex-vector/v1/publishers/google/models/embed:predict",
                                  {"instances": [{"content": "first"}]}, authorization="Bearer fixture-vertex"))
    check("vector purge all removes indexed sources", f"{vector}/purge-all", {}, expected="OK")

    for data_root in (node_data, rust_data):
        index_file = data_root / "default-user/vectors/webllm/Vector Fixture/fixture/index.json"
        index_file.parent.mkdir(parents=True, exist_ok=True)
        index_file.write_text("{corrupted", encoding="utf-8")
    check("vector removes a corrupted index and redirects for regeneration", f"{vector}/list",
          vector_body, 307)
    check("vector reports a missing local Transformers model without downloading", f"{vector}/query",
          {"collectionId": "Local Model Fixture", "source": "transformers", "searchText": "fixture"},
          500, "Internal Server Error", sent=none)
    for directory in (node_data, rust_data):
        seed_embedding_fixture(directory)
    local_embedding = {"collectionId": "ONNX Fixture", "source": "transformers"}
    check("vector loads an offline ONNX model and embeds stored text", f"{vector}/insert",
          local_embedding | {"items": local_vector["items"]}, expected="OK", sent=none)
    check("vector queries the offline ONNX model", f"{vector}/query",
          local_embedding | {"searchText": "first", "threshold": 0.5},
          expected={"metadata": [local_vector["items"][0]], "hashes": [21, 22]}, sent=none)

    count += 1
    cancellation = []
    for server in (node, rust):
        start = len(trace)
        payload = json.dumps({"api_server": address + "/kobold-cancel/api", "streaming": True, "can_abort": True}).encode()
        stream = request.Request(server.url + f"{kobold}/generate", payload,
                                 {"Content-Type": "application/json", "X-CSRF-Token": server.csrf})
        with server.opener.open(stream, timeout=5) as response:
            first = response.readline()
        deadline = time.monotonic() + 1.2
        while time.monotonic() < deadline and not any(call["path"] == "/kobold-cancel/api/extra/abort" for call in trace[start:]):
            time.sleep(0.025)
        cancellation.append((first, [call["path"] for call in trace[start:]]))
    if cancellation == [(b"data: token\n", ["/kobold-cancel/api/extra/generate/stream", "/kobold-cancel/api/extra/abort"])] * 2:
        print("PASS Kobold cancellation reaches upstream after downstream disconnect", flush=True)
    else:
        failures += 1
        print(f"FAIL Kobold cancellation after downstream disconnect: {cancellation}", flush=True)
    print(f"{count - failures}/{count} model set and streaming cases matched", flush=True)
    return bool(failures)


def compare_chat_completion(node, rust, address, replies, trace):
    count = failures = 0
    route = "/api/backends/chat-completions"
    caption = "/api/openai/caption-image"
    openai = address + "/chat-fixture/v1"
    custom = address + "/chat-custom/v1"
    models = {"data": [{"id": "fixture-model"}]}
    completion = {"choices": [{"message": {"role": "assistant", "content": "fixture answer"}}]}
    replies.update({
        "/chat-fixture/v1/models": (200, {}, models),
        "/chat-fixture/v1/chat/completions": (200, {}, completion),
        "/chat-fixture/v1/completions": (200, {}, {"choices": [{"text": "legacy"}]}),
        "/chat-custom/v1/models": (200, {}, models),
        "/chat-custom/v1/chat/completions": (200, {}, completion),
        "/chat-stream/v1/chat/completions": (200, {"Content-Type": "text/event-stream"},
                                             (b"data: first\n\n", 0.025, b"data: [DONE]\n\n")),
        "/chat-busy/v1/models": (429, {}, b"upstream unavailable"),
        "/chat-busy/v1/chat/completions": (429, {}, {"error": {"type": "insufficient_quota"}}),
        "/chat-rejected/v1/chat/completions": (401, {}, b"Credential synthetic-openai-selected rejected."),
        "/chat-redirect/v1/models": (302, {"Location": "/chat-custom/v1/models"}, b""),
        "/chat-redirect/v1/chat/completions": (307, {"Location": "/chat-custom/v1/chat/completions"}, b""),
        "/chat-caption-empty/v1/chat/completions": (200, {}, {"choices": []}),
        "/chat-caption-cohere/v1/chat/completions": (200, {}, {"message": {"content": [{"text": "alternate caption"}]}}),
    })
    messages = [{"role":"user", "content": "fixture prompt"}]
    reference = {"mode": "reference", "key": "api_key_openai", "id": "openai-selected", "endpoint": custom}
    policy = {"mode": "bearer", "required": True}
    envelope = {"version": 1, "auth": policy, "credential": reference}
    openai_body = {"chat_completion_source": "openai", "reverse_proxy": openai, "proxy_password": "synthetic-reverse",
                   "model": "fixture-model", "messages": messages}
    custom_body = {"chat_completion_source": "custom", "custom_url": custom, "custom_auth": envelope,
                   "model": "fixture-model", "messages": messages}

    def check(name, endpoint, payload, code=200, expected=NO_BODY, upstream=NO_BODY):
        nonlocal count, failures
        count += 1
        records = []
        for server in (node, rust):
            start = len(trace)
            reply = snapshot(server.send("POST", endpoint, payload))
            records.append(reply | {"upstream": trace[start:]})
        left, right = records
        if left != right:
            failures += 1
            print(f"FAIL {name}: {difference(left, right)}", flush=True)
        elif left["status"] != code or expected is not NO_BODY and left["body"] != expected:
            failures += 1
            print(f"FAIL {name}: unexpected baseline response {left['status']}, {left['body']}", flush=True)
        elif upstream is not NO_BODY and not upstream(left["upstream"]):
            failures += 1
            print(f"FAIL {name}: unexpected upstream {left['upstream']}", flush=True)
        else:
            print(f"PASS {name}", flush=True)

    def sent(path, payload=NO_BODY, **headers):
        return lambda calls: len(calls) == 1 and calls[0]["path"] == path and (
            payload is NO_BODY or calls[0]["body"] == payload
        ) and all(calls[0]["headers"].get(key.replace("_", "-")) == value for key, value in headers.items())

    none = lambda calls: not calls
    check("chat models use OpenAI reverse proxy auth", f"{route}/status", openai_body,
          expected=models, upstream=sent("/chat-fixture/v1/models", authorization="Bearer synthetic-reverse"))
    check("chat models report upstream errors", f"{route}/status", openai_body | {"reverse_proxy": address + "/chat-busy/v1"},
          expected={"error": True, "data": {"data": []}})
    check("chat models validate missing key", f"{route}/status", {"chat_completion_source": "openai", "secret_id": "missing"},
          400, {"error": True}, none)
    check("chat models reject unknown source", f"{route}/status", {"chat_completion_source": "unknown"},
          400, {"error": True}, none)
    check("chat models support provider-specific reverse proxy", f"{route}/status",
          openai_body | {"chat_completion_source": "mistralai"}, expected=models,
          upstream=sent("/chat-fixture/v1/models", authorization="Bearer synthetic-reverse"))
    check("OpenAI output token selection and nested additional parameters", f"{route}/generate",
          openai_body | {"max_completion_tokens": 256, "additional_parameters": {
              "include_body": "- options: {first: 1, skip: 2}\n- options: {second: 3}\n- max_completion_tokens: 400",
              "exclude_body": "[options.skip]", "include_headers": "X-Tenant: fixture\nAuthorization: ignored",
          }}, expected=completion,
          upstream=sent("/chat-fixture/v1/chat/completions", {"model": "fixture-model", "messages": messages,
                        "max_completion_tokens": 400, "options": {"first": 1, "second": 3}},
                        authorization="Bearer synthetic-reverse", x_tenant="fixture"))
    check("chat generate sends OpenAI audio parts and null fields", f"{route}/generate",
          openai_body | {"messages": [{"role": "user", "content": [
              {"type": "audio_url", "audio_url": {"url": "data:audio/wav;base64,Zm9v"}}, {"type": "text", "text": "Hear this"},
          ]}], "stop": [], "temperature": None, "logprobs": 2, "tool_choice": "none",
                         "tools": [{"type":"function","function":{"name":"fixture"}}], "response_format": {"type":"json_object"}},
          expected=completion,
          upstream=sent("/chat-fixture/v1/chat/completions", {"messages": [{"role": "user", "content": [
              {"type": "input_audio", "input_audio": {"data": "Zm9v", "format": "wav"}}, {"type": "text", "text": "Hear this"},
          ]}], "model":"fixture-model", "stop": [], "temperature": None, "logprobs":True, "top_logprobs": 2,
                     "tools":[{"type":"function","function":{"name":"fixture"}}], "tool_choice":"none"}))
    check("chat text completion uses a raw prompt and numeric logprobs", f"{route}/generate",
          openai_body | {"messages": "raw prompt", "stop": ["end"], "logprobs": 2},
          expected={"choices": [{"text": "legacy"}]},
          upstream=sent("/chat-fixture/v1/completions", {"prompt": "raw prompt", "model":"fixture-model", "stop":["end"], "logprobs":2}))
    check("chat text completion converts message roles", f"{route}/generate",
          openai_body | {"model": "text-davinci-003", "messages": [
              {"role": "system", "content": "Instruction"}, {"role": "system", "name": "Narrator", "content": "Example"},
              {"role": "user", "content": "Hello"},
          ]}, expected={"choices": [{"text": "legacy"}]},
          upstream=sent("/chat-fixture/v1/completions", {"prompt": "System: Instruction\nNarrator: Example\nuser: Hello\nassistant:", "model": "text-davinci-003"}))
    check("chat reasoning and verbosity follow model rules", f"{route}/generate",
          openai_body | {"model":"gpt-5.3-chat-latest", "reasoning_effort":"max", "verbosity":"low"},
          expected=completion,
          upstream=sent("/chat-fixture/v1/chat/completions", {"messages": messages, "model": "gpt-5.3-chat-latest",
                                                            "reasoning_effort":"medium", "verbosity":"low"}))
    check("chat HTTP error distinguishes exhausted quota", f"{route}/generate",
          openai_body | {"reverse_proxy": address + "/chat-busy/v1"},
          expected={"error": {"message": "Too Many Requests"}, "quota_error": True})
    check("chat generation forwards SSE", f"{route}/generate", openai_body | {"reverse_proxy": address + "/chat-stream/v1", "stream": True},
          expected="data: first\n\ndata: [DONE]\n\n")
    check("chat moonshot applies reasoning policy and assistant prefix", f"{route}/generate",
          openai_body | {"chat_completion_source": "moonshot", "include_reasoning": True,
                         "messages": messages + [{"role":"assistant", "content":"start"}]},
          expected=completion, upstream=sent("/chat-fixture/v1/chat/completions",
                            {"messages": messages + [{"role":"assistant", "content":"start", "partial": True}],
                             "model": "fixture-model", "thinking": {"type":"enabled"}}))
    check("chat custom models reads exact selected key", f"{route}/status", custom_body,
          expected=models, upstream=sent("/chat-custom/v1/models", authorization="Bearer synthetic-openai-selected"))
    check("chat custom approves canonical API root and key header", f"{route}/status", custom_body | {
        "custom_url": f"{custom}///", "custom_auth": envelope | {"auth": {"mode":"header", "name":"x-fixture-key", "required":True}},
    }, expected=models, upstream=sent("/chat-custom/v1/models", x_fixture_key="synthetic-openai-selected", authorization=None))
    check("chat custom models treats explicit optional no-key correctly", f"{route}/status",
          custom_body | {"custom_auth": envelope | {"auth": {"mode":"bearer", "required":False}, "credential": {"mode":"none"}}},
          expected=models, upstream=sent("/chat-custom/v1/models", authorization=None))
    check("chat custom legacy fallback still reads per-user custom key", f"{route}/status",
          {key: value for key, value in custom_body.items() if key != "custom_auth"},
          expected=models, upstream=sent("/chat-custom/v1/models", authorization="Bearer synthetic-legacy-custom"))
    check("chat custom captured Manual key binds the stored ID", f"{route}/generate", custom_body | {
        "custom_auth": envelope | {"auth":{"mode":"bearer", "required":False}, "credential":{"mode":"legacy-custom", "id": "manual-id"}},
    }, expected=completion, upstream=sent("/chat-custom/v1/chat/completions", authorization="Bearer synthetic-legacy-custom"))
    rejected = (
        ("unbound credential", {"custom_auth": envelope | {"credential":{"mode":"unbound"}}},
         "Choose a stored key before making this request."),
        ("missing credential ID", {"custom_auth": envelope | {"credential": reference | {"id":"deleted"}}},
         "The selected key no longer exists. Choose a stored key."),
        ("mismatched API root", {"custom_auth": envelope | {"credential": reference | {"endpoint": address + "/other/v1"}}},
         "The key is not approved for this exact API root. Select it again."),
        ("ineligible credential category", {"custom_auth": envelope | {"credential": reference | {"key":"vertexai_service_account_json"}}},
         "Choose an eligible Chat Completion key."),
        ("forbidden transport key header", {"custom_auth": envelope | {"auth":{"mode":"header", "name":"Cookie", "required":True}}},
         "auth.name must be a plain header name such as x-api-key."),
        ("wrong version", {"custom_auth": envelope | {"version":2}}, "Unsupported Custom authentication envelope."),
        ("remove required authentication", {"custom_auth": envelope | {"credential":{"mode":"none"}}},
         "Required authentication must be bound or unbound."),
        ("inject alternate Authorization header", {"custom_include_headers": "- authorization: synthetic-other"},
         "Credential headers are reserved for the core key picker."),
        ("override configured provider key header", {"custom_auth": envelope | {
            "auth":{"mode":"header", "name":"X-Fixture-Key", "required":True}}, "custom_include_headers":"x-fixture-key: different"},
         "The key header of this connection is reserved for the core key picker."),
        ("include local connection metadata", {"custom_include_body": "credential: fixture"},
         "Local connection metadata cannot be included in the upstream body."),
        ("invalid YAML", {"custom_include_body": "foo: [invalid"}, "Invalid YAML in custom_include_body."),
        ("invalid YAML shape", {"custom_include_headers": "a header name"},
         "custom_include_headers must be a YAML mapping or an array of mappings."),
    )
    for label, fields, error_message in rejected:
        check(f"chat custom rejects {label}", f"{route}/generate", custom_body | fields,
              400, {"error":{"code":"CUSTOM_AUTH", "message": error_message}}, none)

    schema = {"$schema": "https://example.invalid/schema", "$defs": {
        "Nested": {"type": "object", "properties": {"next": {"$ref": "#/$defs/Nested"}}},
    }, "type": "object", "properties": {"nested": {"$ref": "#/$defs/Nested"}, "broken": {"$ref": "#/$defs/Absent"}}}
    check("chat custom applies YAML, flattens schema and preserves explicit null", f"{route}/generate", custom_body | {
        "custom_include_body":"- injected: fixture\n- top_k: 8", "custom_exclude_body":"[top_k]",
        "custom_include_headers": "X-Tenant: profile-a", "max_tokens":None, "secret_id": "ignored",
        "json_schema":{"name":"nested", "strict":False, "value":schema},
    }, expected=completion,
          upstream=sent("/chat-custom/v1/chat/completions", {"messages":messages, "model":"fixture-model", "injected":"fixture",
                        "max_tokens":None, "response_format": {"type":"json_schema", "json_schema":{"name":"nested","strict":False,
                        "schema":{"type":"object","properties":{"nested":{"type":"object","properties":{"next":{}}},"broken":{}}}}}},
                        authorization="Bearer synthetic-openai-selected", x_tenant="profile-a"))
    redirect = address + "/chat-redirect/v1"
    redirected = custom_body | {"custom_url": redirect, "custom_auth": envelope | {"credential":reference | {"endpoint":redirect}}}
    check("chat custom status forbids redirecting selected credentials", f"{route}/status", redirected,
          expected={"error":True}, upstream=sent("/chat-redirect/v1/models"))
    check("chat custom generate forbids redirecting selected credentials", f"{route}/generate", redirected, 502,
          {"error": {"message": f"uri requested responds with a redirect, redirect mode is set to error: {redirect}/chat/completions"}},
          sent("/chat-redirect/v1/chat/completions"))
    check("chat custom keyless connections can follow redirects", f"{route}/generate",
          redirected | {"custom_auth": envelope | {"auth":{"mode":"none"}, "credential":{"mode":"none"}}},
          expected=completion, upstream=lambda calls: len(calls) == 2 and all("authorization" not in call["headers"] for call in calls))
    echo = address + "/chat-rejected/v1"
    echoed = custom_body | {"custom_url": echo, "custom_auth": envelope | {"credential":reference | {"endpoint":echo}}}
    check("chat custom streaming error redacts chosen key", f"{route}/generate", echoed | {"stream":True}, 400,
          "Credential [redacted key] rejected.", sent("/chat-rejected/v1/chat/completions"))
    check("chat custom buffered error keeps status-only message", f"{route}/generate", echoed,
          expected={"error":{"message":"Unauthorized"}, "quota_error":False})
    caption_body = {"api":"custom", "server_url":custom, "custom_auth":envelope, "model":"fixture-vision",
                    "image":"data:image/png;base64,Zm9v", "prompt":"Describe", "custom_include_body":"sentinel: present",
                    "custom_include_headers":"X-Tenant: vision"}
    check("caption custom reuses selected credential and builds multimodal prompt", caption, caption_body,
          expected={"caption":"fixture answer"}, upstream=sent("/chat-custom/v1/chat/completions", {
              "model":"fixture-vision", "messages":[{"role":"system", "content":"Use a single description."},
              {"role":"user", "content":[{"type":"text","text":"Describe"},
                 {"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}]}], "sentinel":"present",
          }, authorization="Bearer synthetic-openai-selected", x_tenant="vision"))
    check("caption custom redacts returned upstream error", caption, caption_body | {
        "server_url": echo, "custom_auth": envelope | {"credential": reference | {"endpoint":echo}},
    }, 500, "Credential [redacted key] rejected.")
    check("caption custom rejects an unauthorized root before sending", caption, caption_body | {"server_url": echo}, 400,
          {"error":{"code":"CUSTOM_AUTH", "message":"The key is not approved for this exact API root. Select it again."}}, none)
    for path, code, expected in (("/chat-caption-empty", 500, "No caption found"),
                                 ("/chat-caption-cohere", 200, {"caption":"alternate caption"})):
        root = address + path + "/v1"
        check(f"caption provider result {path}", caption, caption_body | {
            "server_url": root, "custom_auth": envelope | {"credential":reference | {"endpoint":root}},
        }, code, expected)
    check("caption local vLLM selects the chat API path", caption,
          {"api":"vllm", "server_url":openai, "model":"fixture-vision"}, expected={"caption":"fixture answer"},
          upstream=sent("/chat-fixture/v1/chat/completions"))
    check("caption rejects missing OpenAI credential", caption, {"api": "unconfigured"}, 400, "Bad Request", none)

    process = f"{route}/process"
    check("chat prompt rejects non-array messages", process, {"type":"strict", "messages":{}}, 400, {"error":"Invalid messages format"}, none)
    check("chat prompt rejects unknown processing mode", process, {"type":"invalid", "messages":[]}, 400,
          {"error":"Unknown processing type"}, none)
    defaults = {"messages":[{"role":"assistant","name":"Alias","content":"reply","tool_calls":[]}]}
    check("chat prompt none preserves original properties", process, defaults | {"type":""}, expected=defaults, upstream=none)
    check("chat prompt strict inserts a user placeholder", process, defaults | {"type":"strict"},
          expected={"messages":[{"role":"user","content":"Fixture placeholder."},{"role":"assistant","content":"Alias: reply"}]})
    check("chat prompt merge handles empty message list", process, {"type":"merge","messages":[]},
          expected={"messages":[{"role":"user","content":"Fixture placeholder."}]})
    plain = {"messages":[{"role":"user","content":"a"},{"role":"user","content":"b"},{"role":"system","content":"later"}]}
    check("chat prompt merge and Claude legacy alias", process, plain | {"type":"claude"},
          expected={"messages":[{"role":"user","content":"a\n\nb"},{"role":"system","content":"later"}]})
    check("chat prompt semi converts a later system message", process, plain | {"type":"semi"},
          expected={"messages":[{"role":"user","content":"a\n\nb\n\nlater"}]})
    check("chat prompt single respects group speaker names", process, {"type":"single","char_name":"Bot","user_name":"User",
          "group_names":["Other"], "messages":[{"role":"user","content":"question"},{"role":"assistant","content":"Other: answer"}]},
          expected={"messages":[{"role":"user","content":"User: question\n\nOther: answer"}]})
    tools = {"messages":[{"role":"assistant","content":None,"tool_calls":[{"id":"1"}]},
                         {"role":"tool","content":"result","tool_call_id":"1"},
                         {"role":"tool","content":"other","tool_call_id":"2"}]}
    check("chat prompt merge_tools retains separate tool replies", process, tools | {"type":"merge_tools"},
          expected={"messages":[tools["messages"][0] | {"content": ""}, *tools["messages"][1:]]})
    check("chat prompt strict_tools preserves tool identifiers and inserts placeholder", process, tools | {"type":"strict_tools"},
          expected={"messages":[{"role":"user","content":"Fixture placeholder."}, tools["messages"][0] | {"content": ""}, *tools["messages"][1:]]})
    check("chat prompt semi_tools preserves tool identifiers", process, tools | {"type":"semi_tools"},
          expected={"messages":[tools["messages"][0] | {"content": ""}, *tools["messages"][1:]]})
    media = {"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}
    check("chat prompt preserves multimodal content during merge", process,
          {"type":"merge","messages":[{"role":"user","content":[{"type":"text","text":"before"}, media]},
                                     {"role":"user","content":"after"}]},
          expected={"messages":[{"role":"user","content":[{"type":"text","text":"before"},media,{"type":"text","text":"after"}]}]})
    check("chat generate runs message processor before forwarding", f"{route}/generate",
          openai_body | {"custom_prompt_post_processing":"semi", **plain}, expected=completion,
          upstream=sent("/chat-fixture/v1/chat/completions", {"model":"fixture-model","messages":[{"role":"user","content":"a\n\nb\n\nlater"}]}))
    bias = f"{route}/bias"
    check("chat bias rejects non-array entries", bias, {}, 400, "Bad Request", none)
    check("chat bias supports explicit token IDs and overwrite order", f"{bias}?model=gpt-4o",
          [{"text":"[1, -1, 2.9]", "value":-20},{"text":"[1]", "value":7},{"text":"[2]"}],
          expected={"1":7, "4294967295":-20})
    check("chat bias tokenizes ordinary text", f"{bias}?model=gpt-4",
          [{"text":"hello", "value": 8}], expected={"15339":8})
    check("chat bias for Claude returns an empty map", f"{bias}?model=claude-example",
          [{"text":"[55]", "value":-1}], expected={})
    print(f"{count - failures}/{count} chat completion, credentials and prompt cases matched", flush=True)
    return bool(failures)


def compare_local_image_providers(node, rust, address, replies, trace):
    images = {"images": ["fixture"], "parameters": None}
    models = {"data": [{"id": "fixture"}]}
    replies.update({
        "/sd-cpp/v1/images/generations": (200, {}, b""),
        "/sd-cpp/v1/models": (200, {}, models),
        "/bad/v1/models": (502, {}, b"unavailable"),
        "/sd-cpp/sdapi/v1/txt2img": (200, {}, images),
        "/?draw": (200, {}, {"model": "fixture.ckpt", "upscaler": ["fixture", None]}),
        "/?missing": (200, {}, {}),
        "/?null": (200, {}, b"null"),
        "/?failure": (502, {}, {"model": "fixture-error.ckpt"}),
        "/sdapi/v1/txt2img?draw": (200, {}, images),
    })
    sd_url = address + "/sd-cpp/"
    draw_url = address + "/ignored?draw"
    failures = 0
    count = 0

    def check(name, path, payload, code, expected, outbound=None):
        nonlocal failures, count
        count += 1
        records = []
        for client in (node, rust):
            start = len(trace)
            response = snapshot(client.send("POST", "/api/sd/" + path, payload))
            records.append(response | {"upstream": trace[start:]})
        left, right = records
        sent = left["upstream"]
        if outbound is None:
            request_matches = not sent
        else:
            method, destination, body, headers = outbound
            request_matches = (len(sent) == 1 and sent[0]["method"] == method
                               and sent[0]["path"] == destination and sent[0]["body"] == body
                               and sent[0]["headers"] == headers)
        if left == right and left["status"] == code and left["body"] == expected and request_matches:
            print(f"PASS {name}", flush=True)
        else:
            failures += 1
            print(f"FAIL {name}: {difference(left, right) if left != right else left}", flush=True)

    json_header = {"content-type": "application/json"}
    check("Stable Diffusion.cpp pings the base path", "sdcpp/ping", {"url": sd_url}, 200, "OK",
          ("OPTIONS", "/sd-cpp/v1/images/generations", None, {}))
    check("Stable Diffusion.cpp model list", "sdcpp/models", {"url": sd_url}, 200, models,
          ("GET", "/sd-cpp/v1/models", None, {}))
    check("Stable Diffusion.cpp reports an upstream failure", "sdcpp/models", {"url": address + "/bad"},
          500, "Internal Server Error", ("GET", "/bad/v1/models", None, {}))
    check("Stable Diffusion.cpp rejects a missing URL", "sdcpp/ping", {}, 500, "Internal Server Error")
    check("Stable Diffusion.cpp omits optional generation fields", "sdcpp/generate",
          {"url": sd_url, "prompt": "fixture", "negative_prompt": "", "seed": 0, "steps": None,
           "clip_skip": 1, "unrecognized": "omit"}, 200, images,
          ("POST", "/sd-cpp/sdapi/v1/txt2img", {"prompt": "fixture", "seed": 0}, json_header))
    check("Stable Diffusion.cpp keeps explicit clip skip", "sdcpp/generate",
          {"url": sd_url, "clip_skip": "2"}, 200, images,
          ("POST", "/sd-cpp/sdapi/v1/txt2img", {"clip_skip": "2"}, json_header))
    check("Draw Things pings the root with the original query", "drawthings/ping", {"url": draw_url}, 200, "OK",
          ("HEAD", "/?draw", None, {}))
    check("Draw Things returns the current model", "drawthings/get-model", {"url": draw_url}, 200, "fixture.ckpt",
          ("GET", "/?draw", None, {}))
    check("Draw Things returns the current upscaler", "drawthings/get-upscaler", {"url": draw_url}, 200,
          ["fixture", None], ("GET", "/?draw", None, {}))
    check("Draw Things returns an empty body for absent metadata", "drawthings/get-model",
          {"url": address + "/ignored?missing"}, 200, "", ("GET", "/?missing", None, {}))
    check("Draw Things reports unusable null metadata", "drawthings/get-model",
          {"url": address + "/ignored?null"}, 500, "Internal Server Error", ("GET", "/?null", None, {}))
    check("Draw Things reads the metadata from an upstream error response", "drawthings/get-model",
          {"url": address + "/ignored?failure"}, 200, "fixture-error.ckpt", ("GET", "/?failure", None, {}))
    check("Draw Things sends generation options and Basic authentication", "drawthings/generate",
          {"url": draw_url, "auth": "draw:fixture", "prompt": "fixture", "optional": None}, 200, images,
          ("POST", "/sdapi/v1/txt2img?draw", {"prompt": "fixture", "optional": None},
           json_header | {"authorization": "Basic " + base64.b64encode(b"draw:fixture").decode()}))
    print(f"{count - failures}/{count} local image provider cases matched", flush=True)
    return bool(failures)


def compare_chat_providers(node, rust, address, replies, trace):
    count = failures = 0
    generation = "/api/backends/chat-completions/generate"
    status = "/api/backends/chat-completions/status"
    completion = {"choices": [{"message": {"content": "fixture reply"}}]}
    rejected = {"error": {"type": "fixture_rejection", "detail": None}}
    replies.update({
        "/dedicated/v1/chat/completions": (200, {}, completion),
        "/dedicated/v1//chat/completions": (200, {}, completion),
        "/dedicated-stream/v1/chat/completions": (200, {"Content-Type": "text/event-stream"},
                                                 (b"data: fixture\n\n", 0.02, b"data: [DONE]\n\n")),
        "/dedicated-auth/v1/chat/completions": ((401, "Provider credential rejected"), {}, rejected),
        "/dedicated-unavailable/v1/chat/completions": (503, {}, b"upstream temporarily unavailable"),
        "/openai/models?api-version=fixture+preview%2B1": (200, {}, {"data": []}),
        "/openai/models?api-version=forbidden": (403, {}, b"fixture denied"),
        "/openai/models?api-version=missing": (404, {}, b"fixture missing"),
        "/openai/models?api-version=plain-error": ((503, "Upstream queue full"), {}, b"fixture unavailable"),
        "/openai/deployments/chat%20fixture/chat/completions?api-version=fixture+preview%2B1":
            (200, {}, completion | {"model": "deployed-fixture"}),
        "/openai/deployments/unlisted/chat/completions?api-version=fixture+preview%2B1":
            (404, {}, {"error": {"message": "unknown deployment"}}),
        "/openai/deployments/stream/chat/completions?api-version=fixture+preview%2B1":
            (200, {"Content-Type": "text/event-stream"}, (b"data: fixture\n\n", 0.02, b"data: [DONE]\n\n")),
        "/openai/deployments/error/chat/completions?api-version=fixture+preview%2B1": (429, {}, rejected),
        "/openai/deployments/plain-error/chat/completions?api-version=fixture+preview%2B1":
            ((429, "Provider quota deferred"), {}, b"rate limit reached"),
    })

    def call(path, body=NO_BODY, method="POST", **headers):
        return (method, path, body, {key.replace("_", "-"): value for key, value in headers.items()})

    def check(label, path, payload, expected_status, expected_body, *outbound, reason=None):
        nonlocal count, failures
        count += 1
        records = []
        for server in (node, rust):
            start = len(trace)
            raw = server.send("POST", path, payload)
            reply = snapshot(raw)
            if isinstance(expected_body, bytes):
                reply["body"] = raw[2]
            if reason is not None:
                reply["reason"] = server.last_reason
            records.append(reply | {"upstream": trace[start:]})
        left, right = records
        if left != right:
            failures += 1
            print(f"FAIL {label}: {difference(left, right)}", flush=True)
            return
        upstream = left["upstream"]
        sent_expected = len(upstream) == len(outbound) and all(
            received["method"] == method and received["path"] == destination
            and (body is NO_BODY or received["body"] == body)
            and all(received["headers"].get(key) == value for key, value in headers.items())
            for received, (method, destination, body, headers) in zip(upstream, outbound)
        )
        if (left["status"] != expected_status or expected_body is not NO_BODY and left["body"] != expected_body
                or left.get("reason") != reason or not sent_expected):
            failures += 1
            print(f"FAIL {label}: unexpected baseline {left}", flush=True)
        else:
            print(f"PASS {label}", flush=True)

    user = [{"role": "user", "content": "Question"}]
    root = address + "/dedicated/v1"
    common = {"reverse_proxy": root, "proxy_password": "synthetic-dedicated", "model": "fixture", "messages": user}
    mistral = common | {"chat_completion_source": "mistralai"}
    deepseek = common | {"chat_completion_source": "deepseek"}
    xai = common | {"chat_completion_source": "xai"}
    authorized = {"authorization": "Bearer synthetic-dedicated"}
    upstream = "/dedicated/v1/chat/completions"
    tools = [{"type": "function", "function": {"name": "f", "parameters": {"type": "object", "required": []}}}]
    schema = {"name": "report", "description": "Fixture report", "strict": None,
              "value": {"$schema": "https://example.invalid", "type": "object"}}

    check("Mistral preserves its allowed fields, nulls, and schema description", generation, mistral | {
        "temperature": None, "seed": -1, "max_tokens": 10, "max_completion_tokens": 50, "safe_prompt": False,
        "frequency_penalty": 0.1, "stop": [], "json_schema": schema, "tools": tools, "tool_choice": "auto",
    }, 200, completion, call(upstream, {
        "model": "fixture", "messages": user, "temperature": None, "max_tokens": 10, "safe_prompt": False,
        "frequency_penalty": 0.1, "tools": tools, "tool_choice": "auto",
        "response_format": {"type": "json_schema", "json_schema": {"name": "report", "description": "Fixture report",
                                                                    "strict": True, "schema": {"type": "object"}}},
    }, **authorized))
    hashed = hashlib.sha512(b"call_fixture").hexdigest()[:9]
    tool_call = {"id": "call_fixture", "type": "function", "function": {"name": "f", "arguments": "{}"}}
    check("Mistral converts references, speaker names and tool turn order", generation, mistral | {
        "user_name": "User", "char_name": "Character", "seed": None, "stop": ["End"],
        "messages": [
            {"role": "system", "name": "example_assistant", "content": "Example"},
            {"role": "user", "name": "User", "content": "User: Start"},
            {"role": "assistant", "tool_calls": [tool_call]},
            {"role": "tool", "tool_call_id": "call_fixture", "content": "tool result"},
            {"role": "user", "content": "After tool"},
            {"role": "assistant", "name": "Character", "content": "Answer"},
            {"role": "system", "content": "Midprompt"},
            {"role": "assistant", "content": "Prefill"},
        ],
    }, 200, completion, call(upstream, {
        "model": "fixture", "random_seed": None, "stop": ["End"],
        "messages": [
            {"role": "system", "content": "Character: Example"},
            {"role": "user", "name": "User", "content": "User: Start\n\nAfter tool"},
            {"role": "assistant", "tool_calls": [tool_call | {"id": hashed}]},
            {"role": "tool", "tool_call_id": hashed, "content": "tool result"},
            {"role": "assistant", "content": "Character: Answer"},
            {"role": "user", "content": "Midprompt"},
            {"role": "assistant", "content": "Prefill", "prefix": True},
        ],
    }, **authorized))
    check("Mistral requires an explicit proxy key", generation, mistral | {"proxy_password": ""}, 400, {"error": True})
    check("Mistral retains its upstream URL slash", generation, mistral | {
        "messages": "raw", "reverse_proxy": root + "/",
    }, 200, completion, call("/dedicated/v1//chat/completions", {"model": "fixture", "messages": []}, **authorized))

    tool_messages = user + [
        {"role": "assistant", "tool_calls": [tool_call]},
        {"role": "tool", "tool_call_id": "call_fixture", "content": "result"},
        {"role": "assistant", "reasoning_content": None, "tool_calls": []},
    ]
    check("DeepSeek formats continued tool calls and respects explicit null reasoning", generation, deepseek | {
        "tools": tools, "tool_choice": "auto", "messages": tool_messages, "include_reasoning": True,
        "reasoning_effort": "max", "logprobs": 3, "stop": [], "max_tokens": None, "n": 9,
    }, 200, completion, call(upstream, {
        "model": "fixture", "messages": [
            *user, {"role": "assistant", "tool_calls": [tool_call], "content": "", "reasoning_content": ""},
            tool_messages[2], tool_messages[3] | {"content": ""},
        ],
        "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
        "tool_choice": "auto", "thinking": {"type": "enabled"}, "reasoning_effort": "max",
        "logprobs": True, "top_logprobs": 3, "stop": [], "max_tokens": None,
    }, **authorized))
    keyless = {key: value for key, value in deepseek.items() if key != "proxy_password"}
    check("DeepSeek permits a keyless reverse proxy and preserves assistant prefill", generation, keyless | {
        "messages": user + [{"role": "assistant", "content": "Part"}], "reasoning_effort": "high",
    }, 200, completion, call(upstream, {
        "model": "fixture", "messages": user + [{"role": "assistant", "content": "Part", "prefix": True}],
        "thinking": {"type": "disabled"},
    }, authorization="Bearer undefined"))
    check("DeepSeek adds flattened JSON example content to its prompt", generation,
          deepseek | {"json_schema": schema}, 200, completion, call(upstream, {
        "model": "fixture", "messages": [{"role": "user", "content":
            'Question\n\nJSON schema for the response:\n{\n    "type": "object"\n}'}],
        "thinking": {"type": "disabled"}, "response_format": {"type": "json_object"},
    }, **authorized))
    check("DeepSeek rejects malformed messages locally", generation,
          deepseek | {"messages": None}, 200, {"error": True})

    check("xAI translates names, log probabilities, and reasoning level", generation, xai | {
        "char_name": "Character", "user_name": "User", "group_names": ["Group Other"], "logprobs": "2",
        "n": 2, "stop": "End", "max_completion_tokens": None, "reasoning_effort": "max", "json_schema": schema,
        "messages": [{"role": "system", "name": "example_user", "content": "Example"},
                     {"role": "user", "name": "User", "content": "Question"},
                     {"role": "assistant", "name": "Other", "content": "Reply"},
                     {"role": "assistant", "name": "Other", "content": "Group Other: Reply"}],
    }, 200, completion, call(upstream, {
        "model": "fixture", "messages": [{"role": "system", "content": "User: Example"},
                                        {"role": "user", "name": "User", "content": "Question"},
                                        {"role": "assistant", "content": "Character: Reply"},
                                        {"role": "assistant", "content": "Group Other: Reply"}],
        "logprobs": True, "top_logprobs": "2", "n": 2, "max_completion_tokens": None, "reasoning_effort": "low",
        "response_format": {"type": "json_schema", "json_schema": {"name": "report", "strict": True,
                                                                    "schema": {"type": "object"}}},
    }, **authorized))
    check("xAI permits an empty reverse proxy key", generation,
          xai | {"proxy_password": ""}, 200, completion, call(upstream, {"model": "fixture", "messages": user},
                                                              authorization="Bearer "))
    check("xAI passes through stream chunks", generation,
          xai | {"reverse_proxy": address + "/dedicated-stream/v1", "stream": True}, 200,
          "data: fixture\n\ndata: [DONE]\n\n",
          call("/dedicated-stream/v1/chat/completions", {"model": "fixture", "messages": user, "stream": True}))
    check("DeepSeek buffers JSON rejection at HTTP 500", generation,
          deepseek | {"reverse_proxy": address + "/dedicated-auth/v1"}, 500, rejected,
          call("/dedicated-auth/v1/chat/completions"))
    check("Mistral maps streaming upstream 401 to 400", generation,
          mistral | {"reverse_proxy": address + "/dedicated-auth/v1", "stream": True}, 400,
          json.dumps(rejected), call("/dedicated-auth/v1/chat/completions"), reason="Provider credential rejected")
    check("Mistral wraps a non-JSON upstream error", generation,
          mistral | {"reverse_proxy": address + "/dedicated-unavailable/v1"}, 500, {"error": True},
          call("/dedicated-unavailable/v1/chat/completions"))
    check("xAI reports a rejected upstream URL during fetch", generation,
          xai | {"reverse_proxy": "ftp://example.invalid"}, 200, {"error": True})
    check("DeepSeek reports malformed URL before fetch", generation, deepseek | {"reverse_proxy": "nonsense"}, 502,
          {"error": {"message": "Invalid URL", "code": "ERR_INVALID_URL", "input": "nonsense"}})

    azure = {"chat_completion_source": "azure_openai", "azure_base_url": address + "/ignored/prefix",
             "azure_deployment_name": "chat fixture", "azure_api_version": "fixture preview+1",
             "secret_id": "azure-selected", "messages": user}
    azure_upstream = "/openai/deployments/chat%20fixture/chat/completions?api-version=fixture+preview%2B1"
    azure_models = "/openai/models?api-version=fixture+preview%2B1"
    probe = {"messages": [{"role": "user", "content": "Say word Hi"}], "stream": False, "max_completion_tokens": 5}
    azure_key = {"api_key": "synthetic-azure-selected", "authorization": None}
    check("Azure status requires complete configuration", status, azure | {"azure_api_version": ""}, 400,
          {"error": True, "message": "Azure configuration is incomplete."})
    check("Azure generation requires the selected stored key", generation, azure | {"secret_id": "missing"}, 400,
          {"error": {"message": "Azure OpenAI configuration is incomplete. Please provide Base URL, Deployment Name, API Version, and API Key in the connection settings."}})
    check("Azure probes model access and deployment using the exact key", status, azure, 200,
          {"data": [{"id": "deployed-fixture"}]}, call(azure_models, method="GET", **azure_key),
          call(azure_upstream, probe, **azure_key))
    check("Azure status succeeds when probe returns no model", status, azure | {"azure_deployment_name": "unlisted"},
          200, {"data": []}, call(azure_models, method="GET", **azure_key),
          call("/openai/deployments/unlisted/chat/completions?api-version=fixture+preview%2B1", probe, **azure_key))
    for api_version, code, message in (
        ("forbidden", 403, "Invalid API key or insufficient permissions."),
        ("missing", 404, "Endpoint URL appears incorrect (404)."),
        ("plain-error", 503, "Azure Models endpoint error: Upstream queue full"),
    ):
        check(f"Azure status preserves {code} and skips deployment on model check failure", status,
              azure | {"azure_api_version": api_version}, code, {"error": True, "message": message},
              call(f"/openai/models?api-version={api_version}", method="GET", **azure_key))
    check("Azure generation preserves allowed fields and computes fixed reasoning effort", generation,
          azure | {"model": "gpt-5.3-chat-latest", "reasoning_effort": "high", "logprobs": 2, "n": None,
                   "stop": [], "json_schema": schema, "verbosity": "high", "temperature": None}, 200,
          completion | {"model": "deployed-fixture"}, call(azure_upstream, {
              "messages": user, "reasoning_effort": "medium", "logprobs": True, "top_logprobs": 2, "n": None,
              "stop": [], "response_format": {"type": "json_schema", "json_schema": {"name": "report", "strict": True,
                                                                                     "schema": {"type": "object"}}},
              "temperature": None,
          }, **azure_key))
    check("Azure generation filters unsupported reasoning and sends a string logprobs unchanged", generation,
          azure | {"model": "gpt-4", "reasoning_effort": "min", "logprobs": "2"}, 200,
          completion | {"model": "deployed-fixture"}, call(azure_upstream, {
              "messages": user, "logprobs": "2",
          }, **azure_key))
    check("Azure passes through stream chunks", generation, azure | {"azure_deployment_name": "stream", "stream": True},
          200, "data: fixture\n\ndata: [DONE]\n\n",
          call("/openai/deployments/stream/chat/completions?api-version=fixture+preview%2B1",
               {"messages": user, "stream": True}, **azure_key))
    check("Azure preserves upstream JSON rejections", generation, azure | {"azure_deployment_name": "error"},
          500, rejected, call("/openai/deployments/error/chat/completions?api-version=fixture+preview%2B1",
                              {"messages": user}, **azure_key))
    check("Azure preserves upstream status text for a non-JSON rejection", generation,
          azure | {"azure_deployment_name": "plain-error"}, 500, {"error": {"message": "Provider quota deferred"}},
          call("/openai/deployments/plain-error/chat/completions?api-version=fixture+preview%2B1",
               {"messages": user}, **azure_key))

    claude_root = address + "/dedicated-claude/v1"
    claude_url = "/dedicated-claude/v1/messages"
    claude_error = address + "/dedicated-claude-error/v1"
    claude_caption = "/api/anthropic/caption-image"
    claude_content = [{"type": "text", "text": "Claude fixture"}, {"type": "thinking", "thinking": "fixture reasoning"}]
    replies.update({
        claude_url: (200, {}, {"content": claude_content}),
        "/dedicated-claude-error/v1/messages": (401, {}, rejected),
        "/dedicated-claude-invalid/v1/messages": (200, {}, {"content": []}),
        "/dedicated-claude-empty/v1/messages": (200, {}, {"content": [{"type": "text", "text": ""}]}),
        "/dedicated-claude-sse/v1/messages": (
            200, {"Content-Type": "text/event-stream"},
            (b'event: content_block_delta\ndata: {"delta":{"text":"fixture"}}\n\n', 0.02, b"event: message_stop\ndata: {}\n\n"),
        ),
    })
    claude_common = {"chat_completion_source": "claude", "reverse_proxy": claude_root,
                     "proxy_password": "synthetic-claude", "messages": user, "model": "claude-3-7-sonnet"}
    claude_completion = {"choices": [{"message": {"content": "Claude fixture"}}], "content": claude_content}
    claude_headers = {"x_api_key": "synthetic-claude", "anthropic_version": "2023-06-01", "authorization": None}
    base_beta = "output-128k-2025-02-19,context-1m-2025-08-07"
    cache_beta = ",prompt-caching-2024-07-31,extended-cache-ttl-2025-04-11"
    cache = {"type": "ephemeral", "ttl": "1h"}
    cached_user = [{"role": "user", "content": [{"type": "text", "text": "Question", "cache_control": cache}]}]

    check("Claude requires an explicit reverse proxy key", generation, claude_common | {"proxy_password": ""},
          400, {"error": True})
    check("Claude maps system prompts, tool history, cache markers, and numeric thinking", generation, claude_common | {
        "char_name": "Character", "use_sysprompt": True, "max_tokens": 512, "reasoning_effort": "low",
        "temperature": 0.8, "top_p": 1, "top_k": 10, "stop": ["End"], "tool_choice": "auto",
        "assistant_prefill": "Prefill   ", "tools": [{
            "type": "function", "function": {"name": "f", "description": "call it", "parameters": {
                "$defs": {"result": {"type": "number"}}, "type": "object",
                "properties": {"result": {"$ref": "#/$defs/result"}},
            }},
        }],
        "messages": [{"role": "system", "name": "example_assistant", "content": "Example"},
                     *user, {"role": "assistant", "tool_calls": [tool_call]},
                     {"role": "tool", "tool_call_id": "call_fixture", "content": "result"}],
    }, 200, claude_completion, call(claude_url, {
        "system": [{"type": "text", "text": "Character: Example", "cache_control": cache}],
        "model": "claude-3-7-sonnet", "max_tokens": 1536, "stop_sequences": ["End"],
        "messages": [*cached_user,
                     {"role": "assistant", "content": [{"type": "tool_use", "id": "call_fixture", "name": "f", "input": {}}]},
                     {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_fixture",
                                                  "content": "result", "cache_control": cache}]},
                     {"role": "user", "content": [{"type": "text", "text": "Prefill"}]}],
        "tool_choice": {"type": "auto"},
        "tools": [{"name": "f", "description": "call it", "input_schema": {
            "type": "object", "properties": {"result": {"type": "number"}},
        }, "cache_control": cache}],
        "thinking": {"type": "enabled", "budget_tokens": 1024},
    }, **claude_headers, anthropic_beta=base_beta + ",tools-2024-05-16" + cache_beta))

    image_url = {"type": "image_url", "image_url": {"url": "data:image/png;base64,Zm9v"}}
    image_block = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "Zm9v"}}
    sse = 'event: content_block_delta\ndata: {"delta":{"text":"fixture"}}\n\nevent: message_stop\ndata: {}\n\n'
    check("Claude moves assistant images, fills empty multimodal text, and streams SSE", generation, claude_common | {
        "reverse_proxy": address + "/dedicated-claude-sse/v1", "stream": True,
        "messages": [{"role": "assistant", "content": [{"type": "text", "text": ""}, image_url]}, *user],
    }, 200, sse, call("/dedicated-claude-sse/v1/messages", {
        "model": "claude-3-7-sonnet", "stop_sequences": [], "stream": True,
        "messages": [
            {"role": "assistant", "content": [{"type": "text", "text": "\u200b"}]},
            {"role": "user", "content": [{"type": "text", "text": "Question"}, image_block | {"cache_control": cache}]},
        ],
    }, **claude_headers, anthropic_beta=base_beta + cache_beta))

    check("Claude uses native schemas and adaptive effort for prefixed Fable model IDs", generation, claude_common | {
        "model": "anthropic/claude-fable-5-2", "json_schema": schema, "reasoning_effort": "min",
        "include_reasoning": True, "enable_web_search": True, "temperature": 1, "top_p": 0.2, "top_k": 2,
        "verbosity": "high",
    }, 200, claude_completion, call(claude_url, {
        "model": "anthropic/claude-fable-5-2", "messages": cached_user, "stop_sequences": [],
        "thinking": {"type": "adaptive", "display": "summarized"},
        "output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}, "effort": "low"},
        "tools": [{"type": "web_search_20250305", "name": "web_search"}],
    }, **claude_headers, anthropic_beta=base_beta + cache_beta))

    check("Claude keeps schema tool forcing and converts past tools to text when tools are off", generation, claude_common | {
        "json_schema": schema, "messages": [
            {"role": "assistant", "tool_calls": [tool_call]},
            {"role": "tool", "tool_call_id": "call_fixture", "content": "result"},
        ],
    }, 200, claude_completion, call(claude_url, {
        "model": "claude-3-7-sonnet", "stop_sequences": [],
        "messages": [{"role": "assistant", "content": [{"type": "text", "text": "{}"}]},
                     {"role": "user", "content": [{"type": "text", "text": "result", "cache_control": cache}]}],
        "tools": [{"name": "report", "description": "Fixture report", "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "tool", "name": "report"},
    }, **claude_headers, anthropic_beta=base_beta + cache_beta))
    check("Claude buffers upstream errors as an HTTP 500 envelope", generation,
          claude_common | {"reverse_proxy": claude_error}, 500, {"error": True},
          call("/dedicated-claude-error/v1/messages", **claude_headers))
    check("Claude streams upstream rejection with HTTP 400 for unauthorized status", generation,
          claude_common | {"reverse_proxy": claude_error, "stream": True}, 400, json.dumps(rejected),
          call("/dedicated-claude-error/v1/messages", **claude_headers), reason="Unauthorized")
    check("Claude invalid tool arguments fail before forwarding", generation, claude_common | {
        "messages": [{"role": "assistant", "tool_calls": [
            tool_call | {"function": {"name": "f", "arguments": "broken JSON"}},
        ]}],
    }, 500, {"error": True})
    vision = {"reverse_proxy": claude_root, "proxy_password": "synthetic-claude",
              "model": "fixture-vision", "image": "data:image/png;base64,Zm9v", "prompt": "Describe"}
    check("Claude caption uses image blocks and the same reverse proxy headers", claude_caption, vision,
          200, {"caption": "Claude fixture"}, call(claude_url, {
              "model": "fixture-vision", "messages": [
                  {"role": "user", "content": [image_block, {"type": "text", "text": "Describe"}]},
              ], "max_tokens": 4096,
          }, **claude_headers, anthropic_beta=None))
    check("Claude caption preserves upstream HTTP status", claude_caption, vision | {"reverse_proxy": claude_error},
          401, {"error": True}, call("/dedicated-claude-error/v1/messages", **claude_headers))
    check("Claude caption reports empty caption", claude_caption,
          vision | {"reverse_proxy": address + "/dedicated-claude-empty/v1"}, 500, "No caption found",
          call("/dedicated-claude-empty/v1/messages", **claude_headers))
    check("Claude caption distinguishes missing content blocks from empty text", claude_caption,
          vision | {"reverse_proxy": address + "/dedicated-claude-invalid/v1"}, 500, "Internal server error",
          call("/dedicated-claude-invalid/v1/messages", **claude_headers))

    check_google_contract(check, call, address, replies)
    print(f"{count - failures}/{count} dedicated chat provider and caption cases matched", flush=True)
    return bool(failures)


def check_google_contract(check, call, address, replies):
    generation = "/api/backends/chat-completions/generate"
    status = "/api/backends/chat-completions/status"
    caption = "/api/google/caption-image"
    version = "fixture-v1"
    studio = address + "/studio"
    vertex = address + "/vertex"
    root_models = f"/studio/{version}/models"
    page_query = "?key=synthetic-google&pageSize=1000"
    models_url = root_models + page_query
    api_key = {"authorization": None, "x_goog_api_key": None}
    vertex_key = {"authorization": "Bearer synthetic-vertex", "x_goog_api_key": None}
    studio_caption_key = {"authorization": None, "x_goog_api_key": "synthetic-google"}
    safety = [{"category": f"HARM_CATEGORY_{name}", "threshold": "OFF"} for name in (
        "HARASSMENT", "HATE_SPEECH", "SEXUALLY_EXPLICIT", "DANGEROUS_CONTENT", "CIVIC_INTEGRITY",
    )]
    vertex_safety = safety + [{"category": f"HARM_CATEGORY_{name}", "threshold": "OFF"} for name in (
        "IMAGE_HATE", "IMAGE_DANGEROUS_CONTENT", "IMAGE_HARASSMENT", "IMAGE_SEXUALLY_EXPLICIT", "JAILBREAK",
    )]
    model1 = {"name": "models/gemini-3.7-flash", "supportedGenerationMethods": ["generateContent", "countTokens"],
              "id": "replace", "displayName": None}
    model2 = {"name": "upstream/models/gemini-2.5-pro", "supportedGenerationMethods": ["generateContent"]}
    skip_model = {"name": "models/embed-only", "supportedGenerationMethods": ["embedContent"]}
    studio_content = {"role": "model", "parts": [
        {"text": "private thoughts", "thought": True}, {"text": "Visible", "thoughtSignature": "synthetic"},
        {"text": "Second"},
    ]}
    image = {"inlineData": {"mimeType": "image/png", "data": "Zm9v"}}
    image_content = {"role": "model", "parts": [image]}
    tool_content = {"role":"model", "parts": [{"functionCall": {"name": "lookup", "args": {"term": "x"}},
                                                "thoughtSignature": "returned"}]}
    rejected = {"error": {"message": "fixture rejection"}}
    flash = "gemini-3.7-flash"
    lite = "gemini-2.5-flash-lite"
    flash_path = f"/studio/{version}/models/{flash}:generateContent?key=synthetic-google"
    image_path = f"/studio/{version}/models/gemini-3.1-flash-image:generateContent?key=synthetic-google"
    lite_path = f"/studio/{version}/models/{lite}:generateContent?key=synthetic-google"
    vertex_path = "/vertex/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
    legacy_path = f"/studio/{version}/models/learnlm-fixture:generateContent?key=synthetic-google"
    studio_caption_path = f"/studio/{version}/models/gemini-2.0-flash:generateContent"
    vertex_caption_path = "/vertex/v1/publishers/google/models/gemini-2.0-flash:generateContent"
    sse = 'data: {"candidates":[]}\n\ndata: {}\n\n'
    replies.update({
        models_url: (200, {}, {"models": [model1, skip_model], "nextPageToken": "next page/+%"}),
        models_url + "&pageToken=next+page%2F%2B%25": (200, {}, {"models": [model2]}),
        root_models + "?pageSize=1000": (200, {}, {"models": [], "nextPageToken": ""}),
        f"/studio-repeated/{version}/models?pageSize=1000": (200, {}, {"models": [model1], "nextPageToken": "same"}),
        f"/studio-repeated/{version}/models?pageSize=1000&pageToken=same": (200, {}, {"models": [], "nextPageToken": "same"}),
        f"/studio-error/{version}/models?pageSize=1000": (200, {}, {"models": [model1], "nextPageToken": "later"}),
        f"/studio-error/{version}/models?pageSize=1000&pageToken=later": (503, {}, rejected),
        f"/studio-invalid/{version}/models?pageSize=1000": (200, {}, {"models": [], "nextPageToken": None}),
        f"/studio-invalid-name/{version}/models?pageSize=1000":
            (200, {}, {"models": [{"supportedGenerationMethods": ["generateContent"]}]}),
        flash_path: (200, {}, {"candidates": [{"content": studio_content}]}),
        image_path: (200, {}, {"candidates": [{"content": image_content}]}),
        lite_path: (200, {}, {"candidates": [{"content": tool_content}]}),
        legacy_path: (200, {}, {"candidates": [{"content": None, "output": "legacy reply"}]}),
        vertex_path: (200, {"Content-Type": "text/event-stream"}, (b'data: {"candidates":[]}\n\n', .03, b'data: {}\n\n')),
        f"/studio-auth/{version}/models/{flash}:streamGenerateContent?key=&alt=sse": (401, {}, rejected),
        f"/studio-error/{version}/models/{flash}:generateContent?key=synthetic-google": (503, {}, rejected),
        f"/studio-error/{version}/models/gemini-2.0-flash:generateContent": (403, {}, rejected),
        f"/studio-filter/{version}/models/{flash}:generateContent?key=synthetic-google":
            (200, {}, {"promptFeedback": {"blockReason": "OTHER"}}),
        f"/studio-filter/{version}/models/gemini-2.0-flash:generateContent": (200, {}, {"promptFeedback": {}}),
        "/vertex/v1/publishers/google/models/empty:generateContent":
            (200, {}, {"candidates": [{"content": {"parts": [{"text": "hidden", "thought": True}]}}]}),
        studio_caption_path: (200, {}, {"candidates": [{"content": studio_content}]}),
        vertex_caption_path: (200, {}, {"candidates": [{"content": {"parts": [{"text": "Vertex fixture"}]}}]}),
    })

    keyless = {"chat_completion_source": "makersuite", "reverse_proxy": studio}
    studio_base = keyless | {"proxy_password": "synthetic-google"}
    history = [{"role": "user", "content": "Question"}]
    generation_base = studio_base | {"messages": history, "model": flash}
    base_content = {"contents": [{"role": "user", "parts": [{"text": "Question"}]}], "safetySettings": safety}
    vertex_base = {"chat_completion_source": "vertexai", "reverse_proxy": vertex, "proxy_password": "synthetic-vertex",
                   "messages": history, "model": "gemini-2.5-flash"}
    check("Google status requires a configured key without a reverse proxy", status,
          {"chat_completion_source": "makersuite"}, 400, {"error": True})
    check("Google generation requires a configured key without a reverse proxy", generation,
          {"chat_completion_source": "makersuite"}, 400, {"error": True})
    check("Google models paginate, filter supported methods, and derive IDs", status, studio_base, 200,
          {"data": [model1 | {"id": flash}, model2 | {"id": "upstream/gemini-2.5-pro"}]},
          call(models_url, method="GET", **api_key),
          call(models_url + "&pageToken=next+page%2F%2B%25", method="GET", **api_key))
    check("Google models omit key for a keyless reverse proxy", status, keyless, 200,
          {"data": []}, call(root_models + "?pageSize=1000", method="GET", **api_key))
    bypass = {"error": True, "bypass": True, "data": {"data": []}}
    for route, page_token in (("repeated", "same"), ("error", "later"), ("invalid", None), ("invalid-name", None)):
        base = f"/studio-{route}/{version}/models?pageSize=1000"
        calls = [call(base, method="GET", **api_key)]
        if page_token is not None:
            calls.append(call(base + "&pageToken=" + page_token, method="GET", **api_key))
        check(f"Google status reports bypass on {route} result", status,
              keyless | {"reverse_proxy": address + f"/studio-{route}"}, 200, bypass, *calls)
    check("Vertex status matches the original unsupported check", status,
          {"chat_completion_source": "vertexai"}, 400, {"error": True})
    check("Vertex Express mode requires the active stored key", generation, {"chat_completion_source": "vertexai"},
          400, {"error": True, "message": "API key is required for Vertex AI Express mode"})
    check("Vertex Full mode reports credential signing failures", generation,
          {"chat_completion_source": "vertexai", "vertexai_auth_mode": "full"}, 400,
          {"error": True, "message": "Service account authentication failed: No key provided to sign"})
    check("Vertex rejects unrecognized authentication modes", generation,
          {"chat_completion_source": "vertexai", "vertexai_auth_mode": "invalid"}, 400,
          {"error": True, "message": "Unsupported Vertex AI authentication mode: invalid"})

    tools = [
        {"type": "function", "function": {"name": "lookup", "parameters": {
            "$schema": "https://example.invalid", "type": "object", "properties": {}}}},
        {"type": "code_execution", "code_execution": {}},
    ]
    schema = {"name": "fixture", "value": {"$schema": "https://example.invalid",
              "$defs": {"Bound": {"type": "number", "exclusiveMinimum": 0, "default": 7}},
              "properties": {"n": {"$ref": "#/$defs/Bound"}}, "additionalProperties": False}}
    images = [{"type": "text", "text": "Ask"}, {
        "type": "image_url", "image_url": {"url": "data:image/png;base64,Zm9v", "detail": "high"},
    }, {"type": "image_url", "image_url": {"url": "https://example.invalid/ignored.png"}}]
    calls = [
        {"id": "first", "function": {"name": "lookup", "arguments": '{"term":"x"}'}},
        {"id": "second", "function": {"name": "lookup", "arguments": "legacy"}, "signature": "call-sig"},
    ]
    signed_prefill = {"text": "Prefill", "thoughtSignature": "text-sig"}
    check("Gemini 3.7 maps multimodal tools, flattens schema, suppresses sampling and keeps signed prefill separate", generation,
          generation_base | {
              "messages": [
                  {"role": "system", "name": "example_assistant", "content": "Instruction"},
                  {"role": "user", "name": "Reader", "content": images},
                  {"role": "assistant", "tool_calls": calls},
                  {"role": "tool", "tool_call_id": "first", "content": "Tool result"},
                  {"role": "user", "signature": "text-sig", "content": "Prefill"},
                  {"role": "assistant", "content": "Last"},
              ], "char_name": "Character", "use_sysprompt": True, "tools": tools,
              "tool_choice": {"type": "function", "function": {"name": "lookup"}}, "enable_web_search": True,
              "max_tokens": 1000, "temperature": 0.8, "top_p": 1, "top_k": 40, "stop": [],
              "reasoning_effort": "min", "include_reasoning": True, "json_schema": schema, "seed": None,
          }, 200, {"choices": [{"message": {"content": "Visible\n\nSecond"}}], "responseContent": studio_content},
          call(flash_path, {
              "contents": [
                  {"role": "user", "parts": [{"text": "Reader: Ask"}, image | {
                      "mediaResolution": {"level": "media_resolution_high"}}]},
                  {"role": "model", "parts": [
                      {"functionCall": {"name": "lookup", "args": {"term": "x"}},
                       "thoughtSignature": "skip_thought_signature_validator"},
                      {"functionCall": {"name": "lookup", "args": "legacy"}, "thoughtSignature": "call-sig"},
                  ]},
                  {"role": "user", "parts": [
                      {"functionResponse": {"name": "lookup", "response": {"name": "lookup", "content": "Tool result"}}},
                      signed_prefill, {"text": "Last"},
                  ]},
              ], "systemInstruction": {"parts": [{"text": "Character: Instruction"}]},
              "safetySettings": safety, "generationConfig": {
                  "maxOutputTokens": 1000, "seed": None, "responseMimeType": "application/json",
                  "responseSchema": {"properties": {"n": {"type": "number"}}},
                  "thinkingConfig": {"includeThoughts": True, "thinkingLevel": "low"},
              },
              "tools": [{"function_declarations": [{"name": "lookup"}]}],
              "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["lookup"]}},
          }, **api_key))
    check("Gemini image generation sends modality options and preserves an image-only result", generation,
          generation_base | {"model": "gemini-3.1-flash-image", "request_images": True,
                             "request_image_aspect_ratio": "16:9", "request_image_resolution": "2K",
                             "use_sysprompt": True, "enable_web_search": True, "tools": tools,
                             "messages": [{"role": "system", "content": "Inline"},
                                          {"role": "assistant", "content": "Earlier"}, *history]},
          200, {"choices": [{"message": {"content": ""}}], "responseContent": image_content},
          call(image_path, {
              "contents": [{"role": "user", "parts": [{"text": "Inline"}]},
                           {"role": "model", "parts": [{"text": "Earlier",
                            "thoughtSignature": "skip_thought_signature_validator"}]}, *base_content["contents"]],
              "safetySettings": safety,
              "generationConfig": {"candidateCount": 1, "responseModalities": ["text", "image"],
                                   "imageConfig": {"aspectRatio": "16:9", "imageSize": "2K"},
                                   "thinkingConfig": {"includeThoughts": False}},
          }, **api_key))
    check("Gemini Flash-Lite preserves explicit schema and caps lower reasoning budget", generation,
          generation_base | {"model": lite, "max_tokens": None, "stop": ["end"], "top_k": 12,
                             "reasoning_effort": "low", "responseSchema": {"default": 1},
                             "responseMimeType": "text/plain", "json_schema": schema},
          200, {"choices": [{"message": {"content": ""}}], "responseContent": tool_content},
          call(lite_path, base_content | {"generationConfig": {
              "candidateCount": 1, "stopSequences": ["end"], "maxOutputTokens": None, "topK": 12,
              "responseMimeType": "text/plain", "responseSchema": {"default": 1},
              "thinkingConfig": {"includeThoughts": False, "thinkingBudget": 512},
          }}, **api_key))
    check("Google legacy candidate output is retained and LearnLM does not receive search", generation,
          generation_base | {"model": "learnlm-fixture", "enable_web_search": True}, 200,
          {"choices": [{"message": {"content": "legacy reply"}}], "responseContent": "legacy reply"},
          call(legacy_path, base_content | {"generationConfig": {"candidateCount": 1}}, **api_key))
    check("Vertex reverse proxy takes precedence over Full mode and streams without zero-budget thoughts", generation,
          vertex_base | {"vertexai_auth_mode": "full", "stream": True, "include_reasoning": True,
                         "reasoning_effort": "min", "max_tokens": 500}, 200, sse,
          call(vertex_path, base_content | {"safetySettings": vertex_safety, "generationConfig": {
              "candidateCount": 1, "maxOutputTokens": 500,
              "thinkingConfig": {"includeThoughts": False, "thinkingBudget": 0},
          }}, **vertex_key))
    check("Google AI Studio streaming preserves upstream 401 body with HTTP 400", generation,
          generation_base | {"reverse_proxy": address + "/studio-auth", "proxy_password": "", "stream": True},
          400, json.dumps(rejected),
          call(f"/studio-auth/{version}/models/{flash}:streamGenerateContent?key=&alt=sse", **api_key),
          reason="Unauthorized")
    check("Google buffered errors retain provider JSON", generation,
          generation_base | {"reverse_proxy": address + "/studio-error"}, 500, rejected,
          call(f"/studio-error/{version}/models/{flash}:generateContent?key=synthetic-google", **api_key))
    check("Google reports the prompt block reason for missing candidates", generation,
          generation_base | {"reverse_proxy": address + "/studio-filter"}, 200,
          {"error": {"message": "Google AI Studio API returned no candidate\nPrompt was blocked due to : OTHER"}},
          call(f"/studio-filter/{version}/models/{flash}:generateContent?key=synthetic-google", **api_key))
    check("Vertex reports empty candidate text after removing thoughts", generation,
          vertex_base | {"model": "empty"}, 200, {"error": {"message": "Google Vertex AI Candidate text empty"}},
          call("/vertex/v1/publishers/google/models/empty:generateContent", **vertex_key))
    check("Google malformed messages fail before generation is forwarded", generation, generation_base | {"messages": {}},
          502, {"error": {"message": "messages.forEach is not a function"}})

    vision = {"reverse_proxy": studio, "proxy_password": "synthetic-google",
              "image": "data:image/png;base64,Zm9v", "prompt": "Describe"}
    caption_prompt = {"contents": [{"role": "user", "parts": [{"text": "Describe"}, image]}],
                      "safetySettings": safety}
    check("Google caption uses the configured API version and a header key", caption, vision, 200,
          {"caption": "private thoughts"}, call(studio_caption_path, caption_prompt, **studio_caption_key))
    check("Vertex caption selects the Vertex safety options and bearer key", caption, vision | {
        "api": "vertexai", "reverse_proxy": vertex, "proxy_password": "synthetic-vertex",
    }, 200, {"caption": "Vertex fixture"}, call(vertex_caption_path, caption_prompt | {"safetySettings": vertex_safety},
                                               **vertex_key))
    check("Google caption returns filtered-image error when candidates are missing", caption,
          vision | {"reverse_proxy": address + "/studio-filter"}, 500,
          "No candidates found, image was most likely filtered.",
          call(f"/studio-filter/{version}/models/gemini-2.0-flash:generateContent", caption_prompt, **studio_caption_key))
    check("Google caption maps upstream authorization error to the original JSON envelope", caption,
          vision | {"reverse_proxy": address + "/studio-error"}, 500, {"error": True},
          call(f"/studio-error/{version}/models/gemini-2.0-flash:generateContent", caption_prompt, **studio_caption_key))

    google_media = {
        "reverse_proxy": studio, "proxy_password": "synthetic-google", "api": "makersuite",
    }
    vertex_media = {
        "reverse_proxy": vertex, "proxy_password": "synthetic-vertex", "api": "vertexai",
    }
    pcm = b'\x00\xff\x02\x03'
    mp3 = b'\xff\xfa\x00\x10'
    video = b'\x00\x01binary-video\xff'
    wave = struct.pack("<4sI4s4sIHHIIHH4sI", b"RIFF", len(pcm) + 36, b"WAVE", b"fmt ", 16,
                       1, 1, 22050, 44100, 2, 16, b"data", len(pcm)) + pcm
    # The fixture HTTP server has no implicit JSON headers for binary replies.
    studio_tts = f"/studio/{version}/models/fixture-tts:generateContent"
    vertex_tts = "/vertex/v1/publishers/google/models/fixture-tts:generateContent"
    error_tts = f"/studio-error/{version}/models/fixture-tts:generateContent"
    no_audio_tts = f"/studio-no-audio/{version}/models/fixture-tts:generateContent"
    studio_imagen = f"/studio/{version}/models/imagen-3.0-generate-002:predict"
    vertex_imagen = "/vertex/v1/publishers/google/models/imagegeneration@fixture:predict"
    missing_imagen = f"/studio-error/{version}/models/imagen-3.0-generate-002:predict"
    studio_video = f"/studio/{version}/models/veo-3.1-generate-preview:predictLongRunning"
    studio_job = "models/veo-3.1-generate-preview/operations/fixture"
    studio_poll = f"/studio/{version}/{studio_job}"
    vertex_video = "/vertex/v1/publishers/google/models/veo-2.0-generate:predictLongRunning"
    vertex_poll = "/vertex/v1/publishers/google/models/veo-2.0-generate:fetchPredictOperation"
    vertex_job = "projects/fixture/locations/global/operations/fixture"
    job_error = f"/studio-error/{version}/models/veo-3.1-generate-preview:predictLongRunning"

    def audio_response(data, mime):
        return {"candidates": [{"content": {
            "parts": [{"inlineData": {"data": base64.b64encode(data).decode(), "mimeType": mime}}],
        }}]}

    replies.update({
        studio_tts: (200, {}, audio_response(pcm, "audio/L16;rate=22050")),
        vertex_tts: (200, {}, audio_response(mp3, "audio/mpeg")),
        error_tts: (429, {}, rejected),
        no_audio_tts: (200, {}, {"candidates": []}),
        studio_imagen: (200, {}, {"predictions": [{"bytesBase64Encoded": "Zm9v"}]}),
        vertex_imagen: (200, {}, {"predictions": [{"bytesBase64Encoded": "YmFy"}]}),
        missing_imagen: (429, {}, rejected),
        studio_video: (200, {}, {"name": studio_job}),
        studio_poll: (200, {}, {"done": True, "response": {"generateVideoResponse": {
            "generatedSamples": [{"video": {"uri": address + "/studio-video-file"}}],
        }}}),
        "/studio-video-file": (200, {"Content-Type": "video/mp4"}, video),
        vertex_video: (200, {}, {"name": vertex_job}),
        vertex_poll: (200, {}, {"done": True, "response": {"videos": [{"bytesBase64Encoded": "dmlkZW8="}]}}),
        job_error: (200, {}, {"done": True}),
    })
    routes = "/api/google"
    tts_request = {
        "contents": [{"role": "user", "parts": [{"text": "Read aloud"}]}],
        "generationConfig": {"responseModalities": ["AUDIO"], "speechConfig": {"voiceConfig": {
            "prebuiltVoiceConfig": {"voiceName": "Kore"},
        }}},
        "safetySettings": safety,
    }
    speech = {"model": "fixture-tts", "text": "Read aloud", "voice": "Kore"}
    check("Google native voice list matches the original catalogue", f"{routes}/list-native-voices", {}, 200, NO_BODY)
    check("Google native TTS wraps raw PCM in a WAV with the reported sample rate", f"{routes}/generate-native-tts",
          google_media | speech, 200, wave, call(studio_tts, tts_request, **studio_caption_key))
    check("Vertex native TTS passes through provider audio bytes", f"{routes}/generate-native-tts", vertex_media | speech,
          200, mp3, call(vertex_tts, tts_request | {"safetySettings": vertex_safety}, **vertex_key))
    check("Google native TTS retains upstream error status and message", f"{routes}/generate-native-tts",
          google_media | speech | {"reverse_proxy": address + "/studio-error"}, 429, {"error": "fixture rejection"},
          call(error_tts, tts_request, **studio_caption_key))
    check("Google native TTS reports successful upstream without audio", f"{routes}/generate-native-tts",
          google_media | speech | {"reverse_proxy": address + "/studio-no-audio"}, 500,
          {"error": "No audio data found in response"}, call(no_audio_tts, tts_request, **studio_caption_key))

    image_options = {"sampleCount": 1, "aspectRatio": "1:1",
                     "outputOptions": {"mimeType": "image/jpeg", "compressionQuality": 100}}
    check("Google Imagen uses stricter AI Studio parameters", f"{routes}/generate-image",
          google_media | {"prompt": "Draw", "seed": 47, "negative_prompt": "ignored"}, 200, {"image": "Zm9v"},
          call(studio_imagen, {"instances": [{"prompt": "Draw"}], "parameters": image_options | {
              "personGeneration": "allow_adult", "safetySetting": "block_low_and_above",
          }}, **studio_caption_key))
    check("Vertex Imagen handles legacy model flags and explicit seed", f"{routes}/generate-image",
          vertex_media | {"model": "imagegeneration@fixture", "prompt": "Draw", "aspect_ratio": "4:3",
                          "negative_prompt": "No text", "enhance": True, "seed": "47"}, 200, {"image": "YmFy"},
          call(vertex_imagen, {"instances": [{"prompt": "Draw"}], "parameters": image_options | {
              "aspectRatio": "4:3", "seed": 47, "enhancePrompt": True, "negativePrompt": "No text",
              "language": "auto", "addWatermark": False,
          }}, **vertex_key))
    check("Google Imagen wraps a rejected prediction", f"{routes}/generate-image",
          google_media | {"reverse_proxy": address + "/studio-error"}, 500, "Image generation request failed",
          call(missing_imagen, **studio_caption_key))

    video_options = {"negativePrompt": "", "durationSeconds": 8, "aspectRatio": "16:9",
                     "personGeneration": "allow_all", "seed": 15}
    check("Google Veo polls the job by name and downloads the video", f"{routes}/generate-video",
          google_media | {"prompt": "Film", "seed": 15, "seconds": 22}, 200,
          {"video": base64.b64encode(video).decode()},
          call(studio_video, {"instances": [{"prompt": "Film"}], "parameters": video_options}, **studio_caption_key),
          call(studio_poll, method="GET", **studio_caption_key),
          call("/studio-video-file", method="GET", **studio_caption_key))
    check("Vertex Veo polls via POST and returns provider video data", f"{routes}/generate-video",
          vertex_media | {"model": "veo-2.0-generate", "prompt": "Film", "seed": 15, "seconds": 2,
                          "negative_prompt": "Text"}, 200, {"video": "dmlkZW8="},
          call(vertex_video, {"instances": [{"prompt": "Film"}], "parameters": {
              "negativePrompt": "Text", "durationSeconds": 5, "aspectRatio": "16:9", "personGeneration": "allow_all",
          }}, **vertex_key),
          call(vertex_poll, {"operationName": vertex_job}, **vertex_key))
    check("Veo requires a job name before polling", f"{routes}/generate-video",
          google_media | {"reverse_proxy": address + "/studio-error", "seed": 15},
          500, "No video job name found in response", call(job_error, **studio_caption_key))



def compare_hosted_chat_models(node_args, rust_args, baseline, temp, env):
    providers = {
        "ai21": ("api.ai21.com", "/studio/v1/chat/completions"),
        "cohere": ("api.cohere.ai", "/v2/chat"),
        "minimax": ("api.minimax.io", "/v1/chat/completions"),
        "aimlapi": ("api.aimlapi.com", "/v1/chat/completions"),
        "chutes": ("llm.chutes.ai", "/v1/chat/completions"),
        "electronhub": ("api.electronhub.ai", "/v1/chat/completions"),
        "workers_ai": ("api.cloudflare.com", "/client/v4/accounts/test-account/ai/v1/chat/completions"),
        "fireworks": ("api.fireworks.ai", "/inference/v1/chat/completions"),
        "nanogpt": ("api.nano-gpt.com", "/api/v1/chat/completions"),
    }
    count = failures = 0
    hosts = [host for host, _ in providers.values()]
    directory = temp / "hosted-chat"
    with https_upstream_fixture(directory, hosts) as (proxy, ca, _, replies, trace):
        env = env | {"NODE_EXTRA_CA_CERTS": str(ca), "SILLYTAVERN_NANOGPT_USEDIRECTAPI": "true"}
        commands = []
        for name, command, flag in (("node", node_args, "--dataRoot"), ("rust", rust_args, "--data-root")):
            profile = directory / name / "default-user"
            profile.mkdir(parents=True)
            secrets = {"api_key_" + kind: [{"id": kind, "value": "synthetic-" + kind, "active": True, "label": kind}]
                       for kind in providers}
            (profile / "secrets.json").write_text(json.dumps(secrets))
            command = command.copy()
            command[command.index(flag) + 1] = profile.parent
            commands.append(command + ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy])
        with (running("Node hosted chat", commands[0], baseline, temp, env) as node,
              running("Rust hosted chat", commands[1], ROOT, temp, env) as rust):
            def check(kind, endpoint, body, path, reply):
                nonlocal count, failures
                count += 1
                host = providers[kind][0]
                replies[host, path] = (200, {}, reply)
                records = []
                for server in (node, rust):
                    trace.clear()
                    result = snapshot(server.send("POST", endpoint, body))
                    records.append(result | {"calls": trace.copy()})
                left, right = records
                name = f"{kind} {endpoint} preserves the original request and response"
                if (left != right or left["status"] != 200 or len(left["calls"]) != 1
                        or left["calls"][0]["host"] != host or left["calls"][0]["path"] != path):
                    failures += 1
                    print(f"FAIL {name}: {difference(left, right) if left != right else left}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            route = "/api/backends/chat-completions"
            for kind, (_, path) in providers.items():
                body = {"chat_completion_source": kind, "model": "fixture", "workers_ai_account_id": "test-account",
                        "messages": [{"role": "system", "name": "example_user", "content": "Instructions"},
                                     {"role": "user", "name": "Alex", "content": "Hello"}, {"role": "user", "content": "Again"}],
                        "max_tokens": 3500, "top_p": 0.4, "top_k": 55, "temperature": 0.27, "logprobs": 2, "seed": 42,
                        "stream": False, "stop": ["end"], "enable_web_search": True, "n": 2, "reasoning_effort": "high",
                        "include_reasoning": True, "user_name": "Reader", "tool_choice": "auto",
                        "tools": [{"type": "function", "function": {"name": "test", "parameters": {
                            "$schema": "app", "type": "object", "properties": {}}}}],
                        "json_schema": {"name": "schema", "value": {"type": "object", "properties": {}}},
                        "additional_parameters": {"include_body": "a: {test: true}\nb: false", "exclude_body": "[a.test, top_p]",
                                                  "include_headers": "Authorization: ignored\nX-Tenant: example"}}
                check(kind, f"{route}/generate", body, path, {"choices": [{"message": {"content": "ok"}}]})
            for kind, path, reply in (
                    ("workers_ai", "/client/v4/accounts/test-account/ai/models/search", {"result": [{"name": "name", "task": "text"}]}),
                    ("fireworks", "/v1/accounts/fireworks/models", {"models": [{
                        "contextLength": 8123, "name": "accounts/fireworks/models/glm-5p3", "displayName": "Demo"}]}),
                    ("nanogpt", "/api/v1/models", {"data": [{"id": "demo"}]})):
                check(kind, f"{route}/status", {"chat_completion_source": kind, "workers_ai_account_id": "test-account"}, path, reply)
            check("minimax", "/api/sd/minimax/generate", {"model": "image-01-live", "prompt": "hi", "style_type": "fiction", "seed": 0},
                  "/v1/image_generation", {"data": {"image_base64": ["Zm9v"]}})
    print(f"{count - failures}/{count} hosted chat and image cases matched", flush=True)
    return bool(failures)


def compare_hosted_text_models(node_args, rust_args, baseline, temp, env):
    hosts = ("api.together.xyz", "api.totalgpt.ai", "dreamgen.com", "openrouter.ai", "api.featherless.ai", "api.mancer.tech")
    count = failures = 0
    with https_upstream_fixture(temp / "hosted-text", hosts) as (proxy, ca, _, replies, trace):
        flags = ["--requestProxyEnabled", "true", "--requestProxyUrl", proxy]
        env = env | {"NODE_EXTRA_CA_CERTS": str(ca)}
        with (running("Node hosted text", node_args + flags, baseline, temp, env) as node,
              running("Rust hosted text", rust_args + flags, ROOT, temp, env) as rust):
            def check(kind, host, path, fields, sent, reply, expected=None):
                nonlocal count, failures
                count += 1
                replies[host, path] = (200, {}, reply)
                endpoint = "status" if sent is None else "generate"
                server_url = f"https://{host}" if kind == "mancer" else "https://unused.invalid"
                body = {"api_type": kind, "api_server": server_url, **fields}
                records = []
                for server in (node, rust):
                    trace.clear()
                    result = snapshot(server.send("POST", f"/api/backends/text-completions/{endpoint}", body))
                    records.append(result | {"calls": trace.copy()})
                left, right = records
                name = f"hosted text {kind} {endpoint} uses the provider host and request fields"
                if (left != right or left["status"] != 200 or left["body"] != (expected if expected is not None else reply)
                        or len(left["calls"]) != 1 or left["calls"][0]["host"] != host or left["calls"][0]["path"] != path
                        or left["calls"][0]["body"] != sent):
                    failures += 1
                    print(f"FAIL {name}: {difference(left, right) if left != right else left}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)

            reply = {"choices": [{"text": "A reply"}]}
            check("togetherai", "api.together.xyz", "/api/models", {}, None, [{"name": "together-model", "ready": True}],
                  {"result": "together-model", "data": [{"id": "together-model", "name": "together-model", "ready": True}]})
            check("togetherai", "api.together.xyz", "/v1/completions", {"prompt": "fixture", "top_k": 12, "seed": 5},
                  {"prompt": "fixture", "top_k": 12}, reply)
            check("openrouter", "openrouter.ai", "/api/v1/chat/completions",
                  {"model": "fixture", "provider": ["a", "b"], "allow_fallbacks": False, "quantizations": ["fp8"], "extra": True},
                  {"model": "fixture", "provider": {"allow_fallbacks": False, "order": ["a", "b"], "quantizations": ["fp8"]}},
                  {"choices": [{"message": {"content": "router"}}]})
            check("infermaticai", "api.totalgpt.ai", "/v1/completions", {"prompt": "fixture", "min_tokens": 2, "echo": True},
                  {"prompt": "fixture", "min_tokens": 2},
                  {"choices": [{"message": {"content": "inferred"}, "index": 0}, {"text": "fallback", "logprobs": None}]},
                  {"choices": [{"text": "inferred", "index": 0}, {"text": "fallback", "logprobs": None}]})
            check("featherless", "api.featherless.ai", "/v1/completions", {"prompt": "fixture", "guided_regex": ".*", "extra": True},
                  {"prompt": "fixture", "guided_regex": ".*"}, reply)
            for kind, host, path in (("mancer", "api.mancer.tech", "/oai/v1/completions"),
                                     ("dreamgen", "dreamgen.com", "/api/openai/v1/completions")):
                fields = {"prompt": "fixture", "extra": True}
                check(kind, host, path, fields, fields | {"api_type": kind, "api_server": "https://" + host}, reply)
    print(f"{count - failures}/{count} hosted text model cases matched", flush=True)
    return bool(failures)


def compare_model_proxy(node_args, rust_args, baseline, temp, env, address, replies, trace):
    hosted_failed = compare_hosted_text_models(node_args, rust_args, baseline, temp, env)
    chat_failed = compare_hosted_chat_models(node_args, rust_args, baseline, temp, env)
    model_url = "http://model-fixture.invalid"
    models = {"data": [{"id": "proxy-fixture-model"}]}
    model_reply = (200, {}, models)
    replies[model_url + "/proxy/v1/models"] = model_reply
    replies["/proxy-bypass/v1/models"] = model_reply
    replies[model_url + "/proxy-redirect/v1/models"] = (
        302, {"Location": address + "/proxy-bypass/v1/models"}, b""
    )
    endpoint = "/api/backends/text-completions/status"
    proxy_env = {key: value for key, value in env.items() if not key.lower().endswith("_proxy")}
    flags = ["--requestProxyEnabled", "true", "--requestProxyUrl", address, "--requestProxyBypass", "127.0.0.1"]
    count = failures = 0
    with running("Node model proxy", node_args + flags, baseline, temp, proxy_env) as node:
        with running("Rust model proxy", rust_args + flags, ROOT, temp, proxy_env) as rust:
            for name, base, expected_paths, expected_auth in (
                ("configured HTTP proxy", f"{model_url}/proxy", [model_url + "/proxy/v1/models"], ["Bearer synthetic-active"]),
                ("no-proxy loopback rule", f"{address}/proxy-bypass", ["/proxy-bypass/v1/models"], ["Bearer synthetic-active"]),
                ("cross-origin redirect drops credential", f"{model_url}/proxy-redirect",
                 [model_url + "/proxy-redirect/v1/models", "/proxy-bypass/v1/models"], ["Bearer synthetic-active", None]),
            ):
                count += 1
                records = []
                for server in (node, rust):
                    start = len(trace)
                    record = snapshot(server.send("POST", endpoint, {"api_server": base, "api_type": "generic"}))
                    records.append(record | {
                        "paths": [call["path"] for call in trace[start:]],
                        "authorization": [call["headers"].get("authorization") for call in trace[start:]],
                    })
                left, right = records
                expected = {
                    "body": {"result": "proxy-fixture-model", **models},
                    "paths": expected_paths, "authorization": expected_auth, "status": 200,
                }
                if left != right:
                    failures += 1
                    print(f"FAIL {name}: {difference(left, right)}", flush=True)
                elif any(left[key] != value for key, value in expected.items()):
                    failures += 1
                    print(f"FAIL {name}: unexpected baseline {left}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)
    print(f"{count - failures}/{count} outbound proxy cases matched", flush=True)
    return bool(failures) or hosted_failed or chat_failed


def compare_translation(node_args, rust_args, baseline, temp, env):
    local = "translation-fixture.invalid"
    hosts = (local, "api.deepl.com", "api-free.deepl.com", "translate.yandex.net",
             "bing.com", "www.bing.com", "translate.google.com", "oauth2.googleapis.com",
             "aiplatform.googleapis.com", "us-central1-aiplatform.googleapis.com")
    directory = temp / "translation-upstreams"
    with https_upstream_fixture(directory, hosts) as (proxy, ca, key, replies, trace):
        public_key = directory / "public.pem"
        signature = directory / "jwt.sig"
        subprocess.run(["openssl", "pkey", "-in", key, "-pubout", "-out", public_key], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        account = {"project_id": "active-project", "client_email": "translation@example.invalid",
                   "private_key": key.read_text()}
        values = {"deepl": "synthetic-deepl", "libre": "synthetic-libre",
                  "libre_url": f"https://{local}/libre?tenant=fixture",
                  "lingva_url": f"https://{local}/lingva/",
                  "oneringtranslator_url": f"https://{local}/onering?retired=1",
                  "deeplx_url": f"https://{local}/deeplx", "api_key_vertexai": "synthetic-vertex-express",
                  "vertexai_service_account_json": json.dumps(account)}
        secrets = {name: [{"id": "fixture", "label": "fixture", "value": value, "active": True}]
                   for name, value in values.items()}
        secrets["vertexai_service_account_json"].append({
            "id": "selected", "label": "Selected project", "active": False,
            "value": json.dumps({"project_id": "fixture-project"}),
        })
        commands = []
        for label, args, root_flag in (("Node", node_args, "--dataRoot"), ("Rust", rust_args, "--data-root")):
            data = directory / label
            (data / "default-user").mkdir(parents=True)
            (data / "default-user" / "secrets.json").write_text(json.dumps(secrets, ensure_ascii=False))
            command = args.copy()
            command[command.index(root_flag) + 1] = data
            command.extend(["--requestProxyEnabled", "true", "--requestProxyUrl", proxy,
                            "--requestProxyBypass", "127.0.0.1"])
            commands.append(command)
        proxy_env = {key: value for key, value in env.items()
                     if not key.lower().endswith("_proxy") and key != "NODE_EXTRA_CA_CERTS"}
        proxy_env.update({"NODE_EXTRA_CA_CERTS": str(ca), "NODE_USE_ENV_PROXY": "1",
                          "HTTPS_PROXY": proxy, "NO_PROXY": "127.0.0.1",
                          "SILLYTAVERN_DEEPL_FORMALITY": "prefer_more"})
        node_env = proxy_env.copy()
        node_help = subprocess.run(["node", "--help"], capture_output=True, text=True, check=True).stdout
        if "--use-env-proxy" not in node_help:
            # Old Node native fetch has no environment proxy. Use the same test transport
            # as the old server's other outbound calls for this isolated fixture.
            preload = directory / "proxy-native-fetch.cjs"
            preload.write_text("const { pathToFileURL } = require('node:url');\n"
                               "const path = require('node:path');\n"
                               "const source = path.join(process.cwd(), 'node_modules/node-fetch/src/index.js');\n"
                               "globalThis.fetch = (...args) => import(pathToFileURL(source).href).then(m => m.default(...args));\n")
            node_env["NODE_OPTIONS"] = "--require=" + str(preload)

        def google_payload(reply):
            return (")]}'\n\n" + json.dumps(reply, ensure_ascii=False) + "\n").encode()

        def google_rpc(call):
            rpc = dict(call["query"])["rpcids"]
            items = json.loads(dict(call["body"])["f.req"])[0]
            if rpc == "MkEWBc":
                source = json.loads(items[0][1])[0][0]
                decoded = None if source == "blocked" else [None, [[["Fallback", None, None, None, None,
                                                                      [["Olá"], [""], ["mundo"]]]]], "en"]
                if source == "fallback":
                    decoded = [None, [[["Standalone"]]], "en"]
                result = None if decoded is None else json.dumps(decoded, ensure_ascii=False)
                data = [["wrb.fr", rpc, result, None, "0"]]
            else:
                batch = [(item[-1], json.loads(item[1])[0]) for item in items]
                data = [["wrb.fr", rpc, json.dumps([base64.b64encode(
                    {"first": b"\xffFA", "second": b"\x00SB", "one": b"\xffONE"}.get(text, b"speech")
                ).decode()]), None, index] for index, text in reversed(batch)]
            return (200, {}, google_payload(data))

        def libre_reply(call):
            text = call["body"]["q"]
            if text == "reject":
                return (429, {}, {"translatedText": "must never be shown"})
            if text == "missing":
                return (200, {}, {})
            return (200, {}, {"translatedText": "Libre fixture"})

        timestamp = time.time_ns() // 1_000_000
        bing_html = (f'<span data-iid="iid-fixture"></span><script>'
                     f'var IG:"ig-fixture"; var params_AbusePreventionHelper = '
                     f'[{timestamp},"synthetic-bing",600000]</script>').encode()

        def bing_reply(call):
            form = dict(call["body"])
            if form["text"] == "captcha":
                return (401, {}, {"ShowCaptcha": True})
            if form["text"] == "missing type":
                return (200, {}, b"fixture missing content type")
            if form["to"] == "pt":
                if not form.get("isGenderDebiasViewPresent"):
                    return (200, {"Content-Type": "text/html", "IsGenderDebiasedTranslation": "1"}, b"gendered")
                return (200, {}, {"masculineTranslation": "Bing masculino", "feminineTranslation": "Feminino"})
            return (200, {}, [{"translations": [{"text": "Bing fixture", "to": form["to"]}]}])

        vertex_reply = {"candidates": [{"content": {"parts": [{"text": "Vertex model fixture"}]}}]}
        replies.update({
            (local, "/libre"): libre_reply,
            (local, "/lingva/auto/zh/%E4%BD%A0%E5%A5%BD%20a%2Fb!"): (200, {}, {"translation": "Lingva fixture"}),
            (local, "/lingva/auto/pt/rejected"): (503, {}, {"translation": "not returned"}),
            (local, "/onering"): (200, {}, {"result": "OneRing fixture"}),
            (local, "/deeplx"): (200, {}, {"data": "DeepLX fixture"}),
            ("api.deepl.com", "/v2/translate"): (200, {}, {"translations": [{"text": "DeepL pro fixture"}]}),
            ("api-free.deepl.com", "/v2/translate"): (200, {}, {"translations": [{"text": "DeepL free fixture"}]}),
            ("translate.yandex.net", "/api/v1/tr.json/translate"): (200, {}, {"text": ["first", None, "last"]}),
            ("bing.com", "/translator"): (302, {"Location": "https://www.bing.com/translator"}, b""),
            ("www.bing.com", "/translator"): (200, {"Content-Type": "text/html"}, bing_html),
            ("www.bing.com", "/ttranslatev3"): bing_reply,
            ("translate.google.com", "/_/TranslateWebserverUi/data/batchexecute"): google_rpc,
            ("oauth2.googleapis.com", "/token"): (200, {}, {"access_token": "synthetic-vertex-token"}),
            ("aiplatform.googleapis.com", "/v1/projects/fixture-project/locations/global/publishers/google/models/fixture:generateContent"):
                (200, {}, vertex_reply),
            ("us-central1-aiplatform.googleapis.com", "/v1/publishers/google/models/fixture:generateContent"):
                (200, {}, vertex_reply),
        })

        def normalize(record):
            record = record.copy()
            record["query"] = [
                (name, "<request>" if name == "_reqid" and re.fullmatch(r"[1-9][0-9]{3}", value)
                 or name == "ucid" and re.fullmatch(r"[0-9a-f]{32}", value) else value)
                for name, value in record["query"]
            ]
            if record["host"] == "oauth2.googleapis.com":
                form = dict(record["body"])
                assertion = form.pop("assertion", "")
                try:
                    token_header, claims, encoded_sig = assertion.split(".")
                    decode = lambda encoded: base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4))
                    signature.write_bytes(decode(encoded_sig))
                    verified = subprocess.run(["openssl", "dgst", "-sha256", "-verify", public_key, "-signature", signature],
                                              input=f"{token_header}.{claims}".encode(), capture_output=True).returncode == 0
                    claims = json.loads(decode(claims))
                    issued = claims.pop("iat")
                    expires = claims.pop("exp")
                    valid = verified and isinstance(issued, int) and abs(issued - time.time()) < 30 and expires == issued + 3600
                    form["assertion"] = {"header": json.loads(decode(token_header)), "claims": claims, "verified": valid}
                except (ValueError, KeyError, TypeError, OSError):
                    form["assertion"] = {"verified": False}
                record["body"] = form
            elif record["host"] == "translate.google.com":
                form = dict(record["body"])
                items = json.loads(form["f.req"])[0]
                record["body"] = [[rpc, json.loads(args), unused, index] for rpc, args, unused, index in items]
            return record

        count = failures = 0
        with running("Node translation", commands[0], baseline, temp, node_env) as node:
            with running("Rust translation", commands[1], ROOT, temp, proxy_env) as rust:
                def call(host, path, method="POST", query=NO_BODY, body=NO_BODY, **headers):
                    return {"host": host, "path": path, "method": method, "body": body, "query": query,
                            "headers": {name.replace("_", "-"): value for name, value in headers.items()}}

                def check(name, path, payload, status, expected, *outbound):
                    nonlocal count, failures
                    count += 1
                    records = []
                    for label, server in (("Node", node), ("Rust", rust)):
                        start = len(trace)
                        try:
                            raw = server.send("POST", path, payload)
                        except OSError as exc:
                            failures += 1
                            print(f"FAIL {name}: {label} transport error: {exc}", flush=True)
                            print(server.log.read_text(errors="replace")[-3000:], flush=True)
                            return
                        item = snapshot(raw)
                        if isinstance(expected, bytes):
                            item["body"] = raw[2]
                        records.append(item | {"calls": [normalize(record) for record in trace[start:]]})
                    left, right = records
                    if left != right:
                        failures += 1
                        print(f"FAIL {name}: {difference(left, right)}", flush=True)
                        return
                    observed = left["calls"]
                    differs = len(observed) != len(outbound) or any(
                        any(actual[key] != value for key, value in template.items()
                            if key != "headers" and value is not NO_BODY)
                        or any(actual["headers"].get(key) != value for key, value in template["headers"].items())
                        for actual, template in zip(observed, outbound)
                    )
                    if left["status"] != status or expected is not NO_BODY and left["body"] != expected or differs:
                        failures += 1
                        print(f"FAIL {name}: unexpected baseline {left}", flush=True)
                    else:
                        print(f"PASS {name}", flush=True)

                form = "application/x-www-form-urlencoded"
                json_type = "application/json"
                input_google = {"text": "Hello world", "lang": "pt-BR"}
                query_libre = [("tenant", "fixture")]
                check("LibreTranslate maps language and sends the configured key", "/api/translate/libre",
                      {"text": "Hello", "lang": "zh-TW"}, 200, "Libre fixture",
                      call(local, "/libre", query=query_libre,
                           body={"q": "Hello", "target": "zt", "source": "auto", "format": "text", "api_key": "synthetic-libre"}))
                check("LibreTranslate rejects an upstream HTTP error", "/api/translate/libre",
                      {"text": "reject", "lang": "pt-PT"}, 500, "Internal Server Error",
                      call(local, "/libre", query=query_libre,
                           body={"q": "reject", "target": "pt", "source": "auto", "format": "text", "api_key": "synthetic-libre"}))
                check("LibreTranslate sends an empty success for a missing translation", "/api/translate/libre",
                      {"text": "missing", "lang": "zh-CN"}, 200, "", call(local, "/libre"))
                check("LibreTranslate rejects missing text", "/api/translate/libre", {"lang": "zh-CN"}, 400, "Bad Request")

                check("Lingva encodes Unicode and reserved path separators", "/api/translate/lingva",
                      {"text": "你好 a/b!", "lang": "zh-CN"}, 200, "Lingva fixture",
                      call(local, "/lingva/auto/zh/%E4%BD%A0%E5%A5%BD%20a%2Fb!", "GET"))
                check("Lingva discards a translation from an unsuccessful upstream status", "/api/translate/lingva",
                      {"text": "rejected", "lang": "pt-PT"}, 500, "Internal Server Error",
                      call(local, "/lingva/auto/pt/rejected", "GET"))
                check("OneRing replaces the old query and preserves the source and target language", "/api/translate/onering",
                      {"text": "A + B?", "from_lang": "auto", "to_lang": "pt-BR", "lang": "pt-PT"}, 200, "OneRing fixture",
                      call(local, "/onering", "GET", [("text", "A + B?"), ("from_lang", "auto"), ("to_lang", "pt-BR")]))
                check("OneRing validates all three request fields", "/api/translate/onering",
                      {"text": "Hello", "from_lang": "auto"}, 400, "Bad Request")
                check("DeepLX maps Chinese to ZH and forwards text in JSON", "/api/translate/deeplx",
                      {"text": "Hello", "lang": "zh-TW"}, 200, "DeepLX fixture",
                      call(local, "/deeplx", body={"text": "Hello", "source_lang": "auto", "target_lang": "ZH"},
                           content_type=json_type, accept=json_type))
                check("DeepL Pro applies configured formality", "/api/translate/deepl",
                      {"text": "Hello", "lang": "de", "endpoint": "pro"}, 200, "DeepL pro fixture",
                      call("api.deepl.com", "/v2/translate", body=[("text", "Hello"), ("target_lang", "de"), ("formality", "prefer_more")],
                           authorization="DeepL-Auth-Key synthetic-deepl", content_type=form, accept=json_type))
                check("DeepL Free maps Chinese without formality", "/api/translate/deepl",
                      {"text": "Hello", "lang": "zh-CN"}, 200, "DeepL free fixture",
                      call("api-free.deepl.com", "/v2/translate", body=[("text", "Hello"), ("target_lang", "ZH")],
                           authorization="DeepL-Auth-Key synthetic-deepl", content_type=form, accept=json_type))

                yandex_query = [("ucid", "<request>"), ("srv", "android"), ("format", "text")]
                check("Yandex sends repeated chunks and joins response items as the baseline does", "/api/translate/yandex",
                      {"chunks": ["a", "b", "!"], "lang": "zh-TW"}, 200, "first,,last",
                      call("translate.yandex.net", "/api/v1/tr.json/translate", query=yandex_query,
                           body=[("text", "a"), ("text", "b"), ("text", "!"), ("lang", "zh")], content_type=form))
                check("Yandex handles a string chunk list by Unicode code point", "/api/translate/yandex",
                      {"chunks": "a😀", "lang": "pt-PT"}, 200, "first,,last",
                      call("translate.yandex.net", "/api/v1/tr.json/translate", query=yandex_query,
                           body=[("text", "a"), ("text", "😀"), ("lang", "pt")], content_type=form))
                check("Yandex rejects a non-iterable chunk list", "/api/translate/yandex",
                      {"chunks": {"bad": True}, "lang": "pt"}, 500, "Internal Server Error")

                rpc_path = "/_/TranslateWebserverUi/data/batchexecute"

                def google_call(rpc, items):
                    query = [("rpcids", rpc), ("source-path", "/"), ("f.sid", ""), ("bl", ""), ("hl", "en-US"),
                             ("soc-app", "1"), ("soc-platform", "1"), ("soc-device", "1"), ("_reqid", "<request>"), ("rt", "c")]
                    return call("translate.google.com", rpc_path, query=query, body=items,
                                content_type="application/x-www-form-urlencoded;charset=UTF-8")

                check("Google Translate sends batch RPC and joins translated sentences", "/api/translate/google",
                      input_google, 200, "Olá mundo",
                      google_call("MkEWBc", [["MkEWBc", [["Hello world", "auto", "pt", False], [None]], None, "0"]]))
                check("Google Translate supports the single-string batch result fallback", "/api/translate/google",
                      {"text": "fallback", "lang": "French"}, 200, "Standalone",
                      google_call("MkEWBc", [["MkEWBc", [["fallback", "auto", "fr", False], [None]], None, "0"]]))
                check("Google Translate handles a missing upstream RPC payload", "/api/translate/google",
                      {"text": "blocked", "lang": "en"}, 500, "Internal Server Error",
                      google_call("MkEWBc", [["MkEWBc", [["blocked", "auto", "en", False], [None]], None, "0"]]))
                check("Google Translate rejects unsupported languages", "/api/translate/google",
                      {"text": "hello", "lang": "not-a-language"}, 500, "Internal Server Error")

                check("Google Translate voice catalogue matches all language codes and names", "/api/google/list-voices", {}, 200, NO_BODY)
                check("Google Translate voice accepts a single input and emits MP3 bytes", "/api/google/generate-voice",
                      {"text": "one"}, 200, b"\xffONE",
                      google_call("jQ1olc", [["jQ1olc", ["one", "en", True], None, "0"]]))
                check("Google Translate TTS reorders and concatenates a batch of audio clips", "/api/google/generate-voice",
                      {"text": ["first", {"text": "second", "to": "Japanese"}], "voice": "English"}, 200, b"\xffFA\x00SB",
                      google_call("jQ1olc", [["jQ1olc", ["first", "en", True], None, "0"],
                                             ["jQ1olc", ["second", "ja", True], None, "1"]]))
                check("Google Translate voice validates the per-clip UTF-16 length", "/api/google/generate-voice",
                      {"text": "😀" * 101}, 500, "Internal server error")

                def bing_call(number, text, lang, gendered=False):
                    query = [("isVertical", "1"), ("IG", "ig-fixture"), ("IID", f"iid-fixture.{number}"),
                             ("ref", "TThis"), ("edgepdftranslator", "1")]
                    body = [("fromLang", "auto-detect"), ("text", text), ("token", "synthetic-bing"),
                            ("key", str(timestamp)), ("to", lang), ("tryFetchingGenderDebiasedTranslations", "true")]
                    if gendered:
                        body.append(("isGenderDebiasViewPresent", "true"))
                    return call("www.bing.com", "/ttranslatev3", query=query, body=body,
                                content_type=form, referer="https://www.bing.com/translator")

                check("Bing reads a redirected session and maps simplified Chinese", "/api/translate/bing",
                      {"text": "  hello  ", "lang": "zh-CN"}, 200, "Bing fixture",
                      call("bing.com", "/translator", "GET"), call("www.bing.com", "/translator", "GET"),
                      bing_call(1, "hello", "zh-Hans"))
                check("Bing reuses credentials and fetches the gendered response", "/api/translate/bing",
                      {"text": "hello", "lang": "pt-BR"}, 200, "Bing masculino",
                      bing_call(2, "hello", "pt"), bing_call(2, "hello", "pt", True))
                check("Bing stops after a provider CAPTCHA or authorization failure", "/api/translate/bing",
                      {"text": "captcha", "lang": "en"}, 500, "Internal Server Error", bing_call(3, "captcha", "en"))
                check("Bing rejects a response without a content type", "/api/translate/bing",
                      {"text": "missing type", "lang": "en"}, 500, "Internal Server Error", bing_call(4, "missing type", "en"))
                check("Bing whitespace-only input produces the baseline empty response", "/api/translate/bing",
                      {"text": "  \t", "lang": "en"}, 200, "")
                check("Bing rejects unsupported languages with the session already available", "/api/translate/bing",
                      {"text": "hello", "lang": "not-a-language"}, 500, "Internal Server Error")

                generation = "/api/backends/chat-completions/generate"
                payload = {"chat_completion_source": "vertexai", "model": "fixture",
                           "messages": [{"role": "user", "content": "Question"}]}
                expected = {"choices": [{"message": {"content": "Vertex model fixture"}}],
                            "responseContent": {"parts": [{"text": "Vertex model fixture"}]}}
                claims = {"iss": "translation@example.invalid", "scope": "https://www.googleapis.com/auth/cloud-platform",
                          "aud": "https://oauth2.googleapis.com/token"}
                check("Vertex Full signs a verifiable JWT, exchanges it for OAuth, and calls the selected project", generation,
                      payload | {"vertexai_auth_mode": "full", "vertexai_region": "global", "secret_id": "selected"},
                      200, expected,
                      call("oauth2.googleapis.com", "/token", content_type=form, body={
                          "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
                          "assertion": {"header": {"alg": "RS256", "typ": "JWT"}, "claims": claims, "verified": True},
                      }),
                      call("aiplatform.googleapis.com",
                           "/v1/projects/fixture-project/locations/global/publishers/google/models/fixture:generateContent",
                           query=[], authorization="Bearer synthetic-vertex-token"))
                check("Vertex Express sends the active key to the regional API", generation, payload, 200, expected,
                      call("us-central1-aiplatform.googleapis.com", "/v1/publishers/google/models/fixture:generateContent",
                           query=[("key", "synthetic-vertex-express")], authorization=None))

        print(f"{count - failures}/{count} translation, legacy speech and Vertex authentication cases matched", flush=True)
        return bool(failures)



def compare_relocated_startup(rust_args, temp, env):
    installed = temp / "installed application"
    binary = installed / "bin" / Path(rust_args[0]).name
    binary.parent.mkdir(parents=True)
    shutil.copy2(rust_args[0], binary)
    (installed / "default").symlink_to(ROOT / "default", target_is_directory=True)
    (installed / "public").mkdir()
    marker = b"Static content from the installed application"
    (installed / "public/index.html").write_bytes(marker)
    bundled = installed / "rust/vendor/frontend"
    bundled.mkdir(parents=True)
    (bundled / "lib.js").write_bytes(b"export const installed = true;")
    # Start outside the checkout and let both the asset root and bundle be discovered.
    with running("Rust relocated startup", [binary], temp, temp, env) as server:
        home = server.send("GET", "/")
        bundle = server.send("GET", "/lib.js")
        expected = (200, marker, 200, b"export const installed = true;")
        actual = (home[0], home[2], bundle[0], bundle[2])
    if actual != expected:
        print("FAIL Rust relocated startup did not serve the installed assets", flush=True)
        return True
    print("PASS Rust relocated startup serves assets and bundle from the installed application", flush=True)
    return False


def main():
    from access_log_cases import compare_access_log
    from rebuild_cases import compare_rebuild
    from cloud_discovery_cases import compare_cloud_discovery
    from cloud_generation_cases import compare_cloud_generation
    from cloud_images_cases import compare_cloud_images
    from cloud_images_extended_cases import compare_cloud_images_extended
    from cloud_speech_cases import compare_cloud_speech
    from local_caption_cases import compare_local_caption
    from local_classify_cases import compare_local_classify
    from local_speech_cases import compare_local_speech
    from multimodal_models_cases import compare_multimodal_models
    from openai_media_cases import compare_openai_media
    from openai_transcription_cases import compare_openai_transcription
    from openai_video_cases import compare_openai_video
    from speech_provider_cases import compare_speech_providers

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="origin/develop", help="Node baseline Git revision")
    parser.add_argument("--node-modules", type=Path, help="Dependencies installed from the Node baseline lockfile")
    parser.add_argument("--snapshot", type=Path, help="Write the Node response snapshots to this file")
    parser.add_argument("--lazy-characters", action="store_true", help="Enable character catalog startup")
    args = parser.parse_args()
    node_modules = args.node_modules.resolve() if args.node_modules else None
    revision = git("rev-parse", "--verify", args.revision + "^{commit}")
    subprocess.run(["cargo", "build", "--locked", "--release", "--manifest-path", ROOT / "rust/Cargo.toml",
                    "--target-dir", ROOT / "rust/target"], cwd=ROOT, check=True)
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("SILLYTAVERN_") and key != "NODE_OPTIONS"}
    env["NODE_ENV"] = "production"
    env["SILLYTAVERN_ENABLEDOWNLOADABLETOKENIZERS"] = "false"
    if args.lazy_characters:
        env["SILLYTAVERN_PERFORMANCE_LAZYLOADCHARACTERS"] = "true"
        env["SILLYTAVERN_PERFORMANCE_CHARACTERCATALOGSTARTUP"] = "true"
    print(f"Node baseline {revision}", flush=True)
    with tempfile.TemporaryDirectory(prefix="st-parity-") as path:
        temp = Path(path).resolve()
        binary_name = "sillytavern-rebuild.exe" if os.name == "nt" else "sillytavern-rebuild"
        # Keep version metadata available without populating the checkout with server sources.
        subprocess.run(["git", "clone", "--quiet", "--no-checkout", "--local", ROOT, temp], check=True)
        # The server resolves global extension installs against the application root.
        # Keep every run independent of other suites and of the user's extensions.
        shutil.copytree(ROOT / "public", temp / "public", ignore=shutil.ignore_patterns("third-party"))
        for relative in ("default", "src/tokenizers", "rust/vendor/frontend"):
            shutil.copytree(ROOT / relative, temp / relative)
        binary = temp / binary_name
        shutil.copy2(ROOT / "rust/target/release" / binary_name, binary)
        with reference(temp / "develop", revision, node_modules) as baseline:
            subprocess.run(["node", "docker/build-lib.js"], cwd=baseline, env=env, check=True)
            if not list(baseline.glob("dist/_webpack/*/output/lib.js")):
                raise RuntimeError("The Node baseline did not produce its frontend bundle")
            config = temp / "config.yaml"
            shutil.copyfile(baseline / "default/config.yaml", config)
            config.write_text(config.read_text().replace('format: "jpg"', 'format: "png"', 1))
            config.write_text(config.read_text().replace('format: "jpg"', 'format: "png"', 1))
            node_data = temp / "node-data"
            rust_data = temp / "rust-data"
            cached_model = gzip.compress((baseline / "src/tokenizers/claude.json").read_bytes())
            for directory in (node_data, rust_data):
                cache = directory / "_cache"
                cache.mkdir(parents=True)
                (cache / "qwen2.json.gz").write_bytes(cached_model)
                profile = directory / "default-user"
                profile.mkdir()
                (profile / "stats.json").write_text(json.dumps({"legacy": {"user_word_count": 7}, "timestamp": 1}))
            node_args = ["node", "server.js", "--configPath", config, "--dataRoot", node_data,
                         "--browserLaunchEnabled", "false"]
            with running("Node", node_args, baseline, temp, env) as node:
                bundles = list(node_data.glob("_webpack/*/output/lib.js"))
                if not bundles:
                    bundles = list(baseline.glob("dist/_webpack/*/output/lib.js"))
                bundle, = bundles
                rust_args = [binary, "--config-path", config,
                             "--data-root", rust_data, "--bundle", temp / "rust/vendor/frontend/lib.js"]
                with running("Rust", rust_args, ROOT, temp, env) as rust:
                    extensions_failed = compare_extensions(node, rust, node_data, rust_data, baseline, temp)
                    data_maid_failed = compare_data_maid(node, rust, node_data, rust_data)
                    default_failed = compare(node, rust, args.snapshot, args.lazy_characters, node_data, rust_data)
            rebuild_failed = compare_rebuild(node_args, rust_args, baseline, temp, env)
            admission_node_data, admission_rust_data = temp / "node-admission", temp / "rust-admission"
            saved = {key: [{"id": key, "label": key, "active": True, "value": value}]
                     for key, value in (("api_key_claude", "synthetic-key"), ("libre_url", "https://translation.invalid"))}
            for path in (admission_node_data, admission_rust_data):
                profile = path / "default-user"
                profile.mkdir(parents=True)
                (profile / "secrets.json").write_text(json.dumps(saved))
                errors = path / "_errors"
                errors.mkdir()
                shutil.copyfile(baseline / "default/content/errors/forbidden-by-whitelist.html",
                                errors / "forbidden-by-whitelist.html")
            admission_env = env | {
                "SILLYTAVERN_LISTEN": "true",
                "SILLYTAVERN_LISTENADDRESS_IPV4": "127.0.0.1",
                "SILLYTAVERN_WHITELISTDOCKERHOSTS": "false",
                "SILLYTAVERN_BASICAUTHMODE": "true",
                "SILLYTAVERN_BASICAUTHUSER_USERNAME": "fixture-user",
                "SILLYTAVERN_BASICAUTHUSER_PASSWORD": "fixture:password",
                "SILLYTAVERN_RATELIMITING_BASICAUTHMAXATTEMPTS": "2",
                "SILLYTAVERN_WHITELIST": json.dumps(["127.0.0.1", "192.0.2.0/24", "198.51.100.10-198.51.100.20",
                                                   "203.0.113.*", "2001:db8::*:192.0.2.9", "1.2.3.4"]),
                "SILLYTAVERN_FORWARDEDHEADERS_CFCONNECTINGIP": "true",
                "SILLYTAVERN_HOSTWHITELIST_ENABLED": "true",
                "SILLYTAVERN_HOSTWHITELIST_HOSTS": json.dumps(["tavern.invalid", ".example.invalid"]),
                "SILLYTAVERN_CORS_METHODS": json.dumps(["OPTIONS", "POST"]),
                "SILLYTAVERN_CORS_ALLOWEDHEADERS": json.dumps(["X-Fixture", "Content-Type"]),
                "SILLYTAVERN_CORS_EXPOSEDHEADERS": json.dumps(["X-Response-Time", "ETag"]),
                "SILLYTAVERN_CORS_MAXAGE": "120 seconds",
                "SILLYTAVERN_ALLOWKEYSEXPOSURE": "true",
            }
            # Origin lists are supported through YAML. An environment override
            # is read as a literal origin because the Node default is a string.
            config.write_text(config.read_text().replace('    - "null"', '    - "https://browser.invalid"')
                              .replace("  credentials: false", '  credentials: " TRUE "'))
            node_args[node_args.index(node_data)] = admission_node_data
            rust_args[rust_args.index(rust_data)] = admission_rust_data
            authorization = "Basic " + base64.b64encode(b"fixture-user:fixture:password").decode()
            ready = {"Authorization": authorization}
            with running("Node admission", node_args, baseline, temp, admission_env, ready) as node:
                with running("Rust admission", rust_args, ROOT, temp, admission_env, ready) as rust:
                    admission_failed = compare_admission(node, rust, admission_node_data, admission_rust_data,
                                                         authorization, saved)
            node_args[node_args.index(admission_node_data)] = node_data
            rust_args[rust_args.index(admission_rust_data)] = rust_data
            tls_failed = compare_https(node_args, rust_args, baseline, temp, env)
            network_failed = compare_network(node_args, rust_args, node_data, rust_data, baseline, temp, env)
            access_log_failed = compare_access_log(node_args, rust_args, baseline, temp, env)
            node_accounts, rust_accounts = temp / "node-accounts", temp / "rust-accounts"
            node_args[node_args.index(node_data)] = node_accounts
            rust_args[rust_args.index(rust_data)] = rust_accounts
            account_env = env | {
                "SILLYTAVERN_ENABLEUSERACCOUNTS": "true", "SILLYTAVERN_SSO_AUTHELIAAUTH": "true",
                "SILLYTAVERN_BACKUPS_CHAT_THROTTLEINTERVAL": "300",
                "SILLYTAVERN_GIT_BACKEND": "builtin",
            }
            with running("Node accounts", node_args, baseline, temp, account_env) as node:
                with running("Rust accounts", rust_args, ROOT, temp, account_env) as rust:
                    accounts_failed = compare_accounts(node, rust, node_accounts, rust_accounts)
                    builtin_failed = compare_extensions(node, rust, node_accounts, rust_accounts, baseline, temp, builtin=True)
            node_basic, rust_basic = temp / "node-per-user-basic", temp / "rust-per-user-basic"
            node_args[node_args.index(node_accounts)] = node_basic
            rust_args[rust_args.index(rust_accounts)] = rust_basic
            account_auth_failed = compare_account_auth(node_args, rust_args, node_basic, rust_basic,
                                                       baseline, temp, env)
            node_model, rust_model = temp / "node-model", temp / "rust-model"
            node_args[node_args.index(node_basic)] = node_model
            rust_args[rust_args.index(rust_basic)] = rust_model
            secrets = {
                "api_key_generic": [{"id": "active-fixture", "value": "synthetic-active", "label": "active", "active": True},
                                    {"id": "selected-fixture", "value": "synthetic-selected", "label": "selected", "active": False}],
                "api_key_tabby": [{"id": "tabby-fixture", "value": "synthetic-tabby", "label": "active", "active": True}],
                "api_key_koboldcpp": [{"id": "kobold-fixture", "value": "synthetic-kobold", "label": "active", "active": True}],
                "api_key_llamacpp": [{"id": "llamacpp-fixture", "value": "synthetic-llamacpp", "label": "active", "active": True}],
                "api_key_openai": [{"id":"openai-active","value":"synthetic-openai-active","label":"active","active":True},
                                   {"id":"openai-selected","value":"synthetic-openai-selected","label":"selected","active":False}],
                "api_key_custom": [{"id":"manual-id","value":"synthetic-legacy-custom","label":"manual","active":True}],
                "vertexai_service_account_json": [{"id": "vertex-fixture", "value": '{"client_email": "fixture@example.invalid"}',
                                                   "label": "fixture", "active": True}],
                "api_key_azure_openai": [{"id": "azure-active", "value": "synthetic-azure-active", "label": "active", "active": True},
                                         {"id": "azure-selected", "value": "synthetic-azure-selected", "label": "selected", "active": False}],
            }
            for directory in (node_model, rust_model):
                profile = directory / "default-user"
                profile.mkdir(parents=True)
                (profile / "secrets.json").write_text(json.dumps(secrets))
            with model_fixture() as (address, replies, trace):
                model_env = env | {
                    "SILLYTAVERN_PRIVATEADDRESSWHITELIST_ENABLED": "true",
                    "SILLYTAVERN_PRIVATEADDRESSWHITELIST_ALLOWEDRANGES": '["127.0.0.1/32"]',
                    "SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD": "false",
                    "SILLYTAVERN_EXTENSIONS_MODELS_EMBEDDING": "fixture/embedding",
                    "SILLYTAVERN_OLLAMA_BATCHSIZE": "24",
                    "SILLYTAVERN_OLLAMA_KEEPALIVE": "420",
                    "SILLYTAVERN_PROMPTPLACEHOLDER": "Fixture placeholder.",
                    "SILLYTAVERN_MISTRAL_ENABLEPREFIX": "true",
                    "SILLYTAVERN_GEMINI_APIVERSION": "fixture-v1",
                    "SILLYTAVERN_CLAUDE_ENABLESYSTEMPROMPTCACHE": "true",
                    "SILLYTAVERN_CLAUDE_EXTENDEDTTL": "true",
                    "SILLYTAVERN_CLAUDE_CACHINGATDEPTH": "0",
                    "SILLYTAVERN_OPENAI_CAPTIONSYSTEMPROMPT": "Use a single description.",
                    "SILLYTAVERN_REQUESTOVERRIDES": json.dumps([{"hosts": [urlsplit(address).netloc],
                                                                "headers": {"X-Model-Fixture": "shared"}}]),
                }
                with running("Node models", node_args, baseline, temp, model_env) as node:
                    with running("Rust models", rust_args, ROOT, temp, model_env) as rust:
                        models_failed = compare_models(node, rust, address, replies, trace, node_model, rust_model)
                        chat_models_failed = compare_chat_completion(node, rust, address, replies, trace)
                        providers_failed = compare_chat_providers(node, rust, address, replies, trace)
                        local_images_failed = compare_local_image_providers(node, rust, address, replies, trace)
                model_proxy_failed = compare_model_proxy(node_args, rust_args, baseline, temp, model_env,
                                                        address, replies, trace)
            horde_images_failed = compare_horde_images(node_args, rust_args, baseline, temp, env)
            cors_proxy_failed = compare_cors_proxy(node_args, rust_args, baseline, temp, env)
            cloud_images_failed = compare_cloud_images(node_args, rust_args, baseline, temp, env)
            cloud_images_extended_failed = compare_cloud_images_extended(node_args, rust_args, baseline, temp, env)
            cloud_generation_failed = compare_cloud_generation(node_args, rust_args, baseline, temp, env)
            cloud_discovery_failed = compare_cloud_discovery(node_args, rust_args, baseline, temp, env)
            cloud_speech_failed = compare_cloud_speech(node_args, rust_args, baseline, temp, env)
            multimodal_models_failed = compare_multimodal_models(node_args, rust_args, baseline, temp, env)
            novelai_images_failed = compare_novelai_images(node_args, rust_args, baseline, temp, env)
            metadata_failed, metadata_count = compare_model_metadata(node_args, rust_args, baseline, temp, env)
            print(f"{metadata_count - metadata_failed}/{metadata_count} model metadata cases matched", flush=True)
            speech_failed = compare_speech_providers(node_args, rust_args, baseline, temp, env)
            openai_media_count, openai_media_failed = compare_openai_media(node_args, rust_args, baseline, temp, env)
            print(f"{openai_media_count - openai_media_failed}/{openai_media_count} OpenAI media cases matched", flush=True)
            openai_transcription_failed = compare_openai_transcription(node_args, rust_args, baseline, temp, env)
            openai_video_failed = compare_openai_video(node_args, rust_args, baseline, temp, env)
            translation_failed = compare_translation(node_args, rust_args, baseline, temp, env)
            local_caption_failed = compare_local_caption(node_args, rust_args, baseline, temp, env)
            local_classify_failed = compare_local_classify(node_args, rust_args, baseline, temp, env)
            local_speech_failed = compare_local_speech(node_args, rust_args, baseline, temp, env)
            return any((default_failed, rebuild_failed, admission_failed, tls_failed, network_failed,
                        access_log_failed, accounts_failed,
                        account_auth_failed, extensions_failed, builtin_failed, models_failed,
                        chat_models_failed, providers_failed, model_proxy_failed, translation_failed,
                        local_images_failed, data_maid_failed, horde_images_failed, novelai_images_failed,
                        metadata_failed, speech_failed, openai_media_failed, openai_transcription_failed,
                        openai_video_failed, cors_proxy_failed, cloud_images_failed, cloud_speech_failed,
                        multimodal_models_failed,
                        cloud_images_extended_failed, cloud_generation_failed, cloud_discovery_failed,
                        local_caption_failed, local_classify_failed, local_speech_failed,
                        compare_relocated_startup(rust_args, temp, env)))


if __name__ == "__main__":
    raise SystemExit(main())
