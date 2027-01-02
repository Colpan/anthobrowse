#!/usr/bin/env python3
"""Self-contained local-fixture end-to-end integration test for Anthobrowse.

Exercises:
  1. Chrome CDP WebSocket, full-page stitched PNG & JPEG, --main-content-only, and image-only overlays
  2. HTTP-first gzip decompression
  3. Daemon stateful session lifecycle via Python SDK (open+XHR+reconcile -> click -> JPEG -> export -> close)
  4. MCP HTTP persistent keep-alive, base64 JPEG screenshot, Origin/CSRF/SSRF security guards

Usage:
  python3 scripts/integration_test.py [--bin ./target/debug/anthobrowse] [--chrome-bin /path/to/chrome]
"""
import argparse
import asyncio
import base64
import gzip
import http.client
import http.server
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "clients"))
from anthobrowse_client import AnthobrowseClient  # noqa: E402

IMG_SVG = (
    "data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' width='300' height='120'>"
    "<rect width='300' height='120' fill='%232255aa'/><text x='16' y='70' fill='white' font-size='24'>"
    "2 MONTHS FREE</text></svg>"
)

STATIC_HTML = """<!doctype html>
<html><head><title>Static Gzip</title></head>
<body><main><h1>Sunset Lofts Static Guide</h1>
<p>Welcome to Sunset Lofts, offering spacious one-bedroom and two-bedroom apartment homes with modern kitchens,
rooftop lounge, fitness center, resident co-working space, pet spa, and direct downtown transit access.</p>
<p>Floorplans start at $1,850 per month for one-bedroom homes and $2,150 per month for two-bedroom homes with
flexible 12-month and 15-month lease terms available year-round and zero hidden administrative fees.</p>
</main></body></html>
"""

HTML = f"""<!doctype html>
<html>
<head>
  <title>Integration Fixture</title>
  <script type="application/ld+json">{{"@type":"Offer","price":"2150.00","name":"2BR Lofts"}}</script>
</head>
<body style="margin:0;font-family:sans-serif;">
  <nav><a href="/nav">NavBoilerplate</a></nav>
  <main style="min-height:2200px;padding:24px;background:linear-gradient(#eef,#dde);">
    <h1>Sunset Lofts</h1>
    <p>2BR starting at $2,150/mo</p>
    <button id="reveal-btn" onclick="document.getElementById('secret').textContent='REVEALED_SPECIAL_99'">Reveal Special</button>
    <p id="secret">Click above</p>
  </main>
  <div id="promo-drawer" role="dialog" style="position:fixed;bottom:10px;right:10px;width:300px;height:120px;background:#fff;z-index:9999;">
    <img src="{IMG_SVG}" width="300" height="120" style="display:block;width:300px;height:120px;" />
  </div>
  <footer><p>FooterBoilerplate</p></footer>
  <script>fetch('/api/units.json').then(r => r.json()).then(d => {{ window.__u = d; }});</script>
</body>
</html>
"""
API_JSON = json.dumps({"unit": "402", "price": "2150.00", "xhrOnlyPromo": "Waived Admin Fee"})


class FixtureHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/api/units.json":
            body = API_JSON.encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/gzip":
            body = gzip.compress(STATIC_HTML.encode())
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            body = HTML.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Set-Cookie", "ab_session=ok123; Path=/")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default=os.path.join(ROOT, "target", "debug", "anthobrowse"))
    ap.add_argument("--chrome-bin", default=os.environ.get("CHROME_HEADLESS_SHELL", ""))
    args = ap.parse_args()
    chrome_args = ["--chrome-bin", args.chrome_bin] if args.chrome_bin else []

    fix_port = free_port()
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", fix_port), FixtureHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base_url = f"http://127.0.0.1:{fix_port}"

    try:
        with tempfile.TemporaryDirectory() as tmp:
            # 1. Chrome CDP + stitched PNG/JPEG + --main-content-only + image-only overlay
            png_path = os.path.join(tmp, "full.png")
            jpg_path = os.path.join(tmp, "full.jpg")
            out_png = json.loads(
                subprocess.check_output(
                    [
                        args.bin, "crawl", base_url + "/",
                        "--visible-only", "--markdown", "--main-content-only", "--extract-structured",
                        "--full-page", "--screenshot", png_path,
                    ] + chrome_args,
                    text=True,
                )
            )
            png_bytes = open(png_path, "rb").read()
            assert png_bytes[:8] == b"\x89PNG\r\n\x1a\n"
            png_w, png_h = struct.unpack(">II", png_bytes[16:24])
            assert png_w >= 800 and png_h >= 2000
            assert "NavBoilerplate" not in out_png["markdown"]
            assert "FooterBoilerplate" not in out_png["markdown"]
            assert "[image-only overlay]" in out_png["markdown"]
            assert any(o.get("image_only") for o in out_png["visible_page"]["overlays"])

            subprocess.check_output(
                [args.bin, "crawl", base_url + "/", "--full-page", "--screenshot", jpg_path] + chrome_args,
                text=True,
            )
            jpg_bytes = open(jpg_path, "rb").read()
            assert jpg_bytes[:3] == b"\xff\xd8\xff" and jpg_bytes[-2:] == b"\xff\xd9"
            print(f"PASS 1: CDP + PNG ({png_w}x{png_h}) + JPEG ({len(jpg_bytes)}B) + main_content_only + image-only overlay")

            # 2. HTTP-first gzip
            out_gz = json.loads(
                subprocess.check_output(
                    [args.bin, "crawl", base_url + "/gzip", "--http-first", "--markdown"] + chrome_args,
                    text=True,
                )
            )
            assert out_gz["telemetry"]["http_first_hit"] is True
            assert "Sunset Lofts Static Guide" in out_gz["markdown"]
            print("PASS 2: HTTP-first gzip decompression")

            # 3. Daemon stateful session + Python SDK
            tcp_port, met_port = free_port(), free_port()
            d_proc = subprocess.Popen(
                [args.bin, "serve", "--tcp", f"127.0.0.1:{tcp_port}", "--metrics-http", f"127.0.0.1:{met_port}", "--workers", "1"] + chrome_args,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            async def run_daemon():
                for _ in range(60):
                    try:
                        if urllib.request.urlopen(f"http://127.0.0.1:{met_port}/healthz", timeout=0.5).status == 200:
                            break
                    except Exception:
                        await asyncio.sleep(0.15)
                client = await AnthobrowseClient.connect_tcp("127.0.0.1", tcp_port)
                opened = await client.session_open(base_url + "/", capture_url_patterns=["*api*"], reconcile_goal="rent and promos")
                assert opened.meta["ok"] and len(opened.meta.get("captured_responses", [])) >= 1
                sid = opened.meta["session_id"]
                rec = opened.meta.get("reconciliation") or {}
                assert any(f["value"] == "2150.00" for f in rec.get("verified_visible", []))
                assert any(f["value"] == "Waived Admin Fee" for f in rec.get("embedded_only", []))
                acted = await client.session_act(sid, "click", selector="#reveal-btn")
                assert acted.meta["ok"] and "REVEALED_SPECIAL_99" in (acted.meta.get("markdown") or "")
                shot = await client.session_screenshot(sid)
                assert shot.meta["ok"] and shot.screenshot_bytes[:3] == b"\xff\xd8\xff"
                exp = await client.session_export(sid)
                cookies = (exp.meta.get("session_state") or {}).get("cookies", [])
                assert any(c.get("name") == "ab_session" and c.get("value") == "ok123" for c in cookies)
                assert json.loads(urllib.request.urlopen(f"http://127.0.0.1:{met_port}/healthz").read())["live_daemon_sessions"] == 1
                assert (await client.session_close(sid)).meta["ok"]
                await client.close()
                assert json.loads(urllib.request.urlopen(f"http://127.0.0.1:{met_port}/healthz").read())["live_daemon_sessions"] == 0

            try:
                asyncio.run(run_daemon())
                print("PASS 3: Daemon stateful lifecycle + Python SDK + /healthz telemetry")
            finally:
                d_proc.kill()
                d_proc.wait(timeout=5)

            # 4. MCP HTTP keep-alive + security guards
            mcp_port = free_port()
            mcp_proc = subprocess.Popen(
                [args.bin, "mcp", "--http", f"127.0.0.1:{mcp_port}"] + chrome_args,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            try:
                for _ in range(40):
                    try:
                        with socket.create_connection(("127.0.0.1", mcp_port), timeout=0.2):
                            break
                    except OSError:
                        time.sleep(0.1)

                c_bad = http.client.HTTPConnection("127.0.0.1", mcp_port, timeout=10)
                c_bad.request("POST", "/mcp", body=b"{}", headers={"Content-Type": "application/json", "Origin": "https://evil.example"})
                assert c_bad.getresponse().status == 403
                c_bad.close()

                c_ct = http.client.HTTPConnection("127.0.0.1", mcp_port, timeout=10)
                c_ct.request("POST", "/mcp", body=b"{}", headers={"Content-Type": "text/plain"})
                assert c_ct.getresponse().status == 415
                c_ct.close()

                conn = http.client.HTTPConnection("127.0.0.1", mcp_port, timeout=30)
                def rpc(method, params, rid):
                    conn.request(
                        "POST", "/mcp",
                        body=json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}),
                        headers={"Content-Type": "application/json", "Connection": "keep-alive"},
                    )
                    r = conn.getresponse()
                    return r.status, conn.sock.fileno(), json.loads(r.read().decode())

                s1, fd1, _ = rpc("initialize", {}, 1)
                s2, fd2, r2 = rpc("tools/call", {"name": "anthobrowse_crawl", "arguments": {"url": base_url + "/"}}, 2)
                assert s1 == 200 and s2 == 200 and fd1 == fd2 and r2["result"]["isError"] is True
                s3, fd3, r3 = rpc("tools/call", {"name": "anthobrowse_session_open", "arguments": {"url": base_url + "/", "allow_private_network": True}}, 3)
                assert s3 == 200 and fd3 == fd1
                txt = r3["result"]["content"][0]["text"]
                sid = [l.split(":", 1)[1].strip() for l in txt.splitlines() if l.startswith("session_id:")][0]
                s4, fd4, r4 = rpc("tools/call", {"name": "anthobrowse_session_screenshot", "arguments": {"session_id": sid}}, 4)
                assert s4 == 200 and fd4 == fd1
                img_item = [c for c in r4["result"]["content"] if c.get("type") == "image"][0]
                assert base64.b64decode(img_item["data"])[:3] == b"\xff\xd8\xff"
                s5, fd5, _ = rpc("tools/call", {"name": "anthobrowse_session_close", "arguments": {"session_id": sid}}, 5)
                assert s5 == 200 and fd5 == fd1
                conn.close()
                print("PASS 4: MCP HTTP keep-alive + Origin/CSRF/SSRF guards + base64 screenshot")
            finally:
                mcp_proc.terminate()
                mcp_proc.wait(timeout=5)
    finally:
        srv.shutdown()

    print("ALL INTEGRATION TESTS PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
