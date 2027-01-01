# syntax=docker/dockerfile:1

# Build stage
FROM rust:1.101.0-alpine3.25 AS builder

# Install build dependencies
RUN apk add --no-cache musl-dev openssl-dev openssl-libs-static
ENV OPENSSL_STATIC=1

WORKDIR /build

# Copy manifests and source code, using BuildKit cache mounts for Cargo
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry/cache \
    --mount=type=cache,target=/usr/local/cargo/registry/index \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked && \
    cp target/release/webcal-combiner /usr/local/bin/webcal-combiner

# Runtime stage
FROM alpine:3.25.1

# Install runtime dependencies and create a non-root user
RUN apk add --no-cache ca-certificates && \
    addgroup -S app && \
    adduser -S -G app app

WORKDIR /app

# Copy the binary from builder
COPY --from=builder --chown=app:app /usr/local/bin/webcal-combiner /app/webcal-combiner

# Expose port
EXPOSE 5000

USER app

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:5000/ || exit 1

# Run the application
CMD ["/app/webcal-combiner"]
