# syntax=docker/dockerfile:1
# Open Playout as a Liivo/OSC block (ADR 0001 section 10): single image, non-root, no secrets baked in.
# Debian trixie ships GStreamer 1.26; the code only needs >= 1.20 (gstreamer-mpegts v1_20) and was
# developed against 1.28, so newer plugin sets are compatible.

FROM rust:1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
      libsrt-openssl-dev libnice-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
# tests/whep-client is a workspace-external helper and is not needed for the image.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p playout-server \
    && install -D target/release/playout-server /out/playout-server

FROM debian:trixie-slim AS runtime
# base: opusenc/audio*; good: rtp*; bad: mpegtsmux, srtsink, webrtcbin, dtls/srtp; ugly: x264enc;
# libav: avenc_aac; nice: libnice ICE for webrtcbin; curl: HEALTHCHECK + playlist fetch.
RUN apt-get update && apt-get install -y --no-install-recommends \
      gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
      gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-nice gstreamer1.0-tools \
      libsrt1.5-openssl ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home --home-dir /home/playout --shell /usr/sbin/nologin playout
COPY --from=build /out/playout-server /usr/local/bin/playout-server
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh

# Safe defaults only; every setting is overridable. No secret has a default.
ENV HTTP_PORT=8080 \
    CONTROL_ADDR=0.0.0.0 \
    HOME=/home/playout \
    GST_REGISTRY=/tmp/gstreamer-registry.bin \
    RUST_LOG=info

USER 10001:10001
# One HTTP port (control API, WHEP, viewer, /health, /ready, /version, /openapi.json). No UDP is published:
# SRT is caller mode (outbound), WebRTC media is relayed over TCP/TLS TURN.
EXPOSE 8080
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:${HTTP_PORT}/ready" >/dev/null || exit 1
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
