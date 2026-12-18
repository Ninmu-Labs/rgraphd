FROM rust:1.99-trixie AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p rgraphd --bin rgraphd

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --uid 10001 --no-create-home rgraphd && \
    install -d -o rgraphd -g rgraphd /cache /repos
COPY --from=build /build/target/release/rgraphd /usr/local/bin/rgraphd
USER 10001
ENV RGRAPHD_REPOS_ROOT=/repos RGRAPHD_CACHE_DIR=/cache RGRAPHD_LISTEN=0.0.0.0:4200
EXPOSE 4200
HEALTHCHECK CMD curl --fail --silent http://127.0.0.1:4200/healthz || exit 1
ENTRYPOINT ["/usr/local/bin/rgraphd"]
CMD ["serve-bare"]
