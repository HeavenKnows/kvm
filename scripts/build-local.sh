#!/bin/bash
# Build and verify both release packages locally on an Apple Silicon Mac.
# Personal builds reuse the updater identity. Public builds use ad-hoc signing.
set -euo pipefail
cd "$(dirname "$0")/.."
if ! command -v cargo >/dev/null && [[ -f "$HOME/.cargo/env" ]]; then
    source "$HOME/.cargo/env"
fi

case "${1:-}" in
    "") public=0 ;;
    --public) public=1 ;;
    *) echo "Usage: $0 [--public]" >&2; exit 2 ;;
esac

mac=aarch64-apple-darwin
win=x86_64-pc-windows-msvc
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
if [[ ! "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)-beta\.([0-9]+)$ ]]; then
    echo "Expected a beta version in Cargo.toml" >&2
    exit 1
fi
short_version=${BASH_REMATCH[1]}
build_number=${BASH_REMATCH[2]}
export CARGO_TARGET_DIR="$PWD/target"
readobj="$(rustc --print sysroot)/lib/rustlib/$mac/bin/llvm-readobj"
[[ -x "$readobj" ]] || { echo "Run rustup component add llvm-tools-preview" >&2; exit 1; }
command -v cargo-xwin >/dev/null || { echo "Run cargo install cargo-xwin --locked" >&2; exit 1; }

bash -n scripts/macos-local-sign-install.sh
bash scripts/test-macos-keychain.sh
if [[ "$public" == 0 ]]; then
    bash scripts/macos-local-sign-install.sh --check
fi
export RUSTFLAGS="--remap-path-prefix=$HOME=/home/build --remap-path-prefix=$PWD=/src/kvm"
cargo test --release --locked --target "$mac"
cargo build --release --locked --target "$mac"

# Keep the Windows runtime in the EXE and omit local debug paths.
export RUSTFLAGS="$RUSTFLAGS -C target-feature=+crt-static -C link-arg=/DEBUG:NONE"
win_args=(--release --locked --xwin-arch x86_64 --target "$win")
cargo xwin build "${win_args[@]}"
cargo xwin test --no-run "${win_args[@]}"

mkdir -p dist
work=$(mktemp -d "$PWD/dist/.build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
app="$work/image/kvm.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "target/$mac/release/kvm" "$app/Contents/MacOS/kvm"
install -m 644 scripts/macos-local-sign-install.sh "$app/Contents/Resources/install-kvm.sh"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>kvm</string>
    <key>CFBundleDisplayName</key><string>kvm</string>
    <key>CFBundleIdentifier</key><string>dev.heavenknows.kvm</string>
    <key>CFBundleExecutable</key><string>kvm</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$short_version</string>
    <key>CFBundleVersion</key><string>$build_number</string>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist"
lipo "$app/Contents/MacOS/kvm" -verify_arch arm64
if [[ "$public" == 1 ]]; then
    codesign --force --sign - --timestamp=none "$app"
else
    bash scripts/macos-local-sign-install.sh --sign-only "$app"
fi
codesign --verify --strict "$app"
ln -s /Applications "$work/image/Applications"
dmg=kvm-macos-arm64.dmg
hdiutil create -volname kvm -srcfolder "$work/image" -format UDZO "$work/$dmg"
hdiutil verify "$work/$dmg"

cp "target/$win/release/kvm.exe" "$work/kvm.exe"
"$readobj" --file-headers --coff-imports "$work/kvm.exe" > "$work/pe.txt"
grep -q 'Machine: IMAGE_FILE_MACHINE_AMD64' "$work/pe.txt"
grep -q 'Subsystem: IMAGE_SUBSYSTEM_WINDOWS_GUI' "$work/pe.txt"
if grep -Ei 'Name: (vcruntime|msvcp|ucrtbase)' "$work/pe.txt"; then
    echo "Unexpected dependency on a separate Windows runtime" >&2
    exit 1
fi
(cd "$work" && shasum -a 256 "$dmg" kvm.exe > SHA256SUMS)
# Keep test builds separate from previously verified release artifacts.
base="$PWD/dist"
if [[ "$public" == 1 ]]; then base="$base/published"; fi
out="${KVM_DIST_DIR:-$base/v$version}"
mkdir -p "$out"
ditto "$app" "$out/kvm.app"
codesign --verify --strict "$out/kvm.app"
mv "$work/$dmg" "$work/kvm.exe" "$work/SHA256SUMS" "$out/"
(cd "$out" && shasum -a 256 -c SHA256SUMS)
echo "Built $out"
