//! battery-guard — хранитель режимов заряда встроенного АКБ Яндекс Станции
//! Стрит (Mango) и совместимых устройств с зарядным контроллером IP2366 и
//! топливомером CW2217.
//!
//! Общее ядро для автономного демона `battery-guard` и плагина YaJarvis `plugin`.

pub mod alerts;
pub mod json;

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Версия подставляется из Cargo.toml (плюс патчится через BGUARD_VERSION).
pub const VERSION: &str = match option_env!("BGUARD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Тиков между периодическими записями «пульса» в журнал.
pub const HEARTBEAT: u64 = 40;

/// Порог ротации журнала (байт).
pub const LOG_MAX_BYTES: u64 = 512 * 1024;

// ---------------------------------------------------------------------------
// Конфигурация
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub charger_dir: String,
    pub battery_dir: String,
    pub switch_node: String,
    pub vbus_node: String, // пусто = не проверять VBUS
    pub wire_hi: i32,
    pub wire_lo: i32,
    pub street_hi: i32,
    pub street_lo: i32,
    pub temp_stop: i32, // в десятых долях °C
    pub interval: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            charger_dir: "/sys/class/ip2366_cls/ip2366_charger".into(),
            battery_dir: "/sys/class/power_supply/battery".into(),
            switch_node: "switch_charge".into(),
            vbus_node: "charge_voltage".into(),
            wire_hi: 50,
            wire_lo: 45,
            street_hi: 95,
            street_lo: 90,
            temp_stop: 450,
            interval: Duration::from_secs(45),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.wire_lo < 0 || self.wire_lo >= self.wire_hi || self.wire_hi > 100 {
            return Err(format!(
                "пороги wire: ожидалось 0 ≤ wire_lo < wire_hi ≤ 100 (получено {}..{})",
                self.wire_lo, self.wire_hi
            ));
        }
        if self.street_lo < 0 || self.street_lo >= self.street_hi || self.street_hi > 100 {
            return Err(format!(
                "пороги street: ожидалось 0 ≤ street_lo < street_hi ≤ 100 (получено {}..{})",
                self.street_lo, self.street_hi
            ));
        }
        if self.temp_stop < 200 || self.temp_stop > 800 {
            return Err(format!(
                "temp_stop: ожидалось 200..800 (в десятых долях °C, получено {})",
                self.temp_stop
            ));
        }
        if self.interval < Duration::from_secs(5) {
            return Err(format!(
                "interval_sec: минимум 5 секунд (получено {}s)",
                self.interval.as_secs()
            ));
        }
        Ok(())
    }

    pub fn to_conf_text(&self) -> String {
        format!(
            "# Настройка работы АКБ — street-battery-guard.\n\
             charger_dir={}\n\
             battery_dir={}\n\
             switch_node={}\n\
             vbus_node={}\n\
             wire_hi={}\n\
             wire_lo={}\n\
             street_hi={}\n\
             street_lo={}\n\
             temp_stop={}\n\
             interval_sec={}\n",
            self.charger_dir,
            self.battery_dir,
            self.switch_node,
            self.vbus_node,
            self.wire_hi,
            self.wire_lo,
            self.street_hi,
            self.street_lo,
            self.temp_stop,
            self.interval.as_secs(),
        )
    }
}

/// Читает файл настроек (key=value, # — комментарий). Отсутствие файла —
/// не ошибка: возвращаются значения по умолчанию.
pub fn load_config(path: &str) -> Result<Config, String> {
    let mut cfg = Config::default();
    let data = match fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
        Err(e) => return Err(format!("{path}: {e}")),
    };
    for (i, line) in data.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some(kv) => kv,
            None => return Err(format!("{path}:{}: ожидается формат key=value", i + 1)),
        };
        let key = key.trim();
        let value = value.trim();
        let bad = |what: &str| format!("{path}:{}: {what}: \"{value}\"", i + 1);
        let parse_i =
            |what: &str| -> Result<i32, String> { value.parse::<i32>().map_err(|_| bad(what)) };
        match key {
            "charger_dir" => cfg.charger_dir = value.to_string(),
            "battery_dir" => cfg.battery_dir = value.to_string(),
            "switch_node" => cfg.switch_node = value.to_string(),
            "vbus_node" => cfg.vbus_node = value.to_string(),
            "wire_hi" | "home_hi" => cfg.wire_hi = parse_i("wire_hi — ожидалось целое")?,
            "wire_lo" | "home_lo" => cfg.wire_lo = parse_i("wire_lo — ожидалось целое")?,
            "street_hi" => cfg.street_hi = parse_i("street_hi — ожидалось целое")?,
            "street_lo" => cfg.street_lo = parse_i("street_lo — ожидалось целое")?,
            "temp_stop" => cfg.temp_stop = parse_i("temp_stop — ожидалось целое")?,
            "interval_sec" => {
                let n = parse_i("interval_sec — ожидалось целое")?;
                if n < 5 {
                    return Err(format!("interval_sec: минимум 5 секунд (получено {n})"));
                }
                cfg.interval = Duration::from_secs(n as u64);
            }
            _ => return Err(format!("{path}:{}: неизвестный ключ \"{key}\"", i + 1)),
        }
    }
    cfg.validate()?;
    Ok(cfg)
}

