// battery-guard — хранитель режимов заряда встроенного АКБ Яндекс Станции
// Стрит (Mango) и совместимых устройств с зарядным контроллером IP2366 и
// топливомером CW2217.
//
// Железо (проверено вживую 21.12.2026 на Стрит): драйверы ядра отдают
// управление и телеметрию через sysfs:
//
//	<charger_dir>/<switch_node>   (1=зарядка включена, 0=выключена)
//	<battery_dir>/capacity        (% заряда)
//	<battery_dir>/temp            (в десятых долях °C)
//	<battery_dir>/status
//
// Пути настраиваются в guard.conf — для адаптации под другие устройства с
// аналогичными sysfs-узлами зарядного контроллера.
//
// ВАЖНО: у IP2366 нет отдельного power path — при выключенном заряде система
// питается от батареи (~−120 мА). Поэтому режимы работают как неглубокое
// циклирование в полосе гистерезиса (например 45–50%): заряд никогда не
// превышает верхний порог, а неглубокие циклы при ~50% SOC — самый щадящий
// режим для лития (сравните с постоянным стоянием на 100%).
//
// Режимы (файл режимов — первая строка -mode-file):
//
//	off    — без лимита (заряд до 100%)
//	wire   — «на проводе»: стоп при ≥ wire_hi, возобновление при ≤ wire_lo
//	         (режим по умолчанию)
//	street — «улица»: стоп при ≥ street_hi, возобновление при ≤ street_lo
//
// Температурная защита: пауза заряда при ≥ temp_stop (в десятых долях °C).
// Контроллер без VBUS не отвечает (чтения падают) — без кабеля демон только
// ведёт журнал пульса.
package main

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

// version подставляется через -ldflags "-X main.version=...".
var version = "dev"

const heartbeat = 40 // тиков между периодическими записями в журнал

// Config — параметры работы демона (читается из guard.conf).
type Config struct {
	ChargerDir string
	BatteryDir string
	SwitchNode string
	VbusNode   string // узел определения кабеля; пусто = не проверять
	WireHi     int
	WireLo     int
	StreetHi   int
	StreetLo   int
	TempStop   int // в десятых долях °C
	Interval   time.Duration
}

// DefaultConfig — значения по умолчанию (полоса гистерезиса 5%).
func DefaultConfig() Config {
	return Config{
		ChargerDir: "/sys/class/ip2366_cls/ip2366_charger",
		BatteryDir: "/sys/class/power_supply/battery",
		SwitchNode: "switch_charge",
		VbusNode:   "charge_voltage",
		WireHi:     50,
		WireLo:     45,
		StreetHi:   90,
		StreetLo:   85,
		TempStop:   450,
		Interval:   45 * time.Second,
	}
}

// LoadConfig читает файл настроек (формат key=value, # — комментарий).
// Missing-файл не ошибка: возвращаются значения по умолчанию.
func LoadConfig(path string) (Config, error) {
	cfg := DefaultConfig()
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg, nil
		}
		return cfg, err
	}
	for i, line := range strings.Split(string(data), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			return cfg, fmt.Errorf("%s:%d: ожидается формат key=value", path, i+1)
		}
		key = strings.TrimSpace(key)
		value = strings.TrimSpace(value)
		bad := func(what string) error {
			return fmt.Errorf("%s:%d: %s: %q", path, i+1, what, value)
		}
		num := func() int {
			n, perr := strconv.Atoi(value)
			if perr != nil {
				// Невалидное значение — вернём через панику-ловушку ниже.
				return -1000000
			}
			return n
		}
		switch key {
		case "charger_dir":
			cfg.ChargerDir = value
		case "battery_dir":
			cfg.BatteryDir = value
		case "switch_node":
			cfg.SwitchNode = value
		case "vbus_node":
			cfg.VbusNode = value
		case "wire_hi":
			cfg.WireHi = num()
			if cfg.WireHi == -1000000 {
				return cfg, bad("wire_hi — ожидалось целое")
			}
		case "wire_lo":
			cfg.WireLo = num()
			if cfg.WireLo == -1000000 {
				return cfg, bad("wire_lo — ожидалось целое")
			}
		case "street_hi":
			cfg.StreetHi = num()
			if cfg.StreetHi == -1000000 {
				return cfg, bad("street_hi — ожидалось целое")
			}
		case "street_lo":
			cfg.StreetLo = num()
			if cfg.StreetLo == -1000000 {
				return cfg, bad("street_lo — ожидалось целое")
			}
		case "temp_stop":
			cfg.TempStop = num()
			if cfg.TempStop == -1000000 {
				return cfg, bad("temp_stop — ожидалось целое")
			}
		case "interval_sec":
			n := num()
			if n == -1000000 {
				return cfg, bad("interval_sec — ожидалось целое")
			}
			cfg.Interval = time.Duration(n) * time.Second
		default:
			return cfg, fmt.Errorf("%s:%d: неизвестный ключ %q", path, i+1, key)
		}
	}
	if cfg.WireLo < 0 || cfg.WireLo >= cfg.WireHi || cfg.WireHi > 100 {
		return cfg, fmt.Errorf("пороги wire: ожидалось 0 ≤ wire_lo < wire_hi ≤ 100 (получено %d..%d)", cfg.WireLo, cfg.WireHi)
	}
	if cfg.StreetLo < 0 || cfg.StreetLo >= cfg.StreetHi || cfg.StreetHi > 100 {
		return cfg, fmt.Errorf("пороги street: ожидалось 0 ≤ street_lo < street_hi ≤ 100 (получено %d..%d)", cfg.StreetLo, cfg.StreetHi)
	}
	if cfg.TempStop < 200 || cfg.TempStop > 800 {
		return cfg, fmt.Errorf("temp_stop: ожидалось 200..800 (в десятых долях °C, получено %d)", cfg.TempStop)
	}
	if cfg.Interval < 5*time.Second {
		return cfg, fmt.Errorf("interval_sec: минимум 5 секунд (получено %s)", cfg.Interval)
	}
	return cfg, nil
}

