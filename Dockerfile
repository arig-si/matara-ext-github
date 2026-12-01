# syntax=docker/dockerfile:1
FROM rust:1.100.0-slim-trixie AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=matara-ext-github-target-${TARGETARCH},target=/src/target,sharing=locked \
    cargo build --locked --release \
 && install -m 0755 target/release/matara-ext-github /

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && install -d -m 0700 -o 10001 -g 10001 /data
COPY --from=build /matara-ext-github /usr/local/bin/
COPY --chmod=0755 station/github-station-login /usr/local/bin/github-station-login
COPY LICENSE NOTICE /usr/share/doc/matara-ext-github/
USER 10001:10001
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/matara-ext-github"]
