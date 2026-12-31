# syntax=docker/dockerfile:1

# Build stage
FROM rust:1.101.0-alpine3.25 AS builder

# Install build dependencies
RUN apk add --no-cache musl-dev openssl-dev openssl-libs-static
ENV OPENSSL_STATIC=1

WORKDIR /build

# Copy manifests and build dependencies first to maximize layer caching
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && \
    echo 'fn main() {}' > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src target/release/webcal-combiner target/release/deps/webcal_combiner* \
        target/release/.fingerprint/webcal-combiner-* target/release/incremental

# Copy source code and build the final binary
COPY src ./src
RUN cargo build --release --locked

# Runtime stage
FROM alpine:3.25.1

# Install runtime dependencies and create a non-root user
RUN apk add --no-cache ca-certificates && \
    addgroup -S app && \
    adduser -S -G app app

WORKDIR /app

# Copy the binary from builder
COPY --from=builder --chown=app:app /build/target/release/webcal-combiner /app/webcal-combiner

# Expose port
EXPOSE 5000

USER app

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:5000/ || exit 1

# Run the application
CMD ["/app/webcal-combiner"]
