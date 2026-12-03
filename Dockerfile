FROM node:24-bookworm-slim AS web
WORKDIR /source
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY index.html tsconfig.json vite.config.ts ./
COPY src src
RUN npm run build

FROM rust:1.100-trixie AS build
WORKDIR /source
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY --from=web /source/dist dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/source/target \
    cargo build --locked --release -p wb-switch-server --bin workbuddy-proxy \
    && install -s target/release/workbuddy-proxy /usr/local/bin/workbuddy-proxy

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 700 -o 10001 -g 10001 /app/data
COPY --from=build /usr/local/bin/workbuddy-proxy /usr/local/bin/workbuddy-proxy
WORKDIR /app
USER 10001:10001
ENV TZ=Asia/Shanghai
EXPOSE 8080
HEALTHCHECK --interval=20s --timeout=4s --retries=3 CMD ["workbuddy-proxy", "healthcheck"]
ENTRYPOINT ["workbuddy-proxy"]