type mode struct {
	hi, lo int // порог останова / порог возобновления (%)
}

func readFile(p string) (string, error) {
	b, err := os.ReadFile(p)
	if err != nil {
		return "", err
	}
	return strings.TrimSpace(string(b)), nil
}

func readInt(p string) (int, error) {
	s, err := readFile(p)
	if err != nil {
		return 0, err
	}
	return strconv.Atoi(s)
}

func main() {
	configPath := flag.String("config", "/data/opt/battery-guard/guard.conf", "файл настроек (guard.conf)")
	modeFile := flag.String("mode-file", "/data/opt/battery-guard/mode", "файл режима заряда (wire|street|off)")
	logPath := flag.String("log", "/data/opt/battery-guard/guard.log", "файл журнала")
	interval := flag.Duration("interval", 0, "переопределить interval_sec из guard.conf")
	once := flag.Bool("once", false, "одна проверка и выход")
	dryRun := flag.Bool("dry-run", false, "не писать в switch-узел, только журнал")
	verbose := flag.Bool("verbose", true, "дублировать журнал в stdout")
	flag.Parse()

	cfg, err := LoadConfig(*configPath)
	if err != nil {
		fmt.Fprintln(os.Stderr, "ошибка конфигурации:", err)
		os.Exit(1)
	}
	if *interval > 0 {
		cfg.Interval = *interval
	}
	switchPath := filepath.Join(cfg.ChargerDir, cfg.SwitchNode)

	logf := func(format string, a ...any) {
		line := fmt.Sprintf("%s battery-guard: %s", time.Now().UTC().Format("2006-01-02 15:04:05"), fmt.Sprintf(format, a...))
		if f, oerr := os.OpenFile(*logPath, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644); oerr == nil {
			f.WriteString(line + "\n")
			f.Close()
		}
		if *verbose {
			fmt.Println(line)
		}
	}

	modes := map[string]mode{
		"off":    {101, -1},
		"wire":   {cfg.WireHi, cfg.WireLo},
		"street": {cfg.StreetHi, cfg.StreetLo},
	}

	tick := 0
	lastMode := ""
	for {
		tick++
		mname, rerr := readFile(*modeFile)
		if rerr != nil || mname == "" {
			mname = "wire" // режим по умолчанию: колонка преимущественно стоит на кабеле
		}
		if _, ok := modes[mname]; !ok {
			logf("неизвестный режим %q в %s — считаю off", mname, *modeFile)
			mname = "off"
		}
		if mname != lastMode {
			if lastMode == "" {
				logf("старт: режим=%s версия=%s", mname, version)
			} else {
				logf("смена режима: %s -> %s", lastMode, mname)
			}
			lastMode = mname
		}
		m := modes[mname]

		cap, capErr := readInt(filepath.Join(cfg.BatteryDir, "capacity"))
		temp, _ := readInt(filepath.Join(cfg.BatteryDir, "temp"))
		status, _ := readFile(filepath.Join(cfg.BatteryDir, "status"))
		sw, swErr := readInt(switchPath)
		voltOk := true
		if cfg.VbusNode != "" {
			if _, verr := readInt(filepath.Join(cfg.ChargerDir, cfg.VbusNode)); verr != nil {
				voltOk = false
			}
		}

		switch {
		case capErr != nil:
			logf("ёмкость батареи недоступна: %v", capErr)
		case !voltOk || swErr != nil:
			// Контроллер обесточен (нет VBUS) — заряд физически невозможен.
			if tick%heartbeat == 1 {
				logf("пульс: режим=%s кап=%d темп=%.1f статус=%s — контроллер офлайн (нет кабеля?), пропуск", mname, cap, float64(temp)/10, status)
			}
		default:
			desired, reason := sw, "удержание"
			switch {
			case temp >= cfg.TempStop:
				desired, reason = 0, fmt.Sprintf("термозащита %.1f°C", float64(temp)/10)
			case mname == "off":
				desired, reason = 1, "режим off: без лимита"
			case cap >= m.hi:
				desired, reason = 0, fmt.Sprintf("кап %d ≥ %d", cap, m.hi)
			case cap <= m.lo:
				desired, reason = 1, fmt.Sprintf("кап %d ≤ %d", cap, m.lo)
			}
			if desired != sw {
				if *dryRun {
					logf("[dry-run] режим=%s кап=%d темп=%.1f switch %d→%d (%s)", mname, cap, float64(temp)/10, sw, desired, reason)
				} else if werr := os.WriteFile(switchPath, []byte(strconv.Itoa(desired)), 0o644); werr != nil {
					logf("запись %s не удалась: %v", switchPath, werr)
				} else {
					logf("режим=%s кап=%d темп=%.1f switch %d→%d (%s)", mname, cap, float64(temp)/10, sw, desired, reason)
				}
			} else if tick%heartbeat == 1 {
				logf("пульс: режим=%s кап=%d темп=%.1f статус=%s switch=%d", mname, cap, float64(temp)/10, status, sw)
			}
		}
		if *once {
			return
		}
		time.Sleep(cfg.Interval)
	}
}