/// Не открываем существующий временный файл и не обрезаем старый конфиг при сбое.
pub fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    if path.is_symlink() {
        return Err(format!("{}: символьная ссылка", path.display()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), now_unix()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let res = f
        .write_all(content.as_bytes())
        .and_then(|_| f.sync_all())
        .and_then(|_| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("{}: {e}", path.display()))
}

pub fn write_config(path: &Path, cfg: &Config) -> Result<(), String> {
    cfg.validate()?;
    write_atomic(path, &cfg.to_conf_text())
}

// ---------------------------------------------------------------------------
// Логика режимов
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// «Дом» / «на проводе» — ограничение заряда полосой (по умолчанию 45–50%).
    Wire,
    /// «Улица» — полоса 90–95% по умолчанию, опционально до 100%.
    Street,
    /// Без ограничения (заряд до 100%).
    Off,
}

impl Mode {
    pub fn parse(name: &str) -> Option<Mode> {
        let lower = name.trim().to_lowercase();
        match lower.as_str() {
            "wire" | "home" | "дом" | "дома" | "домашний" | "на проводе" | "провод" | "кабель" => {
                Some(Mode::Wire)
            }
            "street" | "улица" | "на улицу" | "уличный" => Some(Mode::Street),
            "макс"
            | "максимум"
            | "полный"
            | "100"
            | "off"
            | "выкл"
            | "выключен"
            | "без лимита"
            | "без ограничения"
            | "обычный" => Some(Mode::Off),
            _ => None,
        }
    }

    /// Каноническое имя для файла режима (совместимо с v1.0/v2.0 и mode.sh).
    pub fn name(self) -> &'static str {
        match self {
            Mode::Wire => "wire",
            Mode::Street => "street",
            Mode::Off => "off",
        }
    }

    /// Короткое русское название режима для голоса и интерфейса.
    pub fn ru_name(self) -> &'static str {
        match self {
            Mode::Wire => "Дом",
            Mode::Street => "Улица",
            Mode::Off => "Без лимита",
        }
    }

    /// Русское описание режима с активными порогами.
    pub fn ru_desc(self, cfg: &Config) -> String {
        match self {
            Mode::Wire => format!("Дом ({}–{}%)", cfg.wire_lo, cfg.wire_hi),
            Mode::Street => {
                if cfg.street_hi >= 100 {
                    "Улица (до 100%)".to_string()
                } else {
                    format!("Улица ({}–{}%)", cfg.street_lo, cfg.street_hi)
                }
            }
            Mode::Off => "Без лимита (до 100%)".to_string(),
        }
    }

    pub fn thresholds(self, cfg: &Config) -> (i32, i32) {
        match self {
            Mode::Wire => (cfg.wire_hi, cfg.wire_lo),
            Mode::Street => (cfg.street_hi, cfg.street_lo),
            Mode::Off => (101, -1),
        }
    }
}

/// Читает текущий режим из файла (при отсутствии или ошибке — безопасный `Mode::Wire`).
pub fn read_mode(path: &Path) -> Mode {
    let raw = read_str(path).unwrap_or_default();
    if raw.is_empty() {
        return Mode::Wire;
    }
    Mode::parse(&raw).unwrap_or(Mode::Wire)
}

/// Решение по одному тику: (желаемое состояние switch, причина).
///
/// Порядок приоритетов: термозащита → off → полный заряд (hi ≥ 100) →
/// верхний порог → нижний порог → удержание.
pub fn decide(mode: Mode, cap: i32, temp: Option<i32>, sw: i32, cfg: &Config) -> (i32, String) {
    if let Some(t) = temp {
        if t >= cfg.temp_stop {
            return (0, format!("термозащита {:.1}°C", t as f64 / 10.0));
        }
    } else {
        // Не снимать уже установленную тепловую блокировку при сбое датчика.
        return (sw, "температура неизвестна: сохраняю состояние".into());
    }
    if mode == Mode::Off {
        return (1, "режим off: без лимита".to_string());
    }
    let (hi, lo) = mode.thresholds(cfg);
    if hi >= 100 {
        return (1, format!("режим {}: заряд до 100%", mode.name()));
    }
    if cap >= hi {
        return (0, format!("кап {cap} ≥ {hi}"));
    }
    if cap <= lo {
        return (1, format!("кап {cap} ≤ {lo}"));
    }
    (sw, "удержание".to_string())
}

