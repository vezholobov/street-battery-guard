//! battery-guard — автономный демон-хранитель режимов заряда АКБ
//! Яндекс Станции Стрит (IP2366/CW2217).

use battery_guard::{
    decide, load_config, read_int, read_str, Config, Logger, Mode, HEARTBEAT, VERSION,
};
use std::env;
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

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
         \x20 -mode-file PATH  файл режима wire|home|street|off (по умолчанию /data/opt/battery-guard/mode)\n\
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
        if matches!(name, "config" | "mode-file" | "log" | "interval") {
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
                _ => unreachable!(),
            }
            continue;
        }
        let val = match inline.as_deref() {
            None | Some("true") | Some("1") => true,
            Some("false") | Some("0") => false,
            Some(other) => {
                return Err(format!(
                    "флаг -{name}: ожидалось true|false, получено \"{other}\""
                ))
            }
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
                println!("battery-guard v{}", VERSION.trim_start_matches('v'));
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

    let mut alerts = battery_guard::alerts::Alerts::default();
    let started = std::time::Instant::now();
    let mut tick: u64 = 0;
    let mut last_mode: Option<Mode> = None;
    let mut last_cfg_err: Option<String> = None;
    let mut last_cap_err: Option<String> = None;
    let mut last_unknown: Option<String> = None;

    loop {
        tick += 1;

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
                None => logger.log(&format!("старт: режим={} версия={VERSION}", mode.name())),
                Some(prev) => {
                    logger.log(&format!("смена режима: {} -> {}", prev.name(), mode.name()))
                }
            }
            last_mode = Some(mode);
        }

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
            read_int(&Path::new(&cfg.charger_dir).join(&cfg.vbus_node)).is_ok_and(|v| v > 0)
        };

        let temp_str = |t: Option<i32>| {
            t.map(|v| format!("{:.1}", v as f64 / 10.0))
                .unwrap_or_else(|| "н/д".into())
        };

        match cap {
            Err(ref e) => {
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
                    logger.log("датчик температуры недоступен — состояние зарядки не меняю");
                }
                if !volt_ok || !matches!(sw, Ok(0 | 1)) {
                    if tick % HEARTBEAT == 1 {
                        logger.log(&format!(
                            "пульс: режим={} кап={} темп={} статус={} — контроллер офлайн (нет кабеля?), пропуск",
                            mode.name(),
                            cap,
                            temp_str(temp),
                            status
                        ));
                    }
                } else if let Ok(sw) = sw {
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
                                        if ok {
                                            ""
                                        } else {
                                            " — НЕ подтвердилось чтением обратно"
                                        }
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

        if !args.dry_run {
            if let Ok(cap) = cap {
                let state = if volt_ok {
                    read_int(&switch_path).ok()
                } else {
                    None
                };
                if let Some(msg) =
                    alerts.update(started.elapsed(), cap, temp, cfg.temp_stop, volt_ok, state)
                {
                    logger.log(&format!("ПРЕДУПРЕЖДЕНИЕ: {msg}"));
                }
            }
        }
        if args.once {
            return 0;
        }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_durations() {
        assert_eq!(parse_duration("45s"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("-5s"), None);
    }
}
