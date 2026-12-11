# syntax=docker/dockerfile:1
FROM rust:1.94.0-bookworm AS build
WORKDIR /source
RUN apt-get update -o Acquire::Retries=3 -o Acquire::http::Timeout=30 \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY apps/desktop/src-tauri/ apps/desktop/src-tauri/
ENV CARGO_PROFILE_RELEASE_DEBUG=0
RUN cargo +1.94.0 build --locked --release -p infimount_hosted

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.source="https://github.com/infimount/infimount" \
      org.opencontainers.image.title="Infimount hosted artifact service"
RUN apt-get update -o Acquire::Retries=3 -o Acquire::http::Timeout=30 \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data/artifacts /data/state /run/infimount /run/secrets/infimount \
    && chown -R 65532:65532 /data/artifacts /data/state \
    && chmod 0700 /data/state
COPY --from=build /source/target/release/infimount-hosted /usr/local/bin/infimount-hosted
COPY deploy/hosted/example-sqlite-s3.json /usr/share/infimount/examples/hosted-sqlite-s3.json
COPY deploy/hosted/example-postgres-s3.json /usr/share/infimount/examples/hosted-postgres-s3.json
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/infimount-hosted"]
# No default serve command. An explicit configuration and command are required.
CMD ["check"]

# Test-only extension of the exact runtime filesystem and production executable.
# Every fixture dependency is installed at build time. CI runs this target with
# --network=none, no capabilities, a read-only root and the normal service UID.
FROM runtime AS qualification
USER 0:0
RUN apt-get update -o Acquire::Retries=3 -o Acquire::http::Timeout=30 \
    && apt-get install -y --no-install-recommends python3 python3-venv \
    && python3 -m venv /opt/qualification-venv \
    && /opt/qualification-venv/bin/pip install --no-cache-dir 'moto[server,s3]==5.2.6' \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/qualify-hosted-process.py /opt/qualification/scripts/qualify-hosted-process.py
COPY scripts/qualify-hosted-shared.py /opt/qualification/scripts/qualify-hosted-shared.py
COPY scripts/qualify-hosted-postgres.py /opt/qualification/scripts/qualify-hosted-postgres.py
COPY scripts/qualify-hosted-sqlite.py /opt/qualification/scripts/qualify-hosted-sqlite.py
COPY deploy/hosted/example-local.json /opt/qualification/deploy/hosted/example-local.json
COPY deploy/hosted/example-s3.json /opt/qualification/deploy/hosted/example-s3.json
USER 65532:65532
ENTRYPOINT ["/opt/qualification-venv/bin/python", "/opt/qualification/scripts/qualify-hosted-process.py"]
CMD ["--binary", "/usr/local/bin/infimount-hosted", "--private-s3-tls", "--require-no-egress"]

# The default build and release image is the minimal production runtime.
FROM runtime AS production
