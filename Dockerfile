# xreal-youtube: headless YouTube service for the XREAL glasses (no UI, no Android).
FROM rust:1-slim-bookworm AS build
WORKDIR /src
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends pkg-config clang && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release && strip target/release/xreal-youtube

FROM debian:bookworm-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends ca-certificates tzdata && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/xreal-youtube /usr/local/bin/xreal-youtube
ENV PORT=27200 STREAMTUBE_DATA_DIR=/data
VOLUME /data
EXPOSE 27200
CMD ["xreal-youtube"]
