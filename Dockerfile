# syntax=docker/dockerfile:1
FROM node:24-bookworm-slim AS web
WORKDIR /build
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

FROM rust:1.96-slim-bookworm AS rust
RUN --mount=type=bind,source=.,target=/source \
    cargo build --manifest-path /source/Cargo.toml --target-dir /build-target --locked --release \
    && cp /build-target/release/parcel /parcel \
    && rm -rf /build-target /usr/local/cargo/registry

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir /data && chown 10001:10001 /data
COPY --chmod=0755 --from=rust /parcel /usr/local/bin/parcel
COPY --chown=10001:10001 --from=web /build/dist /opt/parcel/web
USER 10001:10001
ENV PARCEL_BIND=0.0.0.0:3000 PARCEL_DATA=/data PARCEL_FRONTEND=/opt/parcel/web
EXPOSE 3000
VOLUME ["/data"]
ENTRYPOINT ["parcel"]
CMD ["serve"]
