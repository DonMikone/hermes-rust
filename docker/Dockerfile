# syntax=docker/dockerfile:1
# hermes-rs on debian:trixie-slim, layout compatible with the upstream image.
# The static musl binary comes from the build context, one per Docker
# TARGETARCH: dist/linux_{amd64,arm64,arm,386,riscv64}/hermes-rs
# (linux/arm/v7 uses the armv7 asset).
FROM debian:trixie-slim
LABEL org.opencontainers.image.source=https://github.com/donmikone/hermes-rust \
      org.opencontainers.image.licenses=MIT \
      org.opencontainers.image.description="hermes-rs: Rust port of Nous Research Hermes Agent"
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
       bash git ripgrep docker-cli curl openssh-client tmux ffmpeg tini ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10000 --create-home --shell /bin/bash hermes \
    && mkdir -p /opt/data && chown hermes:hermes /opt/data
COPY --chmod=755 dist/linux_${TARGETARCH}/hermes-rs /usr/local/bin/hermes-rs
ENV HERMES_HOME=/opt/data
VOLUME ["/opt/data"]
USER hermes
WORKDIR /opt/data
ENTRYPOINT ["tini", "--", "hermes-rs"]
CMD ["gateway", "run"]
