#!/usr/bin/env bash
# Builds the release of the machine it runs on (Linux, Windows with Git Bash, or macOS) into dist/.
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    MINGW* | MSYS*)
        os=windows
        # No Visual C++ redistributable to install, no NASM needed to build the TLS library.
        export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static"
        export AWS_LC_SYS_PREBUILT_NASM=1
        ;;
    *) echo "unsupported system: $(uname -s)" >&2 && exit 1 ;;
esac
name="manax-client-$version-$os-$(uname -m)"
target=${CARGO_TARGET_DIR:-target}

cargo build --release --locked

rm -rf "dist/$name" "dist/$name.tar.gz" "dist/$name.zip"
mkdir -p "dist/$name"
case $os in
    linux)
        cp "$target/release/manax-client" packaging/manax-client.desktop "dist/$name/"
        cp ui/icon.svg "dist/$name/manax-client.svg"
        tar -C dist -czf "dist/$name.tar.gz" "$name"
        ;;
    windows)
        cp "$target/release/manax-client.exe" "dist/$name/"
        (cd dist && 7z a -bd "$name.zip" "$name" >/dev/null)
        ;;
    macos)
        app="dist/$name/Manax.app/Contents"
        mkdir -p "$app/MacOS" "$app/Resources"
        cp "$target/release/manax-client" "$app/MacOS/"
        sed "s/@VERSION@/$version/g" packaging/Info.plist >"$app/Info.plist"
        sips -s format icns packaging/icon.png --out "$app/Resources/manax-client.icns" >/dev/null
        # Ad-hoc signature: not notarized, so the first start has to be allowed by hand.
        codesign --force --sign - "dist/$name/Manax.app"
        tar -C dist -czf "dist/$name.tar.gz" "$name"
        ;;
esac
rm -rf "dist/$name"
echo "dist/$name"
