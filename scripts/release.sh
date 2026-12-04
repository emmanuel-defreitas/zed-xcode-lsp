#!/bin/sh
# Builds zed-xcode-lsp for Apple silicon and Intel Macs, packs the universal binary the
# extension downloads, and publishes it as a GitHub release.
#
#   scripts/release.sh            # version from crates/zed-xcode-lsp/Cargo.toml
#
# Needs: rustup targets aarch64-apple-darwin and x86_64-apple-darwin, and `gh`.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/zed-xcode-lsp/Cargo.toml | head -1)
tag="v$version"
out="target/release-assets"
asset="$out/zed-xcode-lsp-$tag-macos-universal.tar.gz"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
    (cd crates/zed-xcode-lsp && cargo build --release --target "$target")
done
rm -rf "$out"
mkdir -p "$out"
lipo -create -output "$out/zed-xcode-lsp" \
    crates/zed-xcode-lsp/target/aarch64-apple-darwin/release/zed-xcode-lsp \
    crates/zed-xcode-lsp/target/x86_64-apple-darwin/release/zed-xcode-lsp
strip "$out/zed-xcode-lsp"
codesign --force --sign - "$out/zed-xcode-lsp"
# The extension unpacks the archive into a folder and runs `zed-xcode-lsp` from it.
tar -czf "$asset" -C "$out" zed-xcode-lsp

git tag "$tag"
git push origin "$tag"
gh release create "$tag" "$asset" --title "zed-xcode-lsp $version" \
    --notes "zed-xcode-lsp $version for macOS (Apple silicon and Intel). The Zed extension downloads this when zed-xcode-lsp is not on PATH."
