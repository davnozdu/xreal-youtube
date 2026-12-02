# xreal-youtube: headless YouTube service for the XREAL glasses (no UI, no Android).
FROM rust:1-slim-trixie AS build
WORKDIR /src
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends pkg-config clang && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release && strip target/release/xreal-youtube

FROM debian:trixie-slim
# ffmpeg + the Intel media driver: videos YouTube offers only as VP9 are converted to
# H.264 on the NAS iGPU (VAAPI); /dev/dri is passed in by docker-compose.yml
RUN sed -i 's/^Components: main$/Components: main contrib non-free non-free-firmware/' /etc/apt/sources.list.d/debian.sources \
 && apt-get update -qq && apt-get install -y -qq --no-install-recommends ca-certificates tzdata \
      ffmpeg intel-media-va-driver-non-free libva-drm2 vainfo \
      python3 python3-pip nodejs \
 && pip3 install --no-cache-dir --break-system-packages "yt-dlp[default]" \
 && rm -rf /var/lib/apt/lists/*
ENV LIBVA_DRIVER_NAME=iHD
COPY --from=build /src/target/release/xreal-youtube /usr/local/bin/xreal-youtube
ENV PORT=27200 STREAMTUBE_DATA_DIR=/data
VOLUME /data
EXPOSE 27200
CMD ["xreal-youtube"]
