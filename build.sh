#!/bin/sh
# build.sh — сборка battery-guard.
#
#   ./build.sh            # бинарник под архитектуру сборочной машины
#   ./build.sh arm [версия]  # под Яндекс Станцию Стрит (armv7, 32-бит)
#
# Результат в dist/. Версияшивается через -X main.version (видна в журнале).
set -e
TARGET=${1:-host}
V=${2:-}
OUT=dist
mkdir -p "$OUT"
LD="-s -w"
[ -n "$V" ] && LD="$LD -X main.version=$V"
if [ "$TARGET" = arm ]; then
	CGO_ENABLED=0 GOOS=linux GOARCH=arm GOARM=7 go build -trimpath -ldflags "$LD" -o "$OUT/battery-guard" .
else
	go build -trimpath -ldflags "$LD" -o "$OUT/battery-guard" .
fi
ls -la "$OUT/battery-guard"