# The strata server as a container image.
#
#   docker build -t strata .
#
# The build is cached between runs (registry and target directory), so a
# second build compiles only what changed.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p strata-server && cp target/release/strata /strata

# Distroless: glibc and libgcc for the binary (built on bookworm, so the same
# glibc as debian12), plus the CA certificates rustls reads for object storage
# and managed databases over TLS. No shell or package manager. SQLite is
# bundled into the binary, so nothing else is needed at run time.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /strata /usr/local/bin/strata
USER 65532:65532
# The nonroot base sets /home/nonroot; keep / so the default ./data is /data.
WORKDIR /
EXPOSE 8080
ENTRYPOINT ["strata"]
CMD ["--listen", "0.0.0.0:8080"]
