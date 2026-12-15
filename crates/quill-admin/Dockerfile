# Build from the repository root:
#   docker build -f crates/quill-admin/Dockerfile -t quill-admin .
FROM lukemathwalker/cargo-chef:latest-rust-1 AS chef
WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends xz-utils \
    && rm -rf /var/lib/apt/lists/*
# quill-admin builds on quill-server's library, which needs the TigerBeetle
# client. It is built from source in a layer of its own (see the script).
COPY scripts/vendor-tigerbeetle.sh scripts/
RUN ./scripts/vendor-tigerbeetle.sh

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
# Dependencies only: cached until a manifest changes.
RUN cargo chef cook --release --recipe-path recipe.json -p quill-admin
COPY . .
RUN cargo build --release -p quill-admin

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/quill-admin /quill-admin
# Inside the container it must listen on all interfaces to be reachable at all.
# It has no login of its own: publish the port only to an authenticating proxy.
ENV QUILL_ADMIN_LISTEN_ADDR=0.0.0.0:8081
EXPOSE 8081
ENTRYPOINT ["/quill-admin"]
