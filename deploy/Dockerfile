# Both images are built from the repository root, which ./x server and ./x web have filled
# (dist/farsight-server and web/pkg). Docker needs no Rust.

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS server
COPY dist/farsight-server /farsight-server
COPY web /web
# A new named volume copies the owner of this directory, so the server can write to it.
USER 65532:65532
WORKDIR /data
ENV FARSIGHT_DATA=/data FARSIGHT_WEB=/web FARSIGHT_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/farsight-server"]

FROM caddy:2.11-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0 AS caddy
# Certificates and Caddy's own state live here, owned by the user Caddy runs as.
RUN mkdir /caddy && chown 65532:65532 /caddy
ENV XDG_DATA_HOME=/caddy/data XDG_CONFIG_HOME=/caddy/config
