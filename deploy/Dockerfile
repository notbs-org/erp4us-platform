# The nabs-init service of deploy/compose.yaml: nabsctl and the platform files of this checkout,
# built where the stack is deployed, so the release tag names everything it runs.
FROM docker.io/library/rust:1.100.0-alpine3.23@sha256:9577a4edf61be25721f5fa4006ad463b83ea52c0a17c6e6b673c72c794aee738 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY infrastructure infrastructure
RUN cargo build --locked --release -p nabsctl && strip target/release/nabsctl

FROM scratch
COPY --from=build /src/target/release/nabsctl /nabsctl
COPY --from=build /src/infrastructure /platform/infrastructure
ENTRYPOINT ["/nabsctl"]
