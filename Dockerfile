# zaun-bridge from source. Releases publish ready-made images (ghcr.io/zaunchat/zaun-bridge);
# this is for building your own:
#   docker build -t zaun-bridge .
#   docker run -d --name zaun-bridge -v "$PWD/data:/data" --env-file .env zaun-bridge
# /data holds zaun-bridge.toml, the message map and zaun-client's store.
FROM rust:1.100.1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p zaun-bridge

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* && useradd --system --uid 10001 --home /data bridge
COPY --from=build /src/target/release/zaun-bridge /usr/local/bin/zaun-bridge
USER bridge
WORKDIR /data
VOLUME /data
ENV ZAUN_BRIDGE_CONFIG=/data/zaun-bridge.toml
ENTRYPOINT ["tini", "--", "zaun-bridge"]
CMD ["run"]
