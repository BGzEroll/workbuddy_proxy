FROM node:24-bookworm-slim AS web
WORKDIR /source
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY index.html tsconfig*.json vite.config.ts ./
COPY scripts scripts
COPY public public
COPY src src
RUN npm run build

FROM rust:1.100-trixie AS build
WORKDIR /source
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY src-tauri src-tauri
COPY vendor vendor
COPY vendor-patched vendor-patched
COPY scripts/codebuddy-cli-helper.cjs scripts/codebuddy-cli-helper.cjs
COPY --from=web /source/dist dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/source/target \
    find crates dist scripts vendor vendor-patched -type f -exec touch {} + \
    && cargo build --locked --release -p wb-switch-server --bin wb-switch \
    && install -s target/release/wb-switch /usr/local/bin/wb-switch

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 700 -o 10001 -g 10001 /app/data
COPY --from=build /usr/local/bin/wb-switch /usr/local/bin/wb-switch
WORKDIR /app
USER 10001:10001
ENV WB_SERVER_MODE=true WB_BIND_HOST=0.0.0.0 WB_PORT=8080 WB_SWITCH_HOME=/app/data
EXPOSE 8080
HEALTHCHECK --interval=20s --timeout=4s --retries=3 CMD ["wb-switch", "healthcheck"]
ENTRYPOINT ["wb-switch", "serve"]
