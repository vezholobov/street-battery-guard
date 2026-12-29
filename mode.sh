#!/bin/sh
# mode.sh — режимы заряда АКБ (street-battery-guard): home|wire|street|off|status.
# stdout — текст для голосовой озвучки (exec-правила бриджей);
# журнал — guard.log рядом с конфигом.
#
# Пороги берутся из guard.conf (те же, что у демона battery-guard); при
# отсутствии конфига — значения по умолчанию (Дом 45–50%, Улица 90–95%).
#
# Семантика switch-узла (проверено вживую 21.12.2026, IP2366): 1=зарядка
# включена, 0=выключена. У контроллера нет power path: при выключенном
# заряде система питается от батареи, поэтому режим «Дом» работает
# неглубоким циклированием в полосе порогов.
DIR=$(dirname "$0")
CONF=$DIR/guard.conf
MODE_FILE=$DIR/mode
LOG=$DIR/guard.log

# Значения по умолчанию (совпадают с Config::default демона и плагина).
DEF_CHARGER=/sys/class/ip2366_cls/ip2366_charger
DEF_BATTERY=/sys/class/power_supply/battery
DEF_SWITCH=switch_charge
DEF_WIRE_HI=50
DEF_WIRE_LO=45
DEF_STREET_HI=95
DEF_STREET_LO=90
TEMP_STOP=$(grep '^temp_stop=' "$CONF" 2>/dev/null | cut -d= -f2 | head -1)
case "$TEMP_STOP" in ''|*[!0-9]*) TEMP_STOP=450;; esac

conf_val() {
	grep -E "^$1=" "$CONF" 2>/dev/null | head -1 | cut -d= -f2 | tr -d ' \r'
}
CHARGER_DIR=$(conf_val charger_dir); [ -n "$CHARGER_DIR" ] || CHARGER_DIR=$DEF_CHARGER
BATTERY_DIR=$(conf_val battery_dir); [ -n "$BATTERY_DIR" ] || BATTERY_DIR=$DEF_BATTERY
SWITCH_NODE=$(conf_val switch_node); [ -n "$SWITCH_NODE" ] || SWITCH_NODE=$DEF_SWITCH
WIRE_HI=$(conf_val wire_hi); [ -n "$WIRE_HI" ] || WIRE_HI=$DEF_WIRE_HI
WIRE_LO=$(conf_val wire_lo); [ -n "$WIRE_LO" ] || WIRE_LO=$DEF_WIRE_LO
STREET_HI=$(conf_val street_hi); [ -n "$STREET_HI" ] || STREET_HI=$DEF_STREET_HI
STREET_LO=$(conf_val street_lo); [ -n "$STREET_LO" ] || STREET_LO=$DEF_STREET_LO

SWITCH=$CHARGER_DIR/$SWITCH_NODE
BAT=$BATTERY_DIR

log() { echo "$(date '+%F %T') mode.sh: $*" >> "$LOG" 2>/dev/null; }
rd() { cat "$1" 2>/dev/null | tr -d ' \n\r'; }

cap=$(rd "$BAT/capacity")
temp=$(rd "$BAT/temp")
bstat=$(rd "$BAT/status")
sw=$(rd "$SWITCH")
VBUS_NODE=$(conf_val vbus_node)
grep -q '^vbus_node=' "$CONF" 2>/dev/null || VBUS_NODE=charge_voltage
if [ -n "$VBUS_NODE" ]; then
	volt=$(rd "$CHARGER_DIR/$VBUS_NODE")
	[ "$volt" -gt 0 ] 2>/dev/null || volt=''
else
	volt=x
fi
case "$sw" in 0|1) ;; *) volt='';; esac
mode_now=$(rd "$MODE_FILE")
[ -z "$mode_now" ] && mode_now=wire

case "$bstat" in
  Charging) zaryad="заряжается";;
  Full) zaryad="заряжена полностью";;
  *) zaryad="не заряжается";;
esac
case "$mode_now" in
  wire|home) mname="Дом (${WIRE_LO}–${WIRE_HI}%)";;
  street)
    if [ "$STREET_HI" -ge 100 ]; then
      mname="Улица (до 100%)"
    else
      mname="Улица (${STREET_LO}–${STREET_HI}%)"
    fi
    ;;
  *) mname="Без лимита (до 100%)";;
esac

set_mode() {
  m=$1
  echo "$m" > "$MODE_FILE" 2>/dev/null || { echo "Не получилось сохранить режим."; exit 1; }
  if [ -n "$volt" ] && [ -n "$cap" ]; then
    case "$m" in
      wire) hi=$WIRE_HI; lo=$WIRE_LO;;
      street) hi=$STREET_HI; lo=$STREET_LO;;
      off) hi=101; lo=0;;
    esac
    if [ -z "$temp" ] || ! [ "$temp" -lt "$TEMP_STOP" ] 2>/dev/null; then
      if [ -n "$temp" ] && [ "$temp" -ge "$TEMP_STOP" ] 2>/dev/null; then
        [ "$sw" != 1 ] || echo 0 > "$SWITCH" || { echo 'Не удалось отключить зарядку.'; exit 1; }
        [ "$(rd "$SWITCH")" = 0 ] || { echo 'Отключение зарядки не подтверждено.'; exit 1; }
        log "термозащита: режим=$m кап=$cap темп=$temp"
        echo 'Режим сохранён. Зарядка заблокирована из-за высокой температуры аккумулятора.'
      else
        echo 'Режим сохранён. Температура неизвестна, переключатель не изменён.'
      fi
      exit 0
    elif [ "$m" = "off" ] || [ "$hi" -ge 100 ]; then
      if [ "$sw" = "0" ]; then
        echo 1 > "$SWITCH" 2>/dev/null && log "режим $m (до 100%): switch=1"
      fi
    elif [ "$cap" -ge "$hi" ]; then
      if [ "$sw" != "0" ]; then
        echo 0 > "$SWITCH" 2>/dev/null && log "кап=$cap >= $hi: switch=0"
      fi
    elif [ "$cap" -le "$lo" ]; then
      if [ "$sw" = "0" ]; then
        echo 1 > "$SWITCH" 2>/dev/null && log "кап=$cap <= $lo: switch=1"
      fi
    fi
  fi
  log "режим=$m кап=$cap темп=$temp switch=$sw"
  case "$m" in
    wire) echo "Режим Дом: заряд ограничен полосой ${WIRE_LO}–${WIRE_HI} процентов. Сейчас ${cap} процентов.";;
    street)
      if [ "$STREET_HI" -ge 100 ]; then
        echo "Режим Улица: заряжаю до 100 процентов. Сейчас ${cap} процентов."
      else
        echo "Режим Улица: заряжаю до ${STREET_HI} процентов. Сейчас ${cap} процентов."
      fi
      ;;
    off) echo "Лимит снят: заряжаю до ста процентов. Сейчас ${cap} процентов.";;
  esac
  if [ -z "$volt" ]; then
    echo "Кабель не подключён, лимит применю при подключении."
  fi
  exit 0
}

case "$1" in
  home|wire) set_mode wire;;
  street|off) set_mode "$1";;
  status)
    echo "Режим батареи: $mname, заряд $cap процентов, $zaryad.";;
  *)
    echo "Не понял режим. Скажи: режим дом, режим улица, или статус батареи.";;
esac
exit 0
