"""Compare the opt-in CORS proxy against a loopback-only upstream."""

from contextlib import contextmanager
import gzip
import http.server
import json
import threading
from urllib.parse import quote


DISABLED = "CORS proxy is disabled. Enable it in config.yaml or use the --corsProxy flag."
FORWARDED = ("accept-encoding", "authorization", "content-type", "x-fixture")
STRIPPED = ("x-csrf-token", "cookie", "origin", "referer", "x-forwarded-for",
            "x-forwarded-proto", "x-forwarded-host", "x-real-ip", "sec-fetch-mode",
            "sec-fetch-site", "sec-fetch-dest")


@contextmanager
def upstream():
    trace = []
    payload = b"\x00proxy-\xe9"

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def handle_request(self):
            size = int(self.headers.get("Content-Length", "0"))
            headers = {
                key: self.headers[key] for key in (*FORWARDED, *STRIPPED) if key in self.headers
            }
            trace.append((self.command, self.path, headers, self.rfile.read(size)))
            if self.path == "/unauthorized":
                body = "服务拒绝".encode()
                self.send_response(401)
            elif self.path.startswith("/gzip"):
                body = gzip.compress(payload)
                self.send_response(200)
                self.send_header("Content-Encoding", "gzip")
            elif self.path == "/redirect":
                body = b""
                self.send_response(302)
                self.send_header("Location", "/redirected")
            else:
                body = b"proxied"
                self.send_response(201)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("X-Fixture-Reply", "private-upstream")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = handle_request

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as listener:
        worker = threading.Thread(target=listener.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{listener.server_port}", trace, payload
        finally:
            listener.shutdown()
            worker.join()


def compare_cors_proxy(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, NO_BODY, running

    count = failures = 0
    with upstream() as (address, trace, payload):
        def run(name, args, cwd, flag, enabled):
            data = temp / f"proxy-{name}"
            args = args.copy()
            args[args.index(flag) + 1] = data
            return running(name, args + ["--corsProxy", str(enabled).lower()], cwd, temp, env)

        def check(servers, name, method, destination, code, expected, calls=(),
                  request_body=NO_BODY, headers=None, reason=None, content_type=None, csrf=True):
            nonlocal count, failures
            count += 1
            results = []
            for server in servers:
                start = len(trace)
                target = destination(server) if callable(destination) else address + destination
                route = "/proxy/" + quote(target, safe="")
                request_headers = dict(headers or {})
                if csrf and method not in ("GET", "HEAD"):
                    request_headers.pop("Cookie", None)
                    request_headers["X-CSRF-Token"] = server.csrf
                status, response_headers, body = server.send(method, route, request_body, request_headers, csrf=False)
                results.append(((status, body, response_headers.get("Content-Type"),
                                 response_headers.get("Content-Encoding"),
                                 response_headers.get("X-Fixture-Reply"),
                                 server.last_reason if reason else None), trace[start:]))
            expected_result = ((code, expected, content_type, None, None, reason), list(calls))
            if results != [expected_result, expected_result]:
                failures += 1
                print(f"FAIL {name}: Node={results[0]!r} Rust={results[1]!r} expected={expected_result!r}",
                      flush=True)
            else:
                print(f"PASS {name}", flush=True)

        with run("Node CORS proxy", node_args, baseline, "--dataRoot", True) as node:
            with run("Rust CORS proxy", rust_args, ROOT, "--data-root", True) as rust:
                servers = (node, rust)
                encodings = {"accept-encoding": "gzip, deflate, br"}
                check(servers, "CORS proxy decodes the destination query and gzipped bytes", "GET",
                      "/gzip?q=hello%20there&n=2", 200, payload,
                      [("GET", "/gzip?q=hello%20there&n=2", encodings, b"")])
                check(servers, "CORS proxy follows a redirect", "GET", "/redirect", 201, b"proxied",
                      [("GET", "/redirect", encodings, b""), ("GET", "/redirected", encodings, b"")])
                check(servers, "CORS proxy preserves upstream 401 text behind a 400 status",
                      "GET", "/unauthorized", 400, "服务拒绝".encode(),
                      [("GET", "/unauthorized", encodings, b"")], reason="Unauthorized")
                check(servers, "CORS proxy forwards HEAD without a body", "HEAD", "/echo", 201, b"",
                      [("HEAD", "/echo", encodings, b"")])
                check(servers, "CORS proxy rejects requests to the same server", "GET",
                      lambda server: server.url + "/version", 400, b"Circular requests are not allowed",
                      content_type="text/html; charset=utf-8")
                incoming = {
                    "Cookie": "fixture=synthetic", "Origin": "http://fixture.invalid",
                    "Referer": "http://fixture.invalid/page", "X-CSRF-Token": "synthetic",
                    "X-Forwarded-For": "127.0.0.1", "X-Forwarded-Proto": "http",
                    "X-Forwarded-Host": "fixture.invalid", "X-Real-IP": "127.0.0.1",
                    "Sec-Fetch-Mode": "cors", "Sec-Fetch-Site": "same-origin", "Sec-Fetch-Dest": "empty",
                    "Accept-Encoding": "zstd", "Authorization": "Bearer fixture",
                    "X-Fixture": "public", "Content-Type": "application/json",
                }
                outgoing = encodings | {"authorization": "Bearer fixture", "x-fixture": "public",
                                        "content-type": "application/json"}
                for method in ("POST", "PUT", "PATCH", "DELETE"):
                    check(servers, f"CORS proxy {method} rejects invalid CSRF", method,
                          "/echo", 403, b"Forbidden", headers=incoming, csrf=False,
                          content_type="text/plain; charset=utf-8")
                for method in ("POST", "PUT", "PATCH"):
                    body = b'{"prompt":"hello","n":2}'
                    check(servers, f"CORS proxy {method} forwards only allowed headers and JSON", method,
                          "/echo", 201, b"proxied", [(method, "/echo", outgoing, body)],
                          request_body=body, headers=incoming)
                form_type = "application/x-www-form-urlencoded"
                form = b"field%5Blabel%5D=test&tags%5B%5D=first&tags%5B%5D=last"
                parsed = b'{"field":{"label":"test"},"tags":["first","last"]}'
                check(servers, "CORS proxy parses nested form fields", "POST", "/echo", 201,
                      b"proxied", [("POST", "/echo", encodings | {"content-type": form_type}, parsed)],
                      request_body=form, headers={"Content-Type": form_type})
                check(servers, "CORS proxy supplies the default body for an empty POST", "POST",
                      "/echo", 201, b"proxied", [
                          ("POST", "/echo", encodings | {"content-type": "text/plain;charset=UTF-8"}, b"{}"),
                      ])
                check(servers, "CORS proxy forwards DELETE without a body", "DELETE", "/echo", 201,
                      b"proxied", [("DELETE", "/echo", encodings, b"")])
                check(servers, "CORS proxy handles a missing destination", "GET", lambda _: "",
                      500, b"Internal Server Error", content_type="text/plain; charset=utf-8")

        with run("Node disabled CORS proxy", node_args, baseline, "--dataRoot", False) as node:
            with run("Rust disabled CORS proxy", rust_args, ROOT, "--data-root", False) as rust:
                check((node, rust), "CORS proxy reports when disabled", "GET", "/echo", 404,
                      DISABLED.encode(), content_type="text/html; charset=utf-8")
    print(f"{count - failures}/{count} CORS proxy cases matched", flush=True)
    return bool(failures)
