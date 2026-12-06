# syntax=docker/dockerfile:1

FROM rust:1.100-trixie AS build

WORKDIR /src

# Cache dependency builds separately from app code.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
# Compiled in with include_str!.
COPY templates ./templates
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /src/target/release/callmemaybe /usr/local/bin/callmemaybe
ENV CALLMEMAYBE_CONFIG=/etc/callmemaybe/config.yaml
EXPOSE 8080
# distroless "nonroot"; numeric so runAsNonRoot can verify it.
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/callmemaybe"]
