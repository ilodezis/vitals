# ── Stage 1: build the React app ─────────────────────────────────────────────
# Vite writes to ../web/static/app (see frontend/vite.config.ts), so the layout
# mirrors the repo: /build/frontend in, /build/web/static/app out.
FROM node:26-alpine@sha256:40cd011b55415bc894e45b02fdd5a5dfde056921b7d23a64c74f80497af48797 AS frontend

WORKDIR /build/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY frontend/ ./
RUN npm run build

# ── Stage 2: build the Rust backend ──────────────────────────────────────────
# One pure-Rust binary serves HTTP + MCP + scheduler + CLI/migrations.
FROM rust:1.99-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS backend

WORKDIR /build
COPY rust/ ./rust/
# Server-rendered pages are embedded at compile time via include_str! from
# ../../../web/templates relative to rust/vitals-web/src/templates.rs.
COPY web/templates/ ./web/templates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/rust/target \
    cargo build --locked --release --manifest-path rust/Cargo.toml -p vitals-app --bin vitals \
    && cp /build/rust/target/release/vitals /usr/local/bin/vitals

# ── Stage 3: runtime ─────────────────────────────────────────────────────────
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

# Runtime runs as an unprivileged user. Match the host's owner of the bind
# mounts (./web/static/uploads, ./.env) by building with
# --build-arg APP_UID=$(id -u) --build-arg APP_GID=$(id -g) if they differ from
# 1000:1000 (compose passes VITALS_APP_UID/VITALS_APP_GID).
ARG APP_UID=1000
ARG APP_GID=1000

# Sync timezone to UTC by default; override TZ in compose/.env as needed.
# ca-certificates for outbound TLS (Garmin/Hevy/OpenRouter/Telegram);
# poppler-utils provides pdftoppm, which rasterises uploaded lab/body-scan PDFs
# into PNG pages for vision extraction.
ENV TZ=UTC
RUN apt-get update \
    && apt-get install -y --no-install-recommends tzdata ca-certificates poppler-utils passwd zstd age bash \
    && ln -sf /usr/share/zoneinfo/UTC /etc/localtime \
    && echo "UTC" > /etc/timezone \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid "$APP_GID" vitals \
    && useradd --uid "$APP_UID" --gid "$APP_GID" --no-create-home --shell /usr/sbin/nologin vitals

WORKDIR /app

COPY --from=backend /usr/local/bin/vitals /usr/local/bin/vitals
# Static site furniture (CSS/JS/icons/fonts) and the built SPA. Server-rendered
# templates are embedded in the binary at compile time.
COPY web/static ./web/static
COPY --from=frontend /build/web/static/app ./web/static/app

# Writable locations for the unprivileged user: uploads live under the static
# tree, Garmin tokens in the named volume mountpoint (volume inherits this
# ownership on first creation). /backup_status is mounted read-only.
RUN mkdir -p /app/web/static/uploads /data/garmin_session \
    && chown -R vitals:vitals /app /data/garmin_session

ENV VITALS_WEB_STATIC_DIR=/app/web/static
COPY --chmod=0644 scripts/sqlite-backup.sh /app/sqlite-backup.sh
USER vitals
EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=10s --start-period=120s --retries=3 \
    CMD ["vitals", "healthcheck", "--url", "http://127.0.0.1:8000/health"]

# `vitals serve` applies migrations/seeds, starts the HTTP + MCP server and the
# in-process scheduler. exec form gives PID 1 straight to the binary so SIGTERM
# is handled gracefully.
CMD ["vitals", "serve"]
