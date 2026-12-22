FROM rust:1.97-slim-trixie AS build
WORKDIR /src
COPY crates ./crates
COPY protos ./protos
RUN cargo build --release --locked --manifest-path crates/Cargo.toml -p stratum-gateway \
 && mkdir /data

# No shell and no package manager. The process runs as an unprivileged user.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /src/crates/target/release/stratum-gateway /usr/local/bin/
COPY --from=build --chown=nonroot:nonroot /data /data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/stratum-gateway"]
