# Build from the repository root:
#   docker build -f crates/quill-server/Dockerfile -t quill-server .
FROM lukemathwalker/cargo-chef:latest-rust-1 AS chef
WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends xz-utils \
    && rm -rf /var/lib/apt/lists/*
# The TigerBeetle client is built from source (see the script) in a layer of
# its own, so it is rebuilt only when the script or the pinned tag changes.
COPY scripts/vendor-tigerbeetle.sh scripts/
RUN ./scripts/vendor-tigerbeetle.sh

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
# Dependencies only: cached until a manifest changes.
RUN cargo chef cook --release --recipe-path recipe.json -p quill-server
COPY . .
RUN cargo build --release -p quill-server

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/quill-server /quill-server
EXPOSE 8080
ENTRYPOINT ["/quill-server"]
