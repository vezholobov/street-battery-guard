#!/bin/sh
# Called by the authenticated card action only. Positional data, never eval.
set -eu
umask 077
src=$1
version=$2
conf=$3
mode=$4
D=/data/opt/battery-guard
I=/etc/init.d/S96battery-guard
fail() { echo "$*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || fail 'Для установки требуется root.'
[ -e /sys/class/ip2366_cls/ip2366_charger/switch_charge ] &&
[ -r /sys/class/power_supply/battery/temp ] && [ -r /sys/class/power_supply/battery/capacity ] || fail 'Устройство не поддерживается: нет IP2366 или датчиков батареи.'
[ -d /etc/init.d ] && [ ! -L /etc/init.d ] && [ ! -L /data/opt ] && [ ! -L "$D" ] || fail 'Проверьте системные каталоги.'
for cmd in setsid pidof readlink mktemp cmp awk sync; do command -v "$cmd" >/dev/null || fail "Нет утилиты $cmd"; done
for f in battery-guard mode.sh S96battery-guard; do
    [ -f "$src/$f" ] && [ -s "$src/$f" ] && [ ! -L "$src/$f" ] || fail "В пакете нет $f"
done
case "$mode" in wire|street|off) ;; *) fail 'Неизвестный режим.';; esac
for f in "$I" "$D/battery-guard" "$D/mode.sh" "$D/guard.conf" "$D/mode" "$D/guard.log" "$D/installed-version"; do
    [ ! -L "$f" ] && { [ ! -e "$f" ] || [ -f "$f" ]; } || fail "Небезопасный путь: $f"
done
if [ -e "$I" ]; then grep -q '/data/opt/battery-guard' "$I" || fail 'Чужой init-скрипт. Установка отменена.'; fi
mkdir -p "$D"
cd "$D"
stage=$(mktemp -d "$D/.install.XXXXXX")
root_ro=0
changed=0
init_changed=0
was_running=0
init_tmp=''
backup=''
files='battery-guard mode.sh guard.conf mode installed-version'
cleanup() {
    rc=$?
    trap - EXIT INT TERM HUP
    set +e
    if [ "$rc" != 0 ] && [ "$changed" = 1 ]; then
        /bin/sh "$src/S96battery-guard" stop
        for f in $files; do
            if [ -f "$backup/$f" ]; then cp -p "$backup/$f" "$stage/$f" && mv -f "$stage/$f" "$D/$f"; else rm -f "$D/$f"; fi
        done
        if [ "$init_changed" = 1 ]; then
            if [ -f "$backup/S96battery-guard" ]; then cp -p "$backup/S96battery-guard" "$I"; else rm -f "$I"; fi
        fi
        if [ "$was_running" = 1 ]; then /bin/sh "$src/S96battery-guard" start; fi
        echo "Ошибка установки. Проверьте статус демона. Резервная копия: $backup" >&2
    fi
    [ -z "$init_tmp" ] || rm -f "$init_tmp"
    rm -rf "$stage"
    if [ "$root_ro" = 1 ]; then
        sync
        mount -o remount,ro / || { echo 'Не удалось вернуть корневой раздел в режим ro!' >&2; exit 1; }
    fi
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP
cp "$src/battery-guard" "$stage/battery-guard"
cp "$src/mode.sh" "$stage/mode.sh"
chmod 755 "$stage/battery-guard" "$stage/mode.sh"
[ "$("$stage/battery-guard" -version)" = "battery-guard v$version" ] || fail 'Не совпадает версия демона в пакете.'
printf '%s' "$conf" > "$stage/guard.conf"
printf '%s\n' "$mode" > "$stage/mode"
printf '%s\n' "$version" > "$stage/installed-version"
"$stage/battery-guard" -config "$stage/guard.conf" -mode-file "$stage/mode" -log /dev/null -once -dry-run >/dev/null || fail 'Конфигурация не прошла проверку.'
for p in $(pidof battery-guard 2>/dev/null); do
    [ "$(readlink /proc/"$p"/exe)" = "$(readlink -f "$D/battery-guard")" ] || fail 'Запущен демон из другого каталога.'
    was_running=1
done
if ! cmp -s "$src/S96battery-guard" "$I" || [ ! -x "$I" ]; then
    if awk '$2=="/" && $4 ~ /^ro(,|$)/ {ro=1} END{exit !ro}' /proc/mounts; then
        awk '$2=="/" && $3=="ubifs" {found=1} END{exit !found}' /proc/mounts || fail 'Неизвестная файловая система. Автозапуск не изменён.'
        mount -o remount,rw / || fail 'Раздел / недоступен для записи.'
        root_ro=1
    fi
    init_tmp=$(mktemp /etc/init.d/.bg-XXXXXX)
    cp "$src/S96battery-guard" "$init_tmp"
    chmod 755 "$init_tmp"
fi
# Не создавать бесконечные копии при повторном нажатии той же кнопки.
if [ -z "$init_tmp" ] && [ "$was_running" = 1 ]; then
    same=1
    for f in $files; do cmp -s "$stage/$f" "$f" || same=0; done
    if [ "$same" = 1 ]; then "$I" status; exit 0; fi
fi
backup=$(mktemp -d "$D/backup.XXXXXX")
for f in $files "$I"; do if [ -f "$f" ]; then cp -p "$f" "$backup/"; fi; done
if [ "$was_running" = 1 ]; then /bin/sh "$src/S96battery-guard" stop || fail 'Не удалось остановить старый демон.'; fi
changed=1
for f in $files; do mv -f "$stage/$f" "$D/$f"; done
if [ -n "$init_tmp" ]; then mv -f "$init_tmp" "$I"; init_changed=1; fi
cmp -s "$src/S96battery-guard" "$I" && [ -x "$I" ] || fail 'Ошибка проверки автозапуска.'
"$I" start
sleep 1
"$I" status
sync
