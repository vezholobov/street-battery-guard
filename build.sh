#!/bin/sh
# build.sh — сборка автономного демона battery-guard и плагина YaJarvis (Rust).
#
#   ./build.sh               # сборка под архитектуру сборочной машины
#   ./build.sh arm [версия]  # под Яндекс Станцию Стрит (armv7, 32-бит musl, статика)
#
# Результат в dist/:
#   dist/battery-guard            — автономный демон (init.d / S96battery-guard)
#   dist/jarvis-plugin-armv7.zip  — пакет плагина для YaJarvis (при TARGET=arm)
#   dist/jarvis-plugin-host.zip   — пакет плагина под хост (при TARGET=host)
set -e
TARGET=${1:-host}
V=${2:-}
OUT=dist
mkdir -p "$OUT"
if [ -n "$V" ]; then export BGUARD_VERSION="$V"; fi

if [ "$TARGET" = arm ]; then
	RUSTFLAGS="-C linker=rust-lld -C panic=abort" \
		cargo build --release --target armv7-unknown-linux-musleabihf
	BIN_DIR=target/armv7-unknown-linux-musleabihf/release
	ZIP_NAME=jarvis-plugin-armv7.zip
else
	cargo build --release
	BIN_DIR=target/release
	ZIP_NAME=jarvis-plugin-host.zip
fi

cp "$BIN_DIR/battery-guard" "$OUT/battery-guard"
chmod 755 "$OUT/battery-guard"

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
cp "$BIN_DIR/plugin" "$STAGE/plugin"
chmod 755 "$STAGE/plugin"
cp plugin.json "$STAGE/plugin.json"
cp icon.svg "$STAGE/icon.svg"
cp "$OUT/battery-guard" mode.sh init.d/S96battery-guard "$STAGE/"

rm -f "$OUT/$ZIP_NAME"
(cd "$STAGE" && zip -q -9 "$OLDPWD/$OUT/$ZIP_NAME" plugin plugin.json icon.svg battery-guard mode.sh S96battery-guard)
if [ "$TARGET" = arm ]; then
	cp mode.sh init.d/S96battery-guard install.sh guard.conf.example "$OUT/"
	(cd "$OUT" && sha256sum "$ZIP_NAME" battery-guard mode.sh S96battery-guard install.sh guard.conf.example > SHA256SUMS)
fi

ls -la "$OUT/battery-guard" "$OUT/$ZIP_NAME"
file "$OUT/battery-guard" 2>/dev/null || true
unzip -l "$OUT/$ZIP_NAME" 2>/dev/null || true
