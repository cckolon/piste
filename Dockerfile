# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY server/ .
# Cache mounts keep the crate registry and build output between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/piste /piste

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /data piste \
    && mkdir /data && chown piste:piste /data
COPY --from=build /piste /usr/local/bin/piste
USER piste
# piste.db and uploaded media live here; mount a volume to keep them.
VOLUME /data
EXPOSE 7879
ENTRYPOINT ["piste"]
CMD ["--host", "0.0.0.0", "--port", "7879", "--data", "/data"]
