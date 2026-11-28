# Builder and runtime must use the same Debian release so their glibc versions match.
FROM rust:1-trixie AS builder

WORKDIR /usr/src/app
COPY . .
# Cache the crate registry, git checkouts and build artifacts between builds
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/usr/src/app/target \
    cargo build --release && mv ./target/release/cransubs ./cransubs

# Runtime image
FROM debian:trixie-slim

# HTTPS (rustls) verifies certificates against the system CA store.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Run as "app" user
RUN useradd -ms /bin/bash app

USER app
WORKDIR /app

COPY --from=builder /usr/src/app/cransubs /app/cransubs

CMD ["./cransubs"]
