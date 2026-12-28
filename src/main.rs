//! battery-guard — хранитель режимов заряда встроенного АКБ Яндекс Станции
//! Стрит (Mango) и совместимых устройств с зарядным контроллером IP2366 и
//! топливомером CW2217.
//!
//! Железо (проверено вживую 21.12.2026 на Стрит): драйверы ядра отдают
//! управление и телеметрию через sysfs:
//!
//!   <charger_dir>/<switch_node>   (1=зарядка включена, 0=выключена)
//!   <battery_dir>/capacity        (% заряда)
//!   <battery_dir>/temp            (в десятых долях °C)
//!   <battery_dir>/status
//!
//! Пути настраиваются в guard.conf — для адаптации под другие устройства с
//! аналогичными sysfs-узлами зарядного контроллера.
//!
//! ВАЖНО: у IP2366 нет отдельного power path — при выключенном заряде система
//! питается от батареи (~−120 мА). Поэтому режимы работают как неглубокое
//! циклирование в полосе гистерезиса (например 45–50%): заряд никогда не
//! превышает верхний порог, а неглубокие циклы при ~50% SOC — самый щадящий
//! режим для лития (сравните с постоянным стоянием на 100%).
//!
//! Режимы (файл режимов — первая строка -mode-file):
//!
//!   off    — без лимита (заряд до 100%)
//!   wire   — «на проводе»: стоп при ≥ wire_hi, возобновление при ≤ wire_lo
//!            (режим по умолчанию)
//!   street — «улица»: стоп при ≥ street_hi, возобновление при ≤ street_lo
//!
//! Температурная защита: пауза заряда при ≥ temp_stop (в десятых долях °C).
//! Контроллер без VBUS не отвечает (чтения падают) — без кабеля демон только
//! ведёт журнал пульса.
//!
//! Версия 2.0 — полный перенос с Go на Rust (std-only, без внешних крейтов).
//! Что изменилось относительно v1.0:
//!   * неизвестный режим трактуется как wire (безопасный лимит), а не off;
//!   * guard.conf перечитывается на каждом тике (горячая правка без рестарта;
//!     при ошибке остаётся последний валидный конфиг);
//!   * ротация журнала guard.log → guard.log.1 (при > 512 КиБ);
//!   * запись switch-узла проверяется чтением обратно (в журнале видно, если
//!     драйвер не принял значение);
//!   * предупреждение в журнал при недоступном датчике температуры;
//!   * мягкий выход по SIGTERM/SIGINT;
//!   * троттлинг журнала при ошибках чтения capacity.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Версия подставляется из Cargo.toml (плюс патчится через BGUARD_VERSION).
const VERSION: &str = match option_env!("BGUARD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Тиков между периодическими записями «пульса» в журнал.
const HEARTBEAT: u64 = 40;

/// Порог ротации журнала (байт).
const LOG_MAX_BYTES: u64 = 512 * 1024;

/// Флаг мягкого завершения, выставляется обработчиком сигнала.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    unsafe {
        signal(2, on_signal as extern "C" fn(i32) as usize); // SIGINT
        signal(15, on_signal as extern "C" fn(i32) as usize); // SIGTERM
    }
}

// ---------------------------------------------------------------------------
// Конфигурация
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Config {
    charger_dir: String,
    battery_dir: String,
    switch_node: String,
    vbus_node: String, // пусто = не проверять VBUS
    wire_hi: i32,
    wire_lo: i32,
    street_hi: i32,
    street_lo: i32,
    temp_stop: i32, // в десятых долях °C
    interval: Duration,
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
            street_hi: 90,
            street_lo: 85,
            temp_stop: 450,
            interval: Duration::from_secs(45),
        }
    }
}

