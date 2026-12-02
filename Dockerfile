# One build, two images: the app (default) and the backup runner (`--target backup`).
# Every stage is pinned to Debian bookworm so the program is built and run against the same libraries.

# ---- build ----
FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY ui ./ui
COPY src ./src
RUN cargo build --release --locked

# ---- backup runner: PostgreSQL client tools + the program (for `bank_backend verify`) ----
FROM postgres:19-bookworm AS backup
COPY --from=build /app/target/release/bank_backend /usr/local/bin/bank_backend
COPY scripts /scripts
ENV BANK_BIN=/usr/local/bin/bank_backend BACKUP_DIR=/backups
CMD ["/scripts/backup_loop.sh"]

# ---- app (small image, no compiler, not root). Must stay the LAST stage: it is the default target. ----
FROM debian:bookworm-slim AS app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home bank
COPY --from=build /app/target/release/bank_backend /usr/local/bin/bank_backend
USER bank
ENV BIND=0.0.0.0 PORT=8080
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=5s --retries=3 CMD ["bank_backend", "healthcheck"]
CMD ["bank_backend"]
