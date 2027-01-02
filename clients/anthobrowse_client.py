"""
Zero-dependency async Python client for Anthobrowse's multiplexed binary socket daemon.
Supports both Unix Domain Sockets (`/tmp/anthobrowse.sock` on Linux/macOS) and TCP (`127.0.0.1:9876`).

Wire format:
  Request:  [u32 req_id (BE)][u32 json_len (BE)][json_utf8_bytes]
  Response: [u32 req_id (BE)][u32 json_len (BE)][u32 img_len (BE)][json_utf8_bytes][raw_img_bytes]
"""

from __future__ import annotations
import asyncio
import json
import struct
from dataclasses import dataclass
from typing import Any, Dict, List, Optional


@dataclass
class CrawlResponse:
    meta: Dict[str, Any]
    screenshot_bytes: bytes  # Raw PNG/JPEG bytes (zero Base64 overhead!)


class AnthobrowseClient:
    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self._reader = reader
        self._writer = writer
        self._next_id = 0
        self._pending: Dict[int, asyncio.Future[CrawlResponse]] = {}
        self._reader_task = asyncio.create_task(self._read_loop())

    @classmethod
    async def connect_tcp(cls, host: str = "127.0.0.1", port: int = 9876) -> "AnthobrowseClient":
        reader, writer = await asyncio.open_connection(host, port)
        sock = writer.get_extra_info("socket")
        if sock is not None:
            import socket
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        return cls(reader, writer)

    @classmethod
    async def connect_unix(cls, path: str = "/tmp/anthobrowse.sock") -> "AnthobrowseClient":
        reader, writer = await asyncio.open_unix_connection(path)
        return cls(reader, writer)

    async def _read_loop(self) -> None:
        try:
            while True:
                hdr = await self._reader.readexactly(12)
                req_id, meta_len, img_len = struct.unpack(">III", hdr)
                meta_raw = await self._reader.readexactly(meta_len)
                img_raw = await self._reader.readexactly(img_len) if img_len > 0 else b""
                fut = self._pending.pop(req_id, None)
                if fut and not fut.done():
                    fut.set_result(CrawlResponse(meta=json.loads(meta_raw), screenshot_bytes=img_raw))
        except (asyncio.IncompleteReadError, ConnectionError):
            for fut in self._pending.values():
                if not fut.done():
                    fut.set_exception(ConnectionError("Anthobrowse daemon connection closed"))
            self._pending.clear()

    async def _send_raw(self, req_dict: Dict[str, Any]) -> CrawlResponse:
        self._next_id = (self._next_id + 1) & 0xFFFFFFFF
        req_id = self._next_id
        payload = json.dumps(req_dict).encode("utf-8")

        loop = asyncio.get_running_loop()
        fut: asyncio.Future[CrawlResponse] = loop.create_future()
        self._pending[req_id] = fut

        self._writer.write(struct.pack(">II", req_id, len(payload)) + payload)
        await self._writer.drain()
        return await fut

    async def crawl(
        self,
        url: str = "",
        selectors: Optional[List[str]] = None,
        ready_js: Optional[str] = None,
        ready_selector: Optional[str] = None,
        extract_js: Optional[str] = None,
        extract_visible: Optional[Dict[str, Any]] = None,
        extract_html: Optional[Dict[str, Any]] = None,
        extract_structured: bool = False,
        probe_actions: Optional[Dict[str, Any]] = None,
        investigate: Optional[Dict[str, Any]] = None,
        force_dynamic: Optional[Dict[str, Any]] = None,
        flush_deferred_timers_ms: Optional[int] = None,
        dismiss_cookies: Optional[bool] = None,
        expand_disclosures_clicks: Optional[int] = None,
        accelerate_timers: bool = False,
        block_media_during_crawl: bool = True,
        block_video: bool = True,
        block_fonts: bool = False,
        block_trackers: bool = False,
        block_analytics_keep_gtm: bool = False,
        block_social_and_widgets: bool = False,
        stub_blocked_resources: bool = False,
        use_shared_cache: bool = False,
        bandwidth_saver: bool = False,
        http_first: bool = False,
        http_profile: Optional[str] = None,
        decision_escalate: bool = False,
        escalation_goal: Optional[str] = None,
        escalation_threshold: Optional[float] = None,
        if_none_match: Optional[str] = None,
        if_modified_since: Optional[str] = None,
        previous_content_hash: Optional[str] = None,
        navigation_timeout_ms: Optional[int] = None,
        ready_timeout_ms: Optional[int] = None,
        dom_settle_ms: Optional[int] = None,
        fail_fast_on_block: bool = True,
        fail_fast_on_not_found: bool = False,
        block_private_network: bool = False,
        proxy: Optional[str] = None,
        fallback_proxy: Optional[str] = None,
        proxy_bypass_list: Optional[str] = None,
        proxy_connect_timeout_ms: Optional[int] = None,
        context_key: Optional[str] = None,
        context_ttl_secs: Optional[int] = None,
        clear_cookies_on_reuse: bool = False,
        reset_context: bool = False,
        extra_blocked_urls: Optional[List[str]] = None,
        capture_url_patterns: Optional[List[str]] = None,
        steps: Optional[List[Dict[str, Any]]] = None,
        strict_steps: bool = False,
        screenshot: Optional[Dict[str, Any]] = None,
        viewport_width: Optional[int] = None,
        profile: Optional[str] = None,
        timezone: Optional[str] = None,
        locale: Optional[str] = None,
        fingerprint_noise: bool = False,
        extract_markdown: bool = False,
        reconcile_embedded: bool = False,
        reconcile_goal: Optional[str] = None,
        extract_prompt: Optional[str] = None,
        extract_schema: Optional[Dict[str, Any]] = None,
        extract_model: Optional[str] = None,
        session_cmd: Optional[Dict[str, Any]] = None,
        engine: Optional[str] = None,
        export_session: bool = False,
        extra_headers: Optional[Dict[str, str]] = None,
        cookies: Optional[List[Dict[str, Any]]] = None,
    ) -> CrawlResponse:
        return await self._send_raw(
            {
                "url": url,
                "selectors": selectors or [],
                "ready_js": ready_js,
                "ready_selector": ready_selector,
                "extract_js": extract_js,
                "extract_visible": extract_visible,
                "extract_html": extract_html,
                "extract_structured": extract_structured,
                "probe_actions": probe_actions,
                "investigate": investigate,
                "force_dynamic": force_dynamic,
                "flush_deferred_timers_ms": flush_deferred_timers_ms,
                "dismiss_cookies": dismiss_cookies,
                "expand_disclosures_clicks": expand_disclosures_clicks,
                "accelerate_timers": accelerate_timers,
                "block_media_during_crawl": block_media_during_crawl,
                "block_video": block_video,
                "block_fonts": block_fonts,
                "block_trackers": block_trackers,
                "block_analytics_keep_gtm": block_analytics_keep_gtm,
                "block_social_and_widgets": block_social_and_widgets,
                "stub_blocked_resources": stub_blocked_resources,
                "use_shared_cache": use_shared_cache,
                "bandwidth_saver": bandwidth_saver,
                "http_first": http_first,
                "http_profile": http_profile,
                "decision_escalate": decision_escalate,
                "escalation_goal": escalation_goal,
                "escalation_threshold": escalation_threshold,
                "if_none_match": if_none_match,
                "if_modified_since": if_modified_since,
                "previous_content_hash": previous_content_hash,
                "navigation_timeout_ms": navigation_timeout_ms,
                "ready_timeout_ms": ready_timeout_ms,
                "dom_settle_ms": dom_settle_ms,
                "fail_fast_on_block": fail_fast_on_block,
                "fail_fast_on_not_found": fail_fast_on_not_found,
                "block_private_network": block_private_network,
                "proxy": proxy,
                "fallback_proxy": fallback_proxy,
                "proxy_bypass_list": proxy_bypass_list,
                "proxy_connect_timeout_ms": proxy_connect_timeout_ms,
                "context_key": context_key,
                "context_ttl_secs": context_ttl_secs,
                "clear_cookies_on_reuse": clear_cookies_on_reuse,
                "reset_context": reset_context,
                "extra_blocked_urls": extra_blocked_urls or [],
                "capture_url_patterns": capture_url_patterns or [],
                "steps": steps or [],
                "strict_steps": strict_steps,
                "viewport_width": viewport_width,
                "profile": profile,
                "timezone": timezone,
                "locale": locale,
                "fingerprint_noise": fingerprint_noise,
                "extract_markdown": extract_markdown,
                "reconcile_embedded": reconcile_embedded,
                "reconcile_goal": reconcile_goal,
                "extract_prompt": extract_prompt,
                "extract_schema": extract_schema,
                "extract_model": extract_model,
                "session_cmd": session_cmd,
                "engine": engine,
                "screenshot": screenshot,
                "export_session": export_session,
                "extra_headers": extra_headers or {},
                "cookies": cookies or [],
            }
        )

    async def session_open(
        self,
        url: str,
        *,
        max_actions: int = 60,
        profile: Optional[str] = None,
        timezone: Optional[str] = None,
        locale: Optional[str] = None,
        fingerprint_noise: bool = False,
        proxy: Optional[str] = None,
        bandwidth_saver: bool = True,
        force_dynamic: Optional[Dict[str, Any]] = None,
        dismiss_cookies: Optional[bool] = True,
        reconcile_goal: Optional[str] = None,
        block_private_network: bool = False,
        extra_headers: Optional[Dict[str, str]] = None,
        cookies: Optional[List[Dict[str, Any]]] = None,
        capture_url_patterns: Optional[List[str]] = None,
    ) -> CrawlResponse:
        """Open a persistent stateful research session and return session_id, markdown, reconciliation, and @a_NNN handles."""
        return await self.crawl(
            url=url,
            profile=profile,
            timezone=timezone,
            locale=locale,
            fingerprint_noise=fingerprint_noise,
            proxy=proxy,
            bandwidth_saver=bandwidth_saver,
            force_dynamic=force_dynamic,
            dismiss_cookies=dismiss_cookies,
            reconcile_goal=reconcile_goal,
            block_private_network=block_private_network,
            extra_headers=extra_headers,
            cookies=cookies,
            capture_url_patterns=capture_url_patterns,
            session_cmd={"op": "open", "max_actions": max_actions},
        )

    async def session_act(
        self,
        session_id: str,
        action: str,
        *,
        handle: Optional[str] = None,
        selector: Optional[str] = None,
        value: Optional[str] = None,
        url: Optional[str] = None,
        max_actions: int = 60,
        reconcile_goal: Optional[str] = None,
    ) -> CrawlResponse:
        """Execute click/fill/select/goto/scroll/back/dismiss_cookies/force_dynamic/snapshot on a live session."""
        return await self.crawl(
            url=url or "",
            reconcile_goal=reconcile_goal,
            session_cmd={
                "op": "act",
                "session_id": session_id,
                "action": action,
                "handle": handle,
                "selector": selector,
                "value": value,
                "url": url,
                "max_actions": max_actions,
            },
        )

    async def session_screenshot(
        self,
        session_id: str,
        *,
        full_page: bool = False,
        strip_overlays: bool = True,
    ) -> CrawlResponse:
        """Capture zero-Base64 raw JPEG screenshot bytes from a live session (`resp.screenshot_bytes`)."""
        return await self.crawl(
            url="",
            session_cmd={
                "op": "screenshot",
                "session_id": session_id,
                "full_page": full_page,
                "strip_overlays": strip_overlays,
            },
        )

    async def session_export(self, session_id: str) -> CrawlResponse:
        """Export cookies, User-Agent, and headers (`resp.meta['session_state']`) from a live session."""
        return await self.crawl(
            url="",
            session_cmd={"op": "export", "session_id": session_id},
        )

    async def session_close(self, session_id: str) -> CrawlResponse:
        """Close and release a live daemon session."""
        return await self.crawl(
            url="",
            session_cmd={"op": "close", "session_id": session_id},
        )

    async def investigate(
        self,
        url: str,
        goal: str = "",
        checks: Optional[List[Dict[str, Any]]] = None,
        extract: Optional[Dict[str, Any]] = None,
        form_inputs: Optional[Dict[str, str]] = None,
        max_steps: int = 6,
        parallel_branches: int = 1,
        hybrid_deterministic_first: bool = True,
        enable_backtracking: bool = True,
        multimodal_fallback: bool = True,
        capture_xhr_json: bool = True,
        allow_private_network: bool = False,
        max_input_tokens: Optional[int] = None,
        max_wall_time_ms: Optional[int] = None,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        proxy: Optional[str] = None,
        context_key: Optional[str] = None,
        clear_cookies_on_reuse: bool = False,
    ) -> Dict[str, Any]:
        """
        Run an autonomous decision-driven investigation on a daemon compiled with `--features decision`.
        Returns the `InvestigationReport` dict (or raises `RuntimeError` if `ok` is False).
        """
        resp = await self.crawl(
            url=url,
            proxy=proxy,
            context_key=context_key,
            clear_cookies_on_reuse=clear_cookies_on_reuse,
            investigate={
                "goal": goal,
                "checks": checks or [],
                "extract": extract,
                "form_inputs": form_inputs or {},
                "max_steps": max_steps,
                "parallel_branches": parallel_branches,
                "hybrid_deterministic_first": hybrid_deterministic_first,
                "enable_backtracking": enable_backtracking,
                "multimodal_fallback": multimodal_fallback,
                "capture_xhr_json": capture_xhr_json,
                "allow_private_network": allow_private_network,
                "max_input_tokens": max_input_tokens,
                "max_wall_time_ms": max_wall_time_ms,
                "provider": provider,
                "model": model,
            },
        )
        if not resp.meta.get("ok"):
            raise RuntimeError(resp.meta.get("error") or "Anthobrowse investigation failed")
        return resp.meta.get("investigation") or resp.meta

    async def close(self) -> None:
        self._reader_task.cancel()
        self._writer.close()
        await self._writer.wait_closed()
