# Security Policy

## Reporting a Vulnerability
If you discover a security issue (for example, proxy credential leakage, DNS/WebRTC leak around per-session proxies, or CDP isolation bypass), please **do not** open a public GitHub issue with exploit details. Instead, use GitHub's **Private Vulnerability Reporting** feature on the repository's Security tab.

## Scope Notes
- `anthobrowse` runs `chrome-headless-shell` with Chromium's sandbox enabled by default. Only set `CHROME_NO_SANDBOX=1` inside hardened containers where user namespaces are unavailable.
- Never commit upstream proxy credentials or target URL lists to version control.
