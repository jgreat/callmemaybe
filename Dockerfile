# syntax=docker/dockerfile:1
FROM rust:1.91-bookworm AS build
WORKDIR /src

# Cache dependency builds separately from app code.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/callmemaybe /usr/local/bin/callmemaybe
ENV CALLMEMAYBE_CONFIG=/etc/callmemaybe/config.yaml
EXPOSE 8080
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/callmemaybe"]
