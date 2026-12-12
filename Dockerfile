# SPDX-FileCopyrightText: 2026 Slavi Pantaleev
#
# SPDX-License-Identifier: Apache-2.0
#
# Builds a fully static musl `artidezi` binary (libgit2 and OpenSSL vendored), so the very same
# file runs in this image and on any Linux worker VM. The runtime
# image adds only ca-certificates and the git binary the orchestrator uses for bundles.

FROM docker.io/rust:1.100.1-alpine3.24@sha256:58c0847f0a3b39cdc40cfa54ee50ae7e28a0ca255a61dc4879229c8c2da7ab72 AS build
RUN apk add --no-cache musl-dev build-base cmake perl pkgconfig linux-headers git
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
COPY crates/ ./crates/
COPY assets/branding/artidezi-bot.svg ./assets/branding/
ARG ARTIDEZI_VERSION=dev
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin artidezi \
 && strip target/release/artidezi \
 && readelf --program-headers --dynamic target/release/artidezi > /tmp/artidezi-elf \
 && ! grep -Eq 'INTERP|\(NEEDED\)' /tmp/artidezi-elf \
 && target/release/artidezi --version \
 && cp target/release/artidezi /usr/local/bin/artidezi

FROM docker.io/ubuntu:26.04@sha256:6a06111c3b0a8600feadb270aec771dc239bf407b25625f93f44ab00e11f4d3c AS runtime
LABEL org.opencontainers.image.source="https://github.com/devture/artidezi" \
      org.opencontainers.image.licenses="Apache-2.0"
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd -g 2003 artidezi \
 && useradd -m -u 2003 -g artidezi -d /var/lib/artidezi -s /usr/sbin/nologin artidezi
COPY --from=build /usr/local/bin/artidezi /usr/local/bin/artidezi
COPY LICENSES/Apache-2.0.txt /LICENSE.txt
USER artidezi
WORKDIR /var/lib/artidezi
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/artidezi"]
CMD ["serve", "--config", "/etc/artidezi/artidezi.yaml", "--secrets-dir", "/etc/artidezi/secrets", "--listen", "0.0.0.0:8080"]

# The local scripted worker uses Python, and never receives model credentials or a Docker socket.
# Pi and Claude Code (its native binary, without the npm wrapper's postinstall) serve the opt-in
# real-model local modes.
FROM runtime AS development
USER root
COPY --from=docker.io/node:26.15.0-trixie-slim@sha256:d1bc497dd8ceb2b022365a924f667bca16d1cfe64079911ede70f426a8346818 /usr/local/ /usr/local/
RUN apt-get update \
 && apt-get install -y --no-install-recommends libatomic1 python3 wget \
 && rm -rf /var/lib/apt/lists/* \
 && npm install --global --ignore-scripts @earendil-works/pi-coding-agent@1.10.0 \
 && claude_arch="$(dpkg --print-architecture | sed 's/amd64/x64/')" \
 && npm install --global --ignore-scripts "@anthropic-ai/claude-code-linux-${claude_arch}@2.1.346" \
 && ln -s "/usr/local/lib/node_modules/@anthropic-ai/claude-code-linux-${claude_arch}/claude" /usr/local/bin/claude \
 && claude --version
USER artidezi

# Keep the default build as the minimal production image.
FROM runtime AS final
