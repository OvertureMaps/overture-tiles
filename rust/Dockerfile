# syntax=docker/dockerfile:1.7
# overture-tiles (Rust) with the patched GEOS, plus s5cmd for S3 transfers. tools/container-run.sh is the entrypoint
# and takes the same environment variables as the Planetiler image's run.sh. Build it from the repository root, which
# it shares certs/ with:
#
#   docker build -f rust/Dockerfile -t overture-tiles:rust .
#   docker run -e THEME=divisions -e RELEASE=latest -e BBOX=-122.52,37.70,-122.35,37.83 -e OUTPUT=unused \
#     -e SKIP_UPLOAD=true overture-tiles:rust

FROM amazonlinux:2023 AS build
ARG TARGETARCH
ARG S5CMD_VERSION=2.3.0
RUN dnf install -y -q bzip2 cmake gcc gcc-c++ git make patch tar gzip && dnf clean all
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal
RUN arch=$([ "$TARGETARCH" = amd64 ] && echo Linux-64bit || echo Linux-arm64) && \
    curl -fsSL "https://github.com/peak/s5cmd/releases/download/v${S5CMD_VERSION}/s5cmd_${S5CMD_VERSION}_${arch}.tar.gz" \
    | tar -xz -C /usr/local/bin s5cmd
WORKDIR /src
COPY rust/tools/build-geos.sh rust/tools/geos-jts-parity.patch rust/tools/geos-speed.patch tools/
RUN tools/build-geos.sh /opt/geos
COPY rust/ .
RUN GEOS_LIB_DIR=/opt/geos/lib GEOS_VERSION=3.15.0 /root/.cargo/bin/cargo build --release --locked \
    && cp target/release/overture-tiles /usr/local/bin/

FROM amazonlinux:2023
ARG TILES_VERSION=dev
LABEL org.opencontainers.image.title="overture-tiles"
ENV TILES_VERSION=${TILES_VERSION}
# Explicitly distrusted roots, as in the Planetiler image
COPY certs/blocklist/ /etc/pki/ca-trust/source/blocklist/
RUN dnf upgrade -y -q ca-certificates && update-ca-trust extract && \
    dnf install -y -q libstdc++ python3 time && dnf clean all
COPY --from=build /usr/local/bin/overture-tiles /usr/local/bin/s5cmd /usr/local/bin/
COPY rust/tools/container-run.sh /usr/local/bin/
ENTRYPOINT ["bash", "/usr/local/bin/container-run.sh"]