// ---------------------------------------------------------------------------
// Снимок состояния батареи и немедленное применение режима
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BatterySnapshot {
    pub capacity: Result<i32, String>,
    pub temp_tenths: Option<i32>,
    pub current_ua: Option<i32>,
    pub voltage_uv: Option<i32>,
    pub usb_volts: Option<i32>,
    pub status: String,
    pub switch_charge: Option<i32>,
    pub cable_connected: bool,
}

impl BatterySnapshot {
    pub fn read(cfg: &Config) -> Self {
        let bat = Path::new(&cfg.battery_dir);
        let chg = Path::new(&cfg.charger_dir);
        let capacity = read_int(&bat.join("capacity"));
        let temp_tenths = read_int(&bat.join("temp")).ok();
        let status = read_str(&bat.join("status")).unwrap_or_default();
        let switch_charge = read_int(&chg.join(&cfg.switch_node)).ok();
        let vbus = if cfg.vbus_node.is_empty() {
            None
        } else {
            read_int(&chg.join(&cfg.vbus_node)).ok()
        };
        let cable_connected = (cfg.vbus_node.is_empty() || vbus.is_some_and(|v| v > 0))
            && matches!(switch_charge, Some(0 | 1));
        // power_supply отдаёт микроамперы и микровольты. У IP2366 charge_voltage
        // относится к USB и измеряется в вольтах, не к пакету элементов.
        BatterySnapshot {
            capacity,
            temp_tenths,
            current_ua: read_int(&bat.join("current_now")).ok(),
            voltage_uv: read_int(&bat.join("voltage_now")).ok().filter(|v| *v > 0),
            usb_volts: vbus.filter(|v| cfg.vbus_node == "charge_voltage" && (0..=48).contains(v)),
            status,
            switch_charge,
            cable_connected,
        }
    }

    pub fn charging_ru(&self) -> &'static str {
        if self.cable_connected && self.switch_charge == Some(0) {
            return "зарядка на паузе";
        }
        match self.status.as_str() {
            "Full" => "заряжена полностью",
            _ if self.current_ua.is_some_and(|i| i < 0) => "разряжается",
            "Charging" => "заряжается",
            "Discharging" => "разряжается",
            "Not charging" => "не заряжается",
            _ => "состояние зарядки неизвестно",
        }
    }

    /// Снимок для панели и голосовых запросов. Недоступный датчик не равен нулю.
    pub fn format_status_ru(&self, mode: Mode, cfg: &Config) -> String {
        let cap = self
            .capacity
            .as_ref()
            .map(|n| format!("{n}%"))
            .unwrap_or_else(|_| "нет данных".into());
        let measure = |value: Option<String>| value.unwrap_or_else(|| "нет данных".into());
        let temp = measure(
            self.temp_tenths
                .map(|t| format!("{:.1} °C", t as f64 / 10.0)),
        );
        let current = measure(self.current_ua.map(|i| match i {
            0 => "0 мА".into(),
            _ if i % 1000 == 0 => format!("{:+} мА", i / 1000),
            _ => format!("{:+.3} мА", i as f64 / 1000.0),
        }));
        let voltage = measure(
            self.voltage_uv
                .map(|v| format!("{:.3} В", v as f64 / 1_000_000.0)),
        );
        let usb = measure(self.usb_volts.map(|v| format!("{v} В")));
        let mut out = format!("АКБ: {cap}, {}. Режим «{}».\nТемпература: {temp} (порог {:.1} °C).\nТок АКБ: {current}. Напряжение АКБ: {voltage}. Вход USB: {usb}.", self.charging_ru(),mode.ru_desc(cfg),cfg.temp_stop as f64/10.0);
        if self.temp_tenths.is_some_and(|t| t >= cfg.temp_stop) && self.cable_connected {
            if self.switch_charge == Some(0) {
                out.push_str("\nЗарядка заблокирована из-за высокой температуры по датчику АКБ. Дайте колонке остыть.");
            } else {
                out.push_str(
                    "\nВысокая температура по датчику АКБ. Отключение зарядки не подтверждено.",
                );
            }
        }
        out
    }
}

