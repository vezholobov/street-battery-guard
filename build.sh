#!/bin/sh
# build.sh — сборка battery-guard (Rust).
#
#   ./build.sh               # бинарник под архитектуру сборочной машины
#   ./build.sh arm [версия]  # под Яндекс Станцию Стрит (armv7, 32-бит musl, статика)
#
# Результат в dist/. Версия (аргумент или из Cargo.toml) вшивается в бинарник
# через BGUARD_VERSION и видна в журнале («старт: ... версия=...»).
set -e
TARGET=${1:-host}
V=${2:-}
OUT=dist
mkdir -p "$OUT"
if [ -n "$V" ]; then export BGUARD_VERSION="$V"; fi

if [ "$TARGET" = arm ]; then
	RUSTFLAGS="-C linker=rust-lld -C panic=abort" \
		cargo build --release --target armv7-unknown-linux-musleabihf
	cp target/armv7-unknown-linux-musleabihf/release/battery-guard "$OUT/battery-guard"
else
	cargo build --release
	cp target/release/battery-guard "$OUT/battery-guard"
fi

ls -la "$OUT/battery-guard"
file "$OUT/battery-guard" 2>/dev/null || true
