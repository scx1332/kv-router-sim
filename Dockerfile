# syntax=docker/dockerfile:1
#
# routerlab in one image: the `routerlab` binary, the preset scenarios and the
# built dashboard.
#
#   docker build -t routerlab .
#   docker run --rm -p 127.0.0.1:7900:7900 routerlab        # dashboard on http://127.0.0.1:7900
#   docker run --rm routerlab compare steady-chat --routers rr,kv,kv-plus
#
# Both build stages run on the machine doing the build ($BUILDPLATFORM) and the
# Rust stage cross-compiles for the image's architecture ($TARGETARCH); the last
# stage only copies files. So a linux/arm64 image builds on an x86 runner
# without emulation.

# ---- dashboard: static files, the same for every architecture ---------------
FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS dashboard
WORKDIR /src/dashboard
COPY dashboard/package.json dashboard/package-lock.json ./
RUN npm ci
COPY dashboard/ ./
RUN npm run build && find dist -name '*.map' -delete

# ---- backend: the routerlab binary ------------------------------------------
FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS backend
ARG TARGETARCH
# Pick the Rust target for the image's architecture; when it differs from the
# build machine's, add the cross linker and C library for it.
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu;  gnu=x86-64-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu; gnu=aarch64-linux-gnu ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    echo "$triple" > /rust-target; \
    rustup target add "$triple"; \
    if [ "$(dpkg --print-architecture)" != "$TARGETARCH" ]; then \
      apt-get update; \
      apt-get install -y --no-install-recommends "gcc-$gnu" "libc6-dev-$TARGETARCH-cross"; \
      rm -rf /var/lib/apt/lists/*; \
    fi
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    # The workspace keeps line tables in release builds for profiling; an image
    # does not need them.
    CARGO_PROFILE_RELEASE_DEBUG=0 \
    CARGO_PROFILE_RELEASE_STRIP=true
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eux; \
    triple="$(cat /rust-target)"; \
    cargo build --release --locked -p lab-server --target "$triple"; \
    cp "target/$triple/release/routerlab" /routerlab

# ---- runtime ----------------------------------------------------------------
FROM debian:bookworm-slim
COPY --from=backend /routerlab /usr/local/bin/routerlab
COPY scenarios /opt/routerlab/scenarios
COPY --from=dashboard /src/dashboard/dist /opt/routerlab/dashboard
USER 65534:65534
EXPOSE 7900
# routerlab shuts down cleanly on SIGINT (Ctrl-C), not on SIGTERM.
STOPSIGNAL SIGINT
# `docker run IMAGE` serves the dashboard; `docker run IMAGE run|compare|...`
# uses the CLI. Inside a container the server has to listen on 0.0.0.0: publish
# the port on 127.0.0.1 (as above) to keep it local, the API has no login.
ENTRYPOINT ["routerlab", "--scenarios", "/opt/routerlab/scenarios"]
CMD ["serve", "--host", "0.0.0.0", "--port", "7900", "--static", "/opt/routerlab/dashboard"]
