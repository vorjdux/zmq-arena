# Build environment for the r0z target (sync r0z plus r0z-async over Tokio,
# async-io and compio, all over a libzmq that r0z builds from source).
#
# The image pins the toolchain; it is not a runtime. `scripts/build-image.sh`
# flattens it to a directory and the orchestrator chroots in and execs, so the
# target runs as its own direct child on the host kernel. See docs/CONTAINERS.md.
#
# Ubuntu 24.04 on both stages so every target in the arena is built against and
# runs on the same libc, rather than each picking up whatever its base image
# happened to ship.
FROM ubuntu:24.04 AS build

ARG RUST_VERSION=1.96.0
# The instruction-set baseline, identical for every target. See the note in
# targets/libzmq_cpp_target/CMakeLists.txt for why this is pinned rather than
# native.
ARG ISA=x86-64-v3
ENV RUSTFLAGS="-C target-cpu=${ISA}"

# No libzmq3-dev: r0z-sys compiles libzmq (zeromq-src, 4.3.5) and, for the
# default `curve` feature, libsodium from source and links both statically.
# Installing the system libzmq would not change what this binary links.
RUN apt-get update && apt-get install -y --no-install-recommends \
      curl ca-certificates build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --default-toolchain ${RUST_VERSION} --profile minimal
ENV PATH="/root/.cargo/bin:${PATH}"

WORKDIR /src
COPY . /src
RUN cargo build --release

# The runtime stage needs only libstdc++ (libzmq is C++), which the base image
# already carries. No libzmq5: the binary does not load it.
FROM ubuntu:24.04
COPY --from=build /src/target/release/r0z-target /app/target
# Fail at build time if the wrapper cannot answer `describe`, rather than
# mid-run when it is scheduled.
RUN /app/target describe > /app/describe.json && cat /app/describe.json
