# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
FROM docker.io/library/rust:1.100.1-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS build

WORKDIR /src
# AWS-LC ships generated files; the official builder already has gcc and musl-dev.
RUN apk add --no-cache cmake=4.2.3-r0 make=4.4.1-r4 \
    && cargo install cargo-auditable --version 0.7.7 --locked

COPY Cargo.toml Cargo.lock ./
COPY gluco-hub-core ./gluco-hub-core
COPY gluco-hub ./gluco-hub
ARG GLUCO_HUB_GIT_SHA
RUN GLUCO_HUB_GIT_SHA="$GLUCO_HUB_GIT_SHA" \
    cargo auditable build --release --locked \
    --features "source-llu sink-nightscout sink-mqtt" --bin gluco-hub \
    && mkdir -p /src/runtime/state

FROM docker.io/library/alpine:3.25.0@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc AS runtime
WORKDIR /app
ARG GLUCO_HUB_GIT_SHA
LABEL org.opencontainers.image.source="https://github.com/micschr0/gluco-hub-rs" \
      org.opencontainers.image.revision="$GLUCO_HUB_GIT_SHA"
RUN apk add --no-cache ca-certificates=20261020-r0
COPY --from=build /src/target/release/gluco-hub /usr/local/bin/gluco-hub
COPY --from=build --chown=65532:65532 /src/runtime /app
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/gluco-hub"]
CMD ["run"]
