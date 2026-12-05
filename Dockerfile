# syntax=docker/dockerfile:1

# ---- frontend build -------------------------------------------------------
FROM node:22-bookworm-slim AS frontend
WORKDIR /app/web
COPY web/package.json web/package-lock.json ./
# scripts/ must land before `npm ci`: its `prepare` script (which fetches the
# Excalidraw font assets) runs as part of `npm ci` itself and needs
# copy-excalidraw-assets.mjs on disk already. Everything else in web/ is
# copied after, so this layer still caches on package.json/package-lock.json
# alone for ordinary dependency-only reinstalls.
COPY web/scripts/ ./scripts/
RUN npm ci
COPY web/ ./
RUN npm run build

# ---- backend build ---------------------------------------------------------
FROM rust:bookworm AS backend
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake \
    libssl-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
# The server embeds docs/stats.md + docs/api_stats.md via include_str! (served
# by GET /api/stats/docs), so the docs tree is a build input, not just prose.
COPY docs/ docs/
RUN cargo build --release -p server

# ---- runtime -----------------------------------------------------------
FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 --shell /usr/sbin/nologin rustnote

WORKDIR /app
COPY --from=backend /app/target/release/server /app/server
COPY --from=frontend /app/web/build /app/static
# `AppState.kanban_config` is read at runtime from `RUSTNOTE_KANBAN_CONFIG_PATH`
# (default "./config/kanban.yaml", i.e. /app/config/kanban.yaml given WORKDIR
# /app) — unlike docs/ (embedded via include_str! at compile time, copied into
# the *backend* build stage above), this is a runtime file and must exist in
# the final image too. A missing file degrades silently to zero swimlanes
# (never fails boot), so forgetting this line doesn't crash the server, it
# just makes every kanban board render with no columns.
COPY config/ /app/config/

# Git sha baked in by CI (docker-publish passes --build-arg GIT_SHA=${github.sha});
# surfaced at GET /api/version and in the Settings footer. Defaults to "dev".
ARG GIT_SHA=dev

# Default data locations inside the container. `RUSTNOTE_NOTES_REPO_PATH`
# should be bind-mounted to the real vault; `RUSTNOTE_SQLITE_PATH`'s parent
# dir should be a persistent volume so sessions/ACL/shares survive restarts.
ENV RUSTNOTE_NOTES_REPO_PATH=/data/notes \
    RUSTNOTE_SQLITE_PATH=/data/db/rust_note.db \
    RUSTNOTE_STATIC_DIR=/app/static \
    RUSTNOTE_BIND_ADDR=0.0.0.0:8080 \
    RUSTNOTE_BUILD_SHA=${GIT_SHA}

RUN mkdir -p /data/notes /data/db && chown -R rustnote:rustnote /data /app
USER rustnote

EXPOSE 8080
ENTRYPOINT ["/app/server"]