/// Читает файл настроек (key=value, # — комментарий). Отсутствие файла —
/// не ошибка: возвращаются значения по умолчанию.
fn load_config(path: &str) -> Result<Config, String> {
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
        let parse_i = |what: &str| -> Result<i32, String> {
            value.parse::<i32>().map_err(|_| bad(what))
        };
        match key {
            "charger_dir" => cfg.charger_dir = value.to_string(),
            "battery_dir" => cfg.battery_dir = value.to_string(),
            "switch_node" => cfg.switch_node = value.to_string(),
            "vbus_node" => cfg.vbus_node = value.to_string(),
            "wire_hi" => cfg.wire_hi = parse_i("wire_hi — ожидалось целое")?,
            "wire_lo" => cfg.wire_lo = parse_i("wire_lo — ожидалось целое")?,
            "street_hi" => cfg.street_hi = parse_i("street_hi — ожидалось целое")?,
            "street_lo" => cfg.street_lo = parse_i("street_lo — ожидалось целое")?,
            "temp_stop" => cfg.temp_stop = parse_i("temp_stop — ожидалось целое")?,
            "interval_sec" => {
                let n = parse_i("interval_sec — ожидалось целое")?;
                if n < 5 {
                    return Err(format!(
                        "interval_sec: минимум 5 секунд (получено {n})"
                    ));
                }
                cfg.interval = Duration::from_secs(n as u64);
            }
            _ => return Err(format!("{path}:{}: неизвестный ключ \"{key}\"", i + 1)),
        }
    }
    if cfg.wire_lo < 0 || cfg.wire_lo >= cfg.wire_hi || cfg.wire_hi > 100 {
        return Err(format!(
            "пороги wire: ожидалось 0 ≤ wire_lo < wire_hi ≤ 100 (получено {}..{})",
            cfg.wire_lo, cfg.wire_hi
        ));
    }
    if cfg.street_lo < 0 || cfg.street_lo >= cfg.street_hi || cfg.street_hi > 100 {
        return Err(format!(
            "пороги street: ожидалось 0 ≤ street_lo < street_hi ≤ 100 (получено {}..{})",
            cfg.street_lo, cfg.street_hi
        ));
    }
    if cfg.temp_stop < 200 || cfg.temp_stop > 800 {
        return Err(format!(
            "temp_stop: ожидалось 200..800 (в десятых долях °C, получено {})",
            cfg.temp_stop
        ));
    }
    if cfg.interval < Duration::from_secs(5) {
        return Err(format!(
            "interval_sec: минимум 5 секунд (получено {}s)",
            cfg.interval.as_secs()
        ));
    }
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Логика режимов
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Wire,
    Street,
    Off,
}

impl Mode {
    fn parse(name: &str) -> Option<Mode> {
        match name {
            "wire" => Some(Mode::Wire),
            "street" => Some(Mode::Street),
            "off" => Some(Mode::Off),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Wire => "wire",
            Mode::Street => "street",
            Mode::Off => "off",
        }
    }

    fn thresholds(self, cfg: &Config) -> (i32, i32) {
        match self {
            Mode::Wire => (cfg.wire_hi, cfg.wire_lo),
            Mode::Street => (cfg.street_hi, cfg.street_lo),
            // Для off границы не используются: ветка обрабатывается отдельно.
            Mode::Off => (101, -1),
        }
    }
}

/// Решение по одному тику: (желаемое состояние switch, причина).
///
/// Порядок как в v1.0: термозащита → off → верхний порог → нижний порог →
/// удержание. Возвращает текущее sw, если переключение не требуется.
fn decide(mode: Mode, cap: i32, temp: Option<i32>, sw: i32, cfg: &Config) -> (i32, String) {
    if let Some(t) = temp {
        if t >= cfg.temp_stop {
            return (0, format!("термозащита {:.1}°C", t as f64 / 10.0));
        }
    }
    if mode == Mode::Off {
        return (1, "режим off: без лимита".to_string());
    }
    let (hi, lo) = mode.thresholds(cfg);
    if cap >= hi {
        return (0, format!("кап {cap} ≥ {hi}"));
    }
    if cap <= lo {
        return (1, format!("кап {cap} ≤ {lo}"));
    }
    (sw, "удержание".to_string())
}

