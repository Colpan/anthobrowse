# syntax=docker/dockerfile:1.7

# --- Stage 1: Build Anthobrowse release binary ---
FROM rust:1-bookworm AS builder

ARG TARGETARCH
ARG CARGO_FEATURES=decision,tls-impersonate

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    cmake \
    clang \
    libclang-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY examples ./examples

RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-reg-${TARGETARCH} \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git-${TARGETARCH} \
    --mount=type=cache,target=/src/target,id=cargo-target-${TARGETARCH} \
    if [ -n "$CARGO_FEATURES" ]; then \
        cargo build --release --bin anthobrowse --features "$CARGO_FEATURES"; \
    else \
        cargo build --release --bin anthobrowse; \
    fi \
    && cp /src/target/release/anthobrowse /usr/local/bin/anthobrowse \
    && strip /usr/local/bin/anthobrowse

# --- Stage 2: Minimal runtime with chrome-headless-shell ---
FROM debian:bookworm-slim AS runtime

ARG TARGETARCH
# Pin a reproducible Chrome for Testing version (supports both linux64 & linux-arm64).
# Override with `--build-arg CHROME_VERSION=<ver>` or `--build-arg CHROME_VERSION=latest`.
ARG CHROME_VERSION=159.0.8154.112

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    unzip \
    tini \
    libssl3 \
    libnss3 \
    libnspr4 \
    libatk1.0-0 \
    libatk-bridge2.0-0 \
    libcups2 \
    libdrm2 \
    libdbus-1-3 \
    libxkbcommon0 \
    libatspi2.0-0 \
    libxcomposite1 \
    libxdamage1 \
    libxfixes3 \
    libxrandr2 \
    libgbm1 \
    libasound2 \
    libpango-1.0-0 \
    libcairo2 \
    fonts-liberation \
    fonts-noto-color-emoji \
    && case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
         amd64) CHS_PLATFORM="linux64" ;; \
         arm64) CHS_PLATFORM="linux-arm64" ;; \
         *) echo "Unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && if [ "$CHROME_VERSION" = "latest" ] || [ -z "$CHROME_VERSION" ]; then \
         JSON="$(curl -fsSL https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json)"; \
         URL="$(printf '%s' "$JSON" | grep -o "https://[^\"]*chrome-headless-shell-${CHS_PLATFORM}\\.zip" | head -n 1)"; \
       else \
         URL="https://storage.googleapis.com/chrome-for-testing-public/${CHROME_VERSION}/${CHS_PLATFORM}/chrome-headless-shell-${CHS_PLATFORM}.zip"; \
       fi \
    && mkdir -p /opt/anthobrowse \
    && curl -fL "$URL" -o /tmp/chs.zip \
    && unzip -qo /tmp/chs.zip -d /opt/anthobrowse \
    && rm -f /tmp/chs.zip \
    && ln -s "/opt/anthobrowse/chrome-headless-shell-${CHS_PLATFORM}/chrome-headless-shell" /opt/anthobrowse/chrome-headless-shell \
    && chmod +x /opt/anthobrowse/chrome-headless-shell \
    && /opt/anthobrowse/chrome-headless-shell --version \
    && apt-get purge -y --auto-remove curl unzip \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/anthobrowse /usr/local/bin/anthobrowse

RUN groupadd --gid 10001 anthobrowse \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin anthobrowse \
    && mkdir -p /data /tmp \
    && chmod 1777 /tmp \
    && chown -R anthobrowse:anthobrowse /data /opt/anthobrowse

# Declare /tmp as a volume so platforms like AWS Fargate preserve its 1777 permissions
# instead of mounting a root-only volume where non-root Chrome cannot write profiles.
VOLUME ["/tmp"]

ENV CHROME_HEADLESS_SHELL=/opt/anthobrowse/chrome-headless-shell \
    CHROME_DISABLE_DEV_SHM_USAGE=1 \
    RUST_BACKTRACE=1

USER anthobrowse
WORKDIR /data

EXPOSE 9876 9877

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/9876' || exit 1

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/anthobrowse"]
CMD ["serve", "--tcp", "0.0.0.0:9876", "--metrics-http", "0.0.0.0:9877"]
