"""
Zero-dependency Python SDK for Anthobrowse.

Provides:
- `AnthobrowseClient`: multiplexed async TCP / Unix Domain Socket binary client
  (zero Base64 overhead for screenshots).
- `AnthobrowseHttpClient`: lightweight HTTP/JSON client talking to `POST /crawl`,
  `GET /healthz`, and `GET /metrics.json` on `--metrics-http`.
"""

from __future__ import annotations

import importlib.util
import json
import pathlib
import urllib.request
from typing import Any, Dict, Optional

# Load the canonical zero-dependency socket client so both paths stay 100% in sync.
_ROOT_CLIENT = pathlib.Path(__file__).resolve().parents[2] / "anthobrowse_client.py"
if _ROOT_CLIENT.exists():
    _spec = importlib.util.spec_from_file_location("_anthobrowse_root_client", _ROOT_CLIENT)
    assert _spec and _spec.loader
    _mod = importlib.util.module_from_spec(_spec)
    _spec.loader.exec_module(_mod)
    AnthobrowseClient = _mod.AnthobrowseClient
    CrawlResponse = _mod.CrawlResponse
else:  # pragma: no cover - fallback when installed as an sdist without parent dir
    from anthobrowse_client._socket import AnthobrowseClient, CrawlResponse  # type: ignore


class AnthobrowseHttpClient:
    """Zero-dependency HTTP/JSON client for Anthobrowse `--metrics-http` (`POST /crawl`)."""

    def __init__(self, base_url: str = "http://127.0.0.1:9877", timeout: float = 60.0) -> None:
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout

    def healthz(self) -> Dict[str, Any]:
        with urllib.request.urlopen(f"{self.base_url}/healthz", timeout=self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def metrics_json(self) -> Dict[str, Any]:
        with urllib.request.urlopen(f"{self.base_url}/metrics.json", timeout=self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def crawl(self, payload: Dict[str, Any], timeout: Optional[float] = None) -> Dict[str, Any]:
        data = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            f"{self.base_url}/crawl",
            data=data,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=timeout or self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def crawl_batch(
        self,
        requests: list[Dict[str, Any]],
        concurrency: int = 8,
        timeout: Optional[float] = None,
    ) -> list[Dict[str, Any]]:
        data = json.dumps({"requests": requests, "concurrency": concurrency}).encode("utf-8")
        req = urllib.request.Request(
            f"{self.base_url}/crawl/batch",
            data=data,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=timeout or self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))


__all__ = ["AnthobrowseClient", "AnthobrowseHttpClient", "CrawlResponse"]
