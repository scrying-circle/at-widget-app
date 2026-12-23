FROM rust:1-slim-bookworm AS build
WORKDIR /src
# Build dependencies first so code changes don't rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src src
RUN touch src/main.rs && cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/at-board-server /usr/local/bin/at-board-server
# The GTFS zip is cached here; without a volume it is re-downloaded (from the public site, no key) on restart.
ENV DATA_DIR=/tmp/at-board \
    TOKIO_WORKER_THREADS=2 \
    MALLOC_ARENA_MAX=2
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/at-board-server"]
