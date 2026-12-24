FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY . .
RUN cargo build --release -p aws-hass-bridge

FROM scratch
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /src/target/release/aws-hass-bridge /aws-hass-bridge
USER 65532:65532
VOLUME /data
ENTRYPOINT ["/aws-hass-bridge"]
CMD ["run","--config","/data/config.toml"]
