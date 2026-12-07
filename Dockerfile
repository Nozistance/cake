FROM rust:1-alpine AS build

WORKDIR /app

RUN apk add --no-cache musl-dev cmake make perl

# Dependencies get their own layer: it is rebuilt only when Cargo.toml/Cargo.lock
# change, and cache-to=type=gha carries it between CI runs. A target cache mount
# would not be exported there, so target/ has to live in the layer.
COPY Cargo.toml Cargo.lock ./
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    mkdir src && echo 'fn main() {}' > src/main.rs \
 && { cargo build --release --locked 2>/tmp/deps.log || { cat /tmp/deps.log; exit 1; }; } \
 && rm -rf src

COPY src src
# COPY keeps older mtimes than the dummy build, so cargo would call the crate
# fresh and ship the dummy binary. Touch the sources to force the real build;
# dependencies stay compiled in the layer above.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    find src -type f -exec touch {} + \
 && cargo build --release --locked \
 && grep -aq "BOT_TOKEN is not set" target/release/cake \
 && cp target/release/cake /cake

FROM alpine:3

LABEL org.opencontainers.image.source=https://github.com/Nozistance/cake

WORKDIR /app

ARG YTDLP_VERSION=2026.8.19
ARG SPOTDL_VERSION=4.6.0

RUN apk add --no-cache python3 py3-pip ffmpeg ca-certificates nodejs \
 && python3 -m venv /opt/venv \
 && /opt/venv/bin/pip install --no-cache-dir --upgrade \
      "yt-dlp[default,curl-cffi]==${YTDLP_VERSION}" yt-dlp-ejs bgutil-ytdlp-pot-provider \
 && /opt/venv/bin/python3 -c "import yt_dlp, curl_cffi; print('yt-dlp', yt_dlp.version.__version__, 'curl_cffi', curl_cffi.__version__)" \
 && python3 -m venv /opt/spotdl \
 && /opt/spotdl/bin/pip install --no-cache-dir "spotdl==${SPOTDL_VERSION}" yt-dlp-ejs bgutil-ytdlp-pot-provider \
 && /opt/spotdl/bin/spotdl --version \
 && node -e "if (+process.versions.node.split('.')[0] < 22) throw 'node >= 22 required'" \
 && node --version

COPY --from=build /cake /app/cake
COPY python/ytdlp.py /app/ytdlp.py
COPY --chmod=755 python/spotdl_no_views.py /app/spotdl_no_views.py

ENV LANG=C.UTF-8 \
    LC_ALL=C.UTF-8 \
    PYTHONUTF8=1 \
    FILE_DIR=/assets \
    REMOTE_FILE_DIR=/assets \
    LOCAL_FILES=true \
    PYTHON_BIN=/opt/venv/bin/python3 \
    YTDLP_SCRIPT=/app/ytdlp.py \
    SPOTDL_BIN=/app/spotdl_no_views.py \
    PORT=8080

VOLUME ["/assets"]

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD nc -z 127.0.0.1 8080 || exit 1

CMD ["/app/cake"]