// ---------------------------------------------------------------------------
// Время и журнал
// ---------------------------------------------------------------------------

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC-метка «YYYY-MM-DD HH:MM:SS» без внешних зависимостей.
fn format_utc(secs: i64) -> String {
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

struct Logger {
    path: String,
    verbose: bool,
}

impl Logger {
    /// Дописывает строку в журнал; при превышении порога — ротация в .1.
    fn log(&self, msg: &str) {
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

// ---------------------------------------------------------------------------
// Чтение sysfs
// ---------------------------------------------------------------------------

fn read_str(p: &Path) -> Result<String, String> {
    fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{}: {e}", p.display()))
}

fn read_int(p: &Path) -> Result<i32, String> {
    let s = read_str(p)?;
    s.parse::<i32>()
        .map_err(|e| format!("{}: {e}", p.display()))
}

// ---------------------------------------------------------------------------
// Аргументы командной строки
// ---------------------------------------------------------------------------

struct Args {
    config: String,
    mode_file: String,
    log: String,
    interval: Option<Duration>,
    once: bool,
    dry_run: bool,
    verbose: bool,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            config: "/data/opt/battery-guard/guard.conf".into(),
            mode_file: "/data/opt/battery-guard/mode".into(),
            log: "/data/opt/battery-guard/guard.log".into(),
            interval: None,
            once: false,
            dry_run: false,
            verbose: true,
        }
    }
}

fn usage() -> String {
    format!(
        "battery-guard {VERSION} — хранитель режимов заряда АКБ (IP2366/CW2217)\n\
         \n\
         Использование: battery-guard [флаги]\n\
         \x20 -config PATH     файл настроек (по умолчанию /data/opt/battery-guard/guard.conf)\n\
         \x20 -mode-file PATH  файл режима wire|street|off (по умолчанию /data/opt/battery-guard/mode)\n\
         \x20 -log PATH        файл журнала (по умолчанию /data/opt/battery-guard/guard.log)\n\
         \x20 -interval DUR    переопределить interval_sec (например 45s)\n\
         \x20 -once            одна проверка и выход\n\
         \x20 -dry-run         не писать в switch-узел, только журнал\n\
         \x20 -verbose         дублировать журнал в stdout (по умолчанию true; -verbose=false — выкл)\n\
         \x20 -version         вывести версию и выйти\n"
    )
}

fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<u64>().ok().map(Duration::from_secs);
    }
    let idx = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let v: f64 = num.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    match unit {
        "ms" => Some(Duration::from_secs_f64(v / 1000.0)),
        "s" => Some(Duration::from_secs_f64(v)),
        "m" => Some(Duration::from_secs_f64(v * 60.0)),
        "h" => Some(Duration::from_secs_f64(v * 3600.0)),
        _ => None,
    }
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        let stripped = arg.trim_start_matches('-');
        if stripped.is_empty() {
            return Err("пустой флаг".into());
        }
        let (name, inline) = match stripped.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (stripped, None),
        };
        // value-флаги
        if matches!(
            name,
            "config" | "mode-file" | "log" | "interval" | "speaker-config"
        ) {
            let value = match inline {
                Some(v) => v,
                None => it
                    .next()
                    .ok_or_else(|| format!("флаг -{name}: нужно значение"))?,
            };
            match name {
                "config" => a.config = value,
                "mode-file" => a.mode_file = value,
                "log" => a.log = value,
                "interval" => {
                    a.interval = Some(parse_duration(&value).ok_or_else(|| {
                        format!("-interval: не понимаю длительность \"{value}\" (пример: 45s)")
                    })?);
                }
                _ => return Err(format!("неизвестный флаг -{name}")),
            }
            continue;
        }
        // булевы флаги
        let val = match inline.as_deref() {
            None | Some("true") | Some("1") => true,
            Some("false") | Some("0") => false,
            Some(other) => return Err(format!("флаг -{name}: ожидалось true|false, получено \"{other}\"")),
        };
        match name {
            "once" => a.once = val,
            "dry-run" => a.dry_run = val,
            "verbose" => a.verbose = val,
            "h" | "help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            "version" => {
                println!("battery-guard {VERSION}");
                std::process::exit(0);
            }
            _ => return Err(format!("неизвестный флаг -{name}")),
        }
    }
    Ok(a)
}

fn apply_interval(cfg: &mut Config, args: &Args) {
    if let Some(d) = args.interval {
        if !d.is_zero() {
            cfg.interval = d;
        }
    }
}

// ---------------------------------------------------------------------------
// Главный цикл
// ---------------------------------------------------------------------------

