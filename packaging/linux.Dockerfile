# Builds the Linux release against glibc 2.28, so that it starts on any distribution at least that recent (Debian 10,
# Ubuntu 20.04, RHEL 8). Used by release.sh.
FROM quay.io/pypa/manylinux_2_28_x86_64
RUN dnf install -y cmake fontconfig-devel && dnf clean all
ARG RUST_VERSION
ENV RUSTUP_HOME=/opt/rustup PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | CARGO_HOME=/opt/cargo sh -s -- -y --profile minimal --default-toolchain "$RUST_VERSION"
