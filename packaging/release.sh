#!/usr/bin/env bash
# Builds releases into dist/ from Linux, cross-compiling the other systems.
# Usage: packaging/release.sh [linux] [windows] [macos]
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
target=${CARGO_TARGET_DIR:-target}

need() {
    for tool in "$@"; do
        command -v "$tool" >/dev/null || { echo "missing tool: $tool (see CLAUDE.md)" >&2; exit 1; }
    done
}

# Makes the empty folder of a release and sets $name to it.
stage() {
    name="manax-client-$version-$1"
    rm -rf "dist/$name" "dist/$name.tar.gz" "dist/$name.zip"
    mkdir -p "dist/$name"
    cp LICENSE-MIT LICENSE-APACHE "dist/$name/"
}

linux() {
    need docker objdump
    local image=manax-client-linux-build out newest
    mkdir -p "$target/linux-release/cargo"
    out=$(realpath "$target/linux-release")
    # In a container with an old glibc: a binary needs at least the version it was linked with.
    docker build -t "$image" --build-arg "RUST_VERSION=$(rustc --version | cut -d ' ' -f 2)" - <packaging/linux.Dockerfile
    docker run --rm --user "$(id -u):$(id -g)" \
        -v "$PWD:/src/manax-client:ro" -v "$(realpath ../manax-library):/src/manax-library:ro" -v "$out:/out" \
        -e CARGO_BUILD_JOBS -e HOME=/tmp -e CARGO_HOME=/out/cargo -e CARGO_TARGET_DIR=/out -w /src/manax-client \
        "$image" cargo build --release --locked
    newest=$(objdump -T "$out/release/manax-client" | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -n 1)
    [[ $(printf '%s\n' "$newest" GLIBC_2.28 | sort -V | tail -n 1) == GLIBC_2.28 ]] || {
        echo "the Linux binary needs $newest, newer than GLIBC_2.28" >&2
        exit 1
    }
    stage linux-x86_64
    cp "$out/release/manax-client" packaging/manax-client.desktop "dist/$name/"
    cp ui/icon.svg "dist/$name/manax-client.svg"
    tar -C dist -czf "dist/$name.tar.gz" "$name"
}

windows() {
    need cargo-xwin clang lld-link llvm-rc cmake 7z
    local triple=x86_64-pc-windows-msvc
    # clang-cl, unlike MSVC, refuses libwebp's SSE4.1 code without the flag. Passed through `CL`, as cargo-xwin sets CFLAGS.
    # No Visual C++ redistributable to install, no NASM needed to build the TLS library.
    RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static" AWS_LC_SYS_PREBUILT_NASM=1 \
        CL="/clang:-msse4.1" \
        cargo xwin build --release --locked --target "$triple"
    stage windows-x86_64
    cp "$target/$triple/release/manax-client.exe" "dist/$name/"
    (cd dist && 7z a -bd "$name.zip" "$name" >/dev/null)
}

macos() {
    need clang ld64.lld llvm-ar llvm-lipo
    [[ -d ${SDKROOT:-} ]] || { echo "SDKROOT must point at a macOS SDK" >&2; exit 1; }
    local arch triple var flags binaries=()
    for arch in x86_64 arm64; do
        triple="${arch/arm64/aarch64}-apple-darwin"
        var=${triple//-/_}
        flags="--target=$arch-apple-macos11 -isysroot $SDKROOT"
        env "CARGO_TARGET_${var^^}_LINKER=clang" \
            "CARGO_TARGET_${var^^}_RUSTFLAGS=-C link-arg=--target=$arch-apple-macos11 -C link-arg=-fuse-ld=lld -C link-arg=-isysroot -C link-arg=$SDKROOT" \
            "CC_$var=clang" "CXX_$var=clang++" "AR_$var=llvm-ar" "CFLAGS_$var=$flags" "CXXFLAGS_$var=$flags" \
            cargo build --release --locked --target "$triple"
        binaries+=("$target/$triple/release/manax-client")
    done
    stage macos-universal
    local app="dist/$name/Manax.app/Contents"
    mkdir -p "$app/MacOS" "$app/Resources"
    # One binary for Intel and Apple Silicon; the linker has signed the latter ad hoc.
    llvm-lipo -create "${binaries[@]}" -output "$app/MacOS/manax-client"
    sed "s/@VERSION@/$version/g" packaging/Info.plist >"$app/Info.plist"
    cp packaging/icon.icns "$app/Resources/manax-client.icns"
    # Not notarized: the first start has to be allowed by hand.
    if command -v rcodesign >/dev/null; then
        rcodesign sign "dist/$name/Manax.app"
    fi
    tar -C dist -czf "dist/$name.tar.gz" "$name"
}

if (($# == 0)); then
    set -- linux windows
    if [[ -n ${SDKROOT:-} ]]; then
        set -- "$@" macos
    else
        echo "SDKROOT is not set: macOS is skipped" >&2
    fi
fi

# The About page shows the licenses built in: they must be those of Cargo.lock, and committed.
packaging/licenses.sh
git diff --quiet -- packaging/third-party-licenses.json || {
    echo "the licenses changed: commit packaging/third-party-licenses.json" >&2
    exit 1
}

for system in "$@"; do
    case $system in
        linux | windows | macos) "$system" ;;
        *) echo "unknown system: $system" >&2 && exit 1 ;;
    esac
    rm -rf "dist/$name"
    echo "built $name"
done
