#!/bin/sh
# install.sh — установка хранителя заряда АКБ (street-battery-guard) на
# рунутому устройстве (Яндекс Станция Стрит / Mango).
#
# Запуск НА КОЛОНКЕ (adb shell или ssh, root):
#   sh install.sh [каталог]
# Каталог по умолчанию: /data/opt/battery-guard (раздел, переживающий ребут).
#
# Рядом со скриптом должны лежать: battery-guard (бинарник armv7),
# mode.sh, guard.conf.example. Скрипт идемпотентен: конфиг и режим
# существующие не перезаписывает.
set -e
DIR=${1:-/data/opt/battery-guard}
SRC=$(dirname "$0")

for f in battery-guard mode.sh guard.conf.example; do
	[ -f "$SRC/$f" ] || { echo "нет файла $SRC/$f — скачайте релиз или соберите (build.sh)"; exit 1; }
done

mkdir -p "$DIR"
cp "$SRC/battery-guard" "$DIR/battery-guard"
cp "$SRC/mode.sh" "$DIR/mode.sh"
chmod 755 "$DIR/battery-guard" "$DIR/mode.sh"

[ -f "$DIR/guard.conf" ] || cp "$SRC/guard.conf.example" "$DIR/guard.conf"
[ -f "$DIR/mode" ] || echo wire > "$DIR/mode"

if pidof battery-guard >/dev/null 2>&1; then
	echo "battery-guard уже работает — остановите вручную, чтобы применить новую версию:"
	echo "  kill \$(pidof battery-guard)"
else
	nohup "$DIR/battery-guard" -config "$DIR/guard.conf" -mode-file "$DIR/mode" -log "$DIR/guard.log" >/dev/null 2>&1 </dev/null &
	echo "battery-guard запущен"
fi

sleep 2
echo "--- guard.log (хвост) ---"
tail -3 "$DIR/guard.log" 2>/dev/null || true
echo "---"
echo "Готово. Каталог: $DIR"
echo "  режим:      $(cat "$DIR/mode" 2>/dev/null)"
echo "  порогов:    $DIR/guard.conf"
echo "  смена:      sh $DIR/mode.sh wire|street|off|status"
echo "ВНИМАНИЕ: rootfs устройства — в RAM, после перезагрузки демон не живёт."
echo "Добавьте запуск в свой пост-бут-скрипт или перезапустите install.sh (см. README)."