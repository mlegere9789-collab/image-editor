# Build context is lidar-engine/ (see docker-compose.yml)
FROM rust:1-bookworm AS build
# Optional: *.crt files placed in deploy/extra-ca/ are trusted during the build (corporate TLS-inspecting proxies)
COPY deploy/extra-ca/ /usr/local/share/ca-certificates/extra/
RUN update-ca-certificates
RUN rustup target add wasm32-unknown-unknown
WORKDIR /src
COPY . .
RUN cargo build --release && ./build-wasm.sh

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tini msmtp \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home /nonexistent --shell /usr/sbin/nologin lidar \
    && mkdir /data && chown lidar /data
COPY --from=build /src/target/release/lidar /usr/local/bin/lidar
COPY --from=build /src/web /app/web
COPY deploy/entrypoint.sh /app/entrypoint.sh
USER lidar
ENV LIDAR_DATA=/data
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080 && printf "GET /api/config HTTP/1.0\r\n\r\n" >&3 && grep -q "200 OK" <&3'
ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
