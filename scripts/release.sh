#!/bin/sh
# Builds xcode-lsp for Apple silicon and Intel Macs, packs the universal binary the
# extension downloads, and publishes it as a GitHub release.
#
#   scripts/release.sh            # version from crates/xcode-lsp/Cargo.toml
#
# Needs: rustup targets aarch64-apple-darwin and x86_64-apple-darwin, and `gh`.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/xcode-lsp/Cargo.toml | head -1)
tag="v$version"
out="target/release-assets"
asset="$out/xcode-lsp-$tag-macos-universal.tar.gz"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
    (cd crates/xcode-lsp && cargo build --release --target "$target")
done
rm -rf "$out"
mkdir -p "$out"
lipo -create -output "$out/xcode-lsp" \
    crates/xcode-lsp/target/aarch64-apple-darwin/release/xcode-lsp \
    crates/xcode-lsp/target/x86_64-apple-darwin/release/xcode-lsp
strip "$out/xcode-lsp"
codesign --force --sign - "$out/xcode-lsp"
# The extension unpacks the archive into a folder and runs `xcode-lsp` from it.
tar -czf "$asset" -C "$out" xcode-lsp

git tag "$tag"
git push origin "$tag"
gh release create "$tag" "$asset" --title "xcode-lsp $version" \
    --notes "xcode-lsp $version for macOS (Apple silicon and Intel). The Zed extension downloads this when xcode-lsp is not on PATH."