/// Сохраняет выбранный режим в `mode_file` и немедленно применяет `switch_charge`
/// при подключённом кабеле. Возвращает текст для озвучки/интерфейса.
pub fn apply_mode_now(
    mode: Mode,
    mode_file: &Path,
    cfg: &Config,
    dry_run: bool,
) -> Result<String, String> {
    write_atomic(mode_file, &format!("{}\n", mode.name()))?;
    let snap = BatterySnapshot::read(cfg);
    let mut thermal_blocked = false;

    if snap.cable_connected {
        if let (Ok(cap), Some(sw)) = (&snap.capacity, snap.switch_charge) {
            let (desired, reason) = decide(mode, *cap, snap.temp_tenths, sw, cfg);
            if reason.contains("термозащита") {
                thermal_blocked = true;
            }
            if desired != sw && !dry_run {
                let switch_path = Path::new(&cfg.charger_dir).join(&cfg.switch_node);
                fs::write(&switch_path, desired.to_string())
                    .map_err(|e| format!("Режим сохранён, но не удалось изменить зарядку: {e}"))?;
                if read_int(&switch_path).ok() != Some(desired) {
                    return Err(
                        "Режим сохранён, но контроллер не подтвердил переключение зарядки.".into(),
                    );
                }
            }
        }
    }

    let mut msg = match mode {
        Mode::Wire => format!(
            "Включил режим «Дом»: заряд ограничен полосой {}–{}%.",
            cfg.wire_lo, cfg.wire_hi
        ),
        Mode::Street => {
            if cfg.street_hi >= 100 {
                "Включил режим «Улица»: заряд до 100%.".to_string()
            } else {
                format!(
                    "Включил режим «Улица»: заряд до {}% (гистерезис {}–{}%).",
                    cfg.street_hi, cfg.street_lo, cfg.street_hi
                )
            }
        }
        Mode::Off => "Ограничение заряда снято: заряд до 100%.".to_string(),
    };

    if let Ok(cap) = snap.capacity {
        msg.push_str(&format!(" Сейчас {cap}%."));
    }
    if thermal_blocked {
        if let Some(t) = snap.temp_tenths {
            msg.push_str(&format!(
                " Зарядка пока на паузе из-за температуры {:.1}°C.",
                t as f64 / 10.0
            ));
        }
    } else if !snap.cable_connected {
        msg.push_str(" Кабель сейчас не подключён — применю сразу при подключении питания.");
    }
    Ok(msg)
}