fn run(args: &Args) -> i32 {
    let mut cfg = match load_config(&args.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ошибка конфигурации: {e}");
            return 1;
        }
    };
    apply_interval(&mut cfg, args);
    install_signal_handlers();
    let logger = Logger {
        path: args.log.clone(),
        verbose: args.verbose,
    };

    let mut tick: u64 = 0;
    let mut last_mode: Option<Mode> = None;
    let mut last_cfg_err: Option<String> = None;
    let mut last_cap_err: Option<String> = None;
    let mut last_unknown: Option<String> = None;

    loop {
        tick += 1;

        // Горячая перечитка конфига: правки guard.conf применяются без рестарта.
        match load_config(&args.config) {
            Ok(mut newcfg) => {
                apply_interval(&mut newcfg, args);
                if newcfg != cfg {
                    cfg = newcfg;
                    logger.log("конфигурация перечитана");
                }
                last_cfg_err = None;
            }
            Err(e) => {
                if last_cfg_err.as_deref() != Some(e.as_str()) {
                    logger.log(&format!("ошибка конфигурации (оставляю прежнюю): {e}"));
                    last_cfg_err = Some(e);
                }
            }
        }

        // --- режим ---
        let raw = read_str(Path::new(&args.mode_file)).unwrap_or_default();
        let raw = if raw.is_empty() {
            "wire".to_string()
        } else {
            raw
        };
        let mode = match Mode::parse(&raw) {
            Some(m) => {
                last_unknown = None;
                m
            }
            None => {
                if last_unknown.as_deref() != Some(raw.as_str()) {
                    logger.log(&format!(
                        "неизвестный режим \"{raw}\" в {} — считаю wire",
                        args.mode_file
                    ));
                    last_unknown = Some(raw.clone());
                }
                Mode::Wire
            }
        };
        if last_mode != Some(mode) {
            match last_mode {
                None => logger.log(&format!(
                    "старт: режим={} версия={VERSION}",
                    mode.name()
                )),
                Some(prev) => logger.log(&format!(
                    "смена режима: {} -> {}",
                    prev.name(),
                    mode.name()
                )),
            }
            last_mode = Some(mode);
        }

        // --- чтение состояния ---
        let cap_path = Path::new(&cfg.battery_dir).join("capacity");
        let temp_path = Path::new(&cfg.battery_dir).join("temp");
        let status_path = Path::new(&cfg.battery_dir).join("status");
        let switch_path = Path::new(&cfg.charger_dir).join(&cfg.switch_node);

        let cap = read_int(&cap_path);
        let temp = read_int(&temp_path).ok();
        let status = read_str(&status_path).unwrap_or_default();
        let sw = read_int(&switch_path);
        let volt_ok = if cfg.vbus_node.is_empty() {
            true
        } else {
            read_int(&Path::new(&cfg.charger_dir).join(&cfg.vbus_node)).is_ok()
        };

        let temp_str = |t: Option<i32>| format!("{:.1}", t.unwrap_or(0) as f64 / 10.0);

        match cap {
            Err(e) => {
                if tick % HEARTBEAT == 1 {
                    let msg = format!("ёмкость батареи недоступна: {e}");
                    if last_cap_err.as_deref() != Some(msg.as_str()) {
                        logger.log(&msg);
                        last_cap_err = Some(msg);
                    }
                }
            }
            Ok(cap) => {
                last_cap_err = None;
                if temp.is_none() && tick % HEARTBEAT == 1 {
                    logger.log("датчик температуры недоступен — термозащита не активна");
                }
                if !volt_ok || sw.is_err() {
                    // Контроллер обесточен (нет VBUS) — заряд физически невозможен.
                    if tick % HEARTBEAT == 1 {
                        logger.log(&format!(
                            "пульс: режим={} кап={} темп={} статус={} — контроллер офлайн (нет кабеля?), пропуск",
                            mode.name(),
                            cap,
                            temp_str(temp),
                            status
                        ));
                    }
                } else {
                    let sw = sw.unwrap();
                    let (desired, reason) = decide(mode, cap, temp, sw, &cfg);
                    if desired != sw {
                        if args.dry_run {
                            logger.log(&format!(
                                "[dry-run] режим={} кап={} темп={} switch {}→{} ({})",
                                mode.name(),
                                cap,
                                temp_str(temp),
                                sw,
                                desired,
                                reason
                            ));
                        } else {
                            match fs::write(&switch_path, desired.to_string()) {
                                Err(werr) => logger.log(&format!(
                                    "запись {} не удалась: {werr}",
                                    switch_path.display()
                                )),
                                Ok(()) => {
                                    let back = read_int(&switch_path).ok();
                                    let ok = back == Some(desired);
                                    logger.log(&format!(
                                        "режим={} кап={} темп={} switch {}→{} ({}){}",
                                        mode.name(),
                                        cap,
                                        temp_str(temp),
                                        sw,
                                        desired,
                                        reason,
                                        if ok { "" } else { " — НЕ подтвердилось чтением обратно" }
                                    ));
                                }
                            }
                        }
                    } else if tick % HEARTBEAT == 1 {
                        logger.log(&format!(
                            "пульс: режим={} кап={} темп={} статус={} switch={}",
                            mode.name(),
                            cap,
                            temp_str(temp),
                            status,
                            sw
                        ));
                    }
                }
            }
        }

        if args.once {
            return 0;
        }

        // Сон с прерыванием по сигналу (шагами по 200 мс).
        let step = Duration::from_millis(200);
        let mut left = cfg.interval;
        while !STOP.load(Ordering::Relaxed) && !left.is_zero() {
            let s = left.min(step);
            thread::sleep(s);
            left = left.saturating_sub(s);
        }
        if STOP.load(Ordering::Relaxed) {
            return 0;
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    };
    ExitCode::from(run(&args) as u8)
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
    fn decide_wire_hysteresis() {
        let c = cfg();
        assert_eq!(decide(Mode::Wire, 52, Some(350), 1, &c).0, 0); // ≥50 стоп
        assert_eq!(decide(Mode::Wire, 45, Some(350), 0, &c).0, 1); // ≤45 старт
        assert_eq!(decide(Mode::Wire, 47, Some(350), 0, &c).0, 0); // удержание
        assert_eq!(decide(Mode::Wire, 47, Some(350), 1, &c).0, 1); // удержание
        assert_eq!(decide(Mode::Street, 89, Some(350), 1, &c).0, 1);
        assert_eq!(decide(Mode::Street, 90, Some(350), 1, &c).0, 0);
        assert_eq!(decide(Mode::Street, 85, Some(350), 0, &c).0, 1);
    }

    #[test]
    fn decide_temp_has_priority() {
        let c = cfg();
        // термозащита сильнее off
        assert_eq!(decide(Mode::Off, 20, Some(450), 1, &c).0, 0);
        assert!(decide(Mode::Off, 20, Some(450), 1, &c).1.contains("термозащита"));
        // при 449 — ещё не защита
        assert_eq!(decide(Mode::Off, 20, Some(449), 0, &c).0, 1);
        // нет датчика — не блокируем
        assert_eq!(decide(Mode::Wire, 45, None, 0, &c).0, 1);
    }

    #[test]
    fn decide_off_no_limit() {
        let c = cfg();
        assert_eq!(decide(Mode::Off, 100, Some(300), 0, &c).0, 1);
    }

    #[test]
    fn parse_durations() {
        assert_eq!(parse_duration("45s"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("-5s"), None);
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bg-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("guard.conf");
        fs::write(
            &path,
            "# test\ncharger_dir=/x\nbattery_dir=/y\nswitch_node=sw\nvbus_node=\n\
             wire_hi=55\nwire_lo=50\nstreet_hi=95\nstreet_lo=90\ntemp_stop=400\ninterval_sec=30\n",
        )
        .unwrap();
        let c = load_config(path.to_str().unwrap()).unwrap();
        assert_eq!(c.charger_dir, "/x");
        assert_eq!(c.vbus_node, "");
        assert_eq!(c.wire_hi, 55);
        assert_eq!(c.temp_stop, 400);
        assert_eq!(c.interval, Duration::from_secs(30));

        // невалидные пороги
        fs::write(&path, "wire_hi=40\nwire_lo=45\n").unwrap();
        assert!(load_config(path.to_str().unwrap()).is_err());

        // отсутствие файла — дефолты
        let _ = fs::remove_file(&path);
        let c = load_config(path.to_str().unwrap()).unwrap();
        assert_eq!(c.wire_hi, 50);
        let _ = fs::remove_dir_all(&dir);
    }
}
