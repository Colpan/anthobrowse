# Contributing to Anthobrowse

Contributions are welcome!

## Development Setup
1. Install Rust (`rustup`, stable toolchain).
2. Download the standalone `chrome-headless-shell` binary locally (kept out of git via `.gitignore`):
   - **Linux / macOS:** `./scripts/install-shell.sh`
   - **Windows PowerShell:** `.\scripts\install-shell.ps1`
3. Run unit tests and formatting checks:
   ```bash
   cargo fmt --all -- --check
   cargo clippy --all-targets -- -D warnings
   cargo test --lib
   ```
4. Run the local end-to-end verification suite (self-contained loopback test server + local mock proxies—hits zero external URLs):
   ```bash
   cargo run --release --example verify
   ```

## Pull Request Guidelines
- Never commit browser binaries (`/bin/`), crawl outputs (`/results/`, `/screenshots/`), private target URLs, or proxy credentials.
- Keep `verify` passing with zero warnings.
