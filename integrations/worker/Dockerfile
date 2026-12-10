FROM node:22-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl espeak-ng ffmpeg git openssh-client python3 python3-venv \
    && rm -rf /var/lib/apt/lists/*
RUN python3 -m venv /opt/media \
    && /opt/media/bin/pip install --no-cache-dir 'yt-dlp[default]==2026.11.23' \
    && ln -s /opt/media/bin/yt-dlp /usr/local/bin/yt-dlp \
    && mkdir -p /etc/yt-dlp \
    && echo '--js-runtimes node' > /etc/yt-dlp/config
WORKDIR /workspace
