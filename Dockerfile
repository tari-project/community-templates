# Stage 1: Build the Rust backend
FROM rust:1.95-trixie AS rust-builder
WORKDIR /build

# Copy manifests to cache dependencies
COPY Cargo.toml Cargo.lock ./
COPY server/Cargo.toml server/Cargo.toml

# Build dependencies only (dummy main)
RUN mkdir -p server/src && echo "fn main() {}" > server/src/main.rs \
    && cargo build --release -p ootle-community-templates \
    && rm -f target/release/ootle-community-templates target/release/deps/ootle_community_templates-*

# Copy source and build final binary
COPY server/src/ server/src/
COPY migrations/ migrations/
RUN cargo build --release -p ootle-community-templates

# Stage 2: Build the frontend
FROM node:24-alpine AS web-builder
ENV VITE_BASE_PATH=/community-templates
WORKDIR /build
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ .
RUN npm run build

# Stage 3: Final image
FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 appuser \
    && useradd --system --uid 10001 --gid appuser --home-dir /app --no-create-home --shell /usr/sbin/nologin appuser
WORKDIR /app
RUN mkdir -p /app/data && chown -R appuser:appuser /app
COPY --chown=appuser:appuser --from=rust-builder /build/target/release/ootle-community-templates ./
COPY --chown=appuser:appuser --from=web-builder /build/dist ./static/
COPY --chown=appuser:appuser migrations/ migrations/
USER appuser:appuser
EXPOSE 3000
CMD ["./ootle-community-templates", "--config", "config.toml"]
