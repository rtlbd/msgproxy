# syntax=docker/dockerfile:1
#
# msgproxy's PostgreSQL with its backups: the official postgres:17-alpine, the same data
# directory and user (uid 70), plus WAL-G (built here from source, pinned by commit) and
# msgproxy-backup. One image for two services of compose.prod.yaml:
#   postgres  archives every WAL segment as it is written (archive_command), when backups are
#             configured; otherwise it is plain PostgreSQL
#   backup    a daily base backup and pg_dump, the retention, the archiver's health, and a
#             weekly test restore when it is given the private key
# docs/operations.md, "Backups and restore". Base images are pinned by digest; bump tag and
# digest together. The PostgreSQL major version must stay that of the data directory.

FROM golang:1.27@sha256:69a66737734b5ce5a8fd0d5f4a6f2cfa052d4c5771d9617947b0603680551deb AS walg
ARG WALG_VERSION=v3.0.11
ARG WALG_COMMIT=7e15f50dcb873471b502669e79e7fde2818ee292
WORKDIR /src
# Without cgo: lz4 compression and OpenPGP encryption are pure Go, and the binary runs on musl.
# Only the S3 storage (any S3-compatible service: R2, S3, MinIO, ...).
RUN git init -q . \
    && git fetch -q --depth 1 https://github.com/wal-g/wal-g.git "${WALG_COMMIT}" \
    && git checkout -q FETCH_HEAD \
    && CGO_ENABLED=0 go build -trimpath -tags "disable_grpc_modules grpcnotrace storage_s3" \
       -ldflags "-s -w -X github.com/wal-g/wal-g/cmd/pg.walgVersion=${WALG_VERSION} -X github.com/wal-g/wal-g/cmd/pg.gitRevision=${WALG_COMMIT}" \
       -o /out/wal-g ./main/pg \
    && /out/wal-g --version

FROM postgres:17-alpine@sha256:af0fdbc877fc571fd90e131fc083cd84b6ab35e2123a34192592c016cffb8428
LABEL org.opencontainers.image.title="msgproxy-postgres" \
      org.opencontainers.image.description="PostgreSQL 17 with WAL-G backups for msgproxy" \
      org.opencontainers.image.source="https://github.com/rtlbd/msgproxy"
COPY --from=walg /out/wal-g /usr/local/bin/wal-g
COPY --chmod=0755 msgproxy-backup postgres-entrypoint /usr/local/bin/
ENTRYPOINT ["postgres-entrypoint"]
CMD ["postgres"]
