# syntax=docker/dockerfile:1
FROM rust:1-trixie AS build
WORKDIR /src
COPY . .
# Cache mounts keep the crate registry and build artifacts between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/aot /aot

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --user-group --no-create-home aot \
    && mkdir /data && chown aot:aot /data
WORKDIR /app
COPY --from=build /aot /usr/local/bin/aot
COPY static static
USER aot
ENV AOT_LISTEN=0.0.0.0:7878 \
    AOT_DATA_DIR=/data \
    AOT_STATIC_DIR=/app/static
EXPOSE 7878
ENTRYPOINT ["aot"]
CMD ["serve"]