/// Проверяет, запущен ли отдельный автономный демон `battery-guard` (через `/proc`),
/// чтобы плагин YaJarvis не конфликтовал с ним на фоновых тиках.
pub fn standalone_daemon_running() -> bool {
    let my_pid = std::process::id();
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = fs::read_to_string(&comm_path) {
            if comm.trim() == "battery-guard" && fs::read_link(entry.path().join("exe")).is_ok() {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Время, журнал и чтение sysfs
// ---------------------------------------------------------------------------

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC-метка «YYYY-MM-DD HH:MM:SS» без внешних зависимостей.
pub fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Дни от 1970-01-01 → (год, месяц, день); алгоритм Говарда Хиннанта.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub struct Logger {
    pub path: String,
    pub verbose: bool,
}

impl Logger {
    /// Дописывает строку в журнал; при превышении порога — ротация в .1.
    pub fn log(&self, msg: &str) {
        if let Ok(md) = fs::metadata(&self.path) {
            if md.len() >= LOG_MAX_BYTES {
                let _ = fs::rename(&self.path, format!("{}.1", self.path));
            }
        }
        let line = format!("{} battery-guard: {}\n", format_utc(now_unix()), msg);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = f.write_all(line.as_bytes());
        }
        if self.verbose {
            print!("{line}");
            let _ = std::io::stdout().flush();
        }
    }
}

pub fn read_str(p: &Path) -> Result<String, String> {
    fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{}: {e}", p.display()))
}

pub fn read_int(p: &Path) -> Result<i32, String> {
    let s = read_str(p)?;
    s.parse::<i32>()
        .map_err(|e| format!("{}: {e}", p.display()))
}

// ---------------------------------------------------------------------------
// Тесты
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn civil_dates() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13:20");
        assert_eq!(format_utc(1_796_000_000), "2026-11-30 00:53:20");
    }

    #[test]
    fn decide_home_and_street() {
        let mut c = cfg();
        // Дом (45–50%)
        assert_eq!(decide(Mode::Wire, 52, Some(350), 1, &c).0, 0);
        assert_eq!(decide(Mode::Wire, 50, Some(350), 1, &c).0, 0);
        assert_eq!(decide(Mode::Wire, 45, Some(350), 0, &c).0, 1);
        assert_eq!(decide(Mode::Wire, 47, Some(350), 0, &c).0, 0);
        assert_eq!(decide(Mode::Wire, 47, Some(350), 1, &c).0, 1);

        assert_eq!(decide(Mode::Street, 95, Some(350), 1, &c).0, 0);
        assert_eq!(decide(Mode::Street, 92, Some(350), 0, &c).0, 0);
        assert_eq!(decide(Mode::Street, 90, Some(350), 0, &c).0, 1);
        c.street_hi = 100;
        // При явном выборе 100% зарядка не ограничена по уровню.
        assert_eq!(decide(Mode::Street, 48, Some(350), 0, &c).0, 1);
        assert_eq!(decide(Mode::Street, 97, Some(350), 0, &c).0, 1);
        assert_eq!(decide(Mode::Street, 100, Some(350), 0, &c).0, 1);

        // Кастомный порог улицы < 100% (например 90/85): гистерезис
        c.street_hi = 90;
        c.street_lo = 85;
        assert_eq!(decide(Mode::Street, 89, Some(350), 1, &c).0, 1);
        assert_eq!(decide(Mode::Street, 90, Some(350), 1, &c).0, 0);
        assert_eq!(decide(Mode::Street, 85, Some(350), 0, &c).0, 1);
    }

    #[test]
    fn decide_temp_has_priority() {
        let c = cfg();
        assert_eq!(decide(Mode::Off, 20, Some(450), 1, &c).0, 0);
        assert!(decide(Mode::Off, 20, Some(450), 1, &c)
            .1
            .contains("термозащита"));
        assert_eq!(decide(Mode::Street, 20, Some(450), 1, &c).0, 0);
        assert_eq!(decide(Mode::Off, 20, Some(449), 0, &c).0, 1);
        assert_eq!(decide(Mode::Wire, 45, None, 0, &c).0, 0);
        assert_eq!(decide(Mode::Off, 4, None, 0, &c).0, 0);
        assert_eq!(decide(Mode::Off, 4, Some(449), 0, &c).0, 1);
        assert_eq!(decide(Mode::Off, 4, Some(450), 1, &c).0, 0);
    }

    #[test]
    fn mode_aliases() {
        assert_eq!(Mode::parse("home"), Some(Mode::Wire));
        assert_eq!(Mode::parse("wire"), Some(Mode::Wire));
        assert_eq!(Mode::parse("Дом"), Some(Mode::Wire));
        assert_eq!(Mode::parse("на проводе"), Some(Mode::Wire));
        assert_eq!(Mode::parse("street"), Some(Mode::Street));
        assert_eq!(Mode::parse("Улица"), Some(Mode::Street));
        assert_eq!(Mode::parse("off"), Some(Mode::Off));
        assert_eq!(Mode::parse("bogus"), None);
    }

    #[test]
    fn config_roundtrip_and_apply_mode() {
        let dir = std::env::temp_dir().join(format!("bg-lib-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bat = dir.join("bat");
        let chg = dir.join("chg");
        fs::create_dir_all(&bat).unwrap();
        fs::create_dir_all(&chg).unwrap();
        fs::write(bat.join("capacity"), "62\n").unwrap();
        fs::write(bat.join("temp"), "365\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        fs::write(chg.join("switch_charge"), "0\n").unwrap();
        fs::write(chg.join("charge_voltage"), "5\n").unwrap();

        let c = Config {
            battery_dir: bat.to_string_lossy().into(),
            charger_dir: chg.to_string_lossy().into(),
            ..Config::default()
        };
        let conf_path = dir.join("guard.conf");
        write_config(&conf_path, &c).unwrap();
        let loaded = load_config(conf_path.to_str().unwrap()).unwrap();
        assert_eq!(loaded, c);

        let mode_path = dir.join("mode");
        let reply = apply_mode_now(Mode::Street, &mode_path, &c, false).unwrap();
        assert!(reply.contains("Улица"));
        assert!(reply.contains("95%"));
        assert_eq!(fs::read_to_string(&mode_path).unwrap().trim(), "street");
        assert_eq!(
            fs::read_to_string(chg.join("switch_charge"))
                .unwrap()
                .trim(),
            "1"
        );

        let reply2 = apply_mode_now(Mode::Wire, &mode_path, &c, false).unwrap();
        assert!(reply2.contains("Дом"));
        assert!(reply2.contains("45–50%"));
        assert_eq!(fs::read_to_string(&mode_path).unwrap().trim(), "wire");
        assert_eq!(
            fs::read_to_string(chg.join("switch_charge"))
                .unwrap()
                .trim(),
            "0"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
