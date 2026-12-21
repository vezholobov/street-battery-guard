#!/bin/sh
# mode.sh — режимы заряда АКБ (street-battery-guard): wire|street|off|status.
# stdout — текст для голосовой озвучки (exec-правила бриджей);
# журнал — guard.log рядом с конфигом.
#
# Пороги берутся из guard.conf (те же, что у демона battery-guard); при
# отсутствии конфига — значения по умолчанию (wire 50/45, street 90/85).
#
# Семантика switch-узла (проверено вживую 21.12.2026, IP2366): 1=зарядка
# включена, 0=выключена. У контроллера нет power path: при выключенном
# заряде система питается от батареи, поэтому режимы работают неглубоким
# циклированием в полосе порогов (то же делает демон battery-guard — здесь
# только немедленное применение и озвучка статуса).
DIR=$(dirname "$0")
CONF=$DIR/guard.conf
MODE_FILE=$DIR/mode
LOG=$DIR/guard.log

# Значения по умолчанию (совпадают с DefaultConfig демона).
DEF_CHARGER=/sys/class/ip2366_cls/ip2366_charger
DEF_BATTERY=/sys/class/power_supply/battery
DEF_SWITCH=***
CONF=$CONF
DEF_WIRE_HI=50
DEF_WIRE_LO=45
DEF_STREET_HI=90
DEF_STREET_LO=85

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
if [ -n "$VBUS_NODE" ]; then
	volt=$(rd "$CHARGER_DIR/$VBUS_NODE")
else
	volt=x
fi
mode_now=$(rd "$MODE_FILE")
[ -z "$mode_now" ] && mode_now=wire

case "$bstat" in
  Charging) zaryad="заряжается";;
  Full) zaryad="заряжена полностью";;
  *) zaryad="не заряжается";;
esac
case "$mode_now" in
  wire) mname="на проводе";;
  street) mname="улица";;
  *) mname="обычный";;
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
    if [ "$cap" -ge "$hi" ]; then
      if [ "$sw" != "0" ]; then
        echo 0 > "$SWITCH" 2>/dev/null && log "кап=$cap >= $hi: switch=0"
      fi
    elif [ "$m" = "off" ]; then
      if [ "$sw" = "0" ]; then
        echo 1 > "$SWITCH" 2>/dev/null && log "режим off: switch=1"
      fi
    elif [ "$cap" -le "$lo" ]; then
      if [ "$sw" = "0" ]; then
        echo 1 > "$SWITCH" 2>/dev/null && log "кап=$cap <= $lo: switch=1"
      fi
    fi
  fi
  log "режим=$m кап=$cap темп=$temp switch=$sw"
  case "$m" in
    wire) echo "Режим на проводе: заряд ограничен $WIRE_HI процентами. Сейчас $cap процентов.";;
    street) echo "Режим улица: заряжаю до $STREET_HI процентов. Сейчас $cap процентов.";;
    off) echo "Лимит снят: заряжаю до ста процентов. Сейчас $cap процентов.";;
  esac
  if [ -z "$volt" ]; then
    echo "Кабель не подключён, лимит применю при подключении."
  fi
  exit 0
}

case "$1" in
  wire|street|off) set_mode "$1";;
  status)
    echo "Режим батареи: $mname, заряд $cap процентов, $zaryad.";;
  *)
    echo "Не понял режим. Скажи: режим на проводе, режим улица, или статус батареи.";;
esac
exit 0