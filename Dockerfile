# syntax=docker/dockerfile:1.7
FROM rust:1.88-bookworm AS builder
ARG VCS_REF=unknown
ENV QB_MANAGER_GIT_COMMIT=$VCS_REF
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY build.rs ./
COPY config.example.yaml ./
COPY src ./src
COPY benches ./benches
COPY scripts/qb-wrapper.sh ./scripts/qb-wrapper.sh
RUN cargo build --locked --release

FROM debian:bookworm-slim
ARG VERSION=dev
ARG VCS_REF=unknown
LABEL org.opencontainers.image.title="qb-manager" \
      org.opencontainers.image.description="Safety-first qBittorrent archive manager" \
      org.opencontainers.image.source="https://github.com/ZST258/qb-manager" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.revision="$VCS_REF" \
      org.opencontainers.image.licenses="MIT"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg rclone \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 qb-manager \
    && useradd --uid 10001 --gid qb-manager --no-create-home --home-dir /nonexistent qb-manager \
    && mkdir -p /etc/qb-manager /var/lib/qb-manager \
    && chown qb-manager:qb-manager /var/lib/qb-manager
COPY --from=builder /src/target/release/qb-manager /usr/local/bin/qb-manager
COPY config.example.yaml /usr/share/qb-manager/config.example.yaml
COPY libraries.example.yaml /usr/share/qb-manager/libraries.example.yaml
COPY scripts/on-finished.sh /usr/share/qb-manager/on-finished.sh
COPY LICENSE /usr/share/licenses/qb-manager/LICENSE
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/qb-manager"]
CMD ["--config", "/etc/qb-manager/config.yaml", "run"]
