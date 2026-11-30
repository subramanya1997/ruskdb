# Builds the `ruskdb` server for linux/amd64 (what Cloudflare Containers
# runs). The build stage runs on the host's own architecture and
# cross-compiles, so building on an ARM laptop does not go through emulation.
FROM --platform=$BUILDPLATFORM rust:1.91-slim AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc-x86-64-linux-gnu libc6-dev-amd64-cross \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-gnu
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ruskdb-server --target x86_64-unknown-linux-gnu \
 && cp target/x86_64-unknown-linux-gnu/release/ruskdb /ruskdb

# glibc and CA certificates, nothing else.
FROM --platform=linux/amd64 gcr.io/distroless/cc-debian13
COPY --from=build /ruskdb /usr/local/bin/ruskdb
ENV RUSKDB_LISTEN=0.0.0.0:8080 RUSKDB_LOG_FORMAT=json RUSKDB_SCRATCH_DIR=/tmp/ruskdb
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/ruskdb", "serve"]
