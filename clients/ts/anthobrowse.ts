/**
 * Zero-dependency TypeScript / Node.js 18+ client for Anthobrowse's HTTP API
 * (`anthobrowse serve --metrics-http 127.0.0.1:9877`).
 *
 * Works in Node 18+, Deno, Bun, and Cloudflare/Edge runtimes with native `fetch`.
 */

export interface CrawlRequest {
  url: string;
  selectors?: string[];
  ready_js?: string;
  ready_selector?: string;
  extract_js?: string;
  extract_visible?: Record<string, unknown>;
  extract_html?: Record<string, unknown>;
  extract_structured?: boolean;
  probe_actions?: Record<string, unknown>;
  investigate?: {
    goal?: string;
    checks?: Record<string, unknown>[];
    extract?: Record<string, unknown>;
    form_inputs?: Record<string, string>;
    max_steps?: number;
    parallel_branches?: number;
    hybrid_deterministic_first?: boolean;
    provider?: string;
    model?: string;
  };
  force_dynamic?: Record<string, unknown>;
  bandwidth_saver?: boolean;
  http_first?: boolean;
  http_profile?:
    | "auto"
    | "random"
    | "chrome"
    | "edge"
    | "firefox"
    | "safari"
    | "chrome_149_win"
    | "chrome_149_mac"
    | "chrome_149_linux"
    | "chrome_146_win"
    | "chrome_142_win"
    | "edge_148_win"
    | "edge_148_mac"
    | "firefox_151_win"
    | "firefox_151_mac"
    | "firefox_151_linux"
    | "firefox_146_win"
    | "safari_26_4_mac"
    | "safari_18_5_mac"
    | "safari_ios_26_2"
    | "opera_131_win"
    | (string & {});
  decision_escalate?: boolean;
  escalation_goal?: string;
  escalation_threshold?: number;
  timezone?: string;
  if_none_match?: string;
  if_modified_since?: string;
  previous_content_hash?: string;
  dom_settle_ms?: number;
  navigation_timeout_ms?: number;
  ready_timeout_ms?: number;
  proxy?: string;
  fallback_proxy?: string;
  context_key?: string;
  profile?: string;
  locale?: string;
  fingerprint_noise?: boolean;
  extract_markdown?: boolean;
  engine?: "chrome" | "firefox";
  export_session?: boolean;
  extra_headers?: Record<string, string>;
  cookies?: SessionCookie[];
  steps?: Record<string, unknown>[];
  screenshot?: {
    full_page?: boolean;
    strip_overlays?: boolean;
    format?: string;
    output_width?: number;
  };
}

export interface SessionCookie {
  name: string;
  value: string;
  domain?: string;
  path?: string;
  secure?: boolean;
  http_only?: boolean;
  same_site?: string;
  expires?: number;
}

export interface SessionHandoff {
  cookies: SessionCookie[];
  cookie_header: string;
  user_agent: string;
  extra_headers?: Record<string, string>;
}

export interface CrawlResponse {
  ok: boolean;
  error?: string;
  title?: string;
  html?: string;
  visible_html?: string;
  visible_page?: Record<string, unknown>;
  markdown?: string;
  structured_data?: Record<string, unknown>;
  not_modified?: boolean;
  content_hash?: string;
  etag?: string;
  last_modified?: string;
  session_state?: SessionHandoff;
  screenshot_base64?: string;
  telemetry?: Record<string, unknown>;
  [key: string]: unknown;
}

export class AnthobrowseClient {
  private readonly baseUrl: string;

  constructor(baseUrl = "http://127.0.0.1:9877") {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
  }

  async healthz(): Promise<{ ok: boolean; healthy_workers: number; total_workers: number; active_sessions: number }> {
    const res = await fetch(`${this.baseUrl}/healthz`);
    return (await res.json()) as {
      ok: boolean;
      healthy_workers: number;
      total_workers: number;
      active_sessions: number;
    };
  }

  async metricsJson(): Promise<Record<string, unknown>> {
    const res = await fetch(`${this.baseUrl}/metrics.json`);
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return (await res.json()) as Record<string, unknown>;
  }

  async crawl(request: CrawlRequest, signal?: AbortSignal): Promise<CrawlResponse> {
    const res = await fetch(`${this.baseUrl}/crawl`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(request),
      signal,
    });
    if (!res.ok) {
      throw new Error(`Anthobrowse HTTP ${res.status}: ${await res.text()}`);
    }
    return (await res.json()) as CrawlResponse;
  }

  async crawlBatch(
    requests: CrawlRequest[],
    concurrency = 8,
    signal?: AbortSignal,
  ): Promise<CrawlResponse[]> {
    const res = await fetch(`${this.baseUrl}/crawl/batch`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ requests, concurrency }),
      signal,
    });
    if (!res.ok) {
      throw new Error(`Anthobrowse HTTP ${res.status}: ${await res.text()}`);
    }
    return (await res.json()) as CrawlResponse[];
  }
}
