//! YaJarvis Rust-плагин (protocol api: 1) для street-battery-guard.
//!
//! Возможности:
//!   * ИИ-инструменты: `battery_status`, `battery_set_mode` (Дом 45–50%, Улица до 100%, Без лимита);
//!   * быстрые голосовые команды («какой заряд», «какой режим», «включи режим дом/улица»);
//!   * кнопки карточки в панели YaJarvis (`status`, `mode-home`, `mode-street`);
//!   * встроенный фоновый цикл контроля заряда (автоматически уступает место отдельному
//!     демону `battery-guard`, если тот запущен, и синхронизирует с ним `mode` и `guard.conf`).

use battery_guard::json::{self, Value};
use battery_guard::{
    apply_mode_now, decide, load_config, read_int, read_mode, standalone_daemon_running,
    write_config, BatterySnapshot, Config, Mode, HEARTBEAT, VERSION,
};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const PROTOCOL_API: i64 = 1;
const MAX_FRAME: usize = 4 << 20;

struct State {
    cfg: Config,
    guard_dir: String,
    fast_commands: bool,
    stop: bool,
}

impl State {
    fn new() -> Self {
        State {
            cfg: Config::default(),
            guard_dir: "/data/opt/battery-guard".into(),
            fast_commands: true,
            stop: false,
        }
    }

    /// Если каталог внешнего демона существует — используем его `mode` и `guard.conf`;
    /// иначе храним режим в текущем каталоге данных плагина (`./mode`).
    fn external_dir(&self) -> Option<PathBuf> {
        let trimmed = self.guard_dir.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = Path::new(trimmed);
        if p.is_dir() {
            Some(p.to_path_buf())
        } else {
            None
        }
    }

    fn mode_file(&self) -> PathBuf {
        match self.external_dir() {
            Some(dir) => dir.join("mode"),
            None => PathBuf::from("mode"),
        }
    }

    fn apply_settings(&mut self, settings: &Value, sync_external_conf: bool) {
        if let Some(dir) = settings.get("guard_dir").and_then(Value::as_str) {
            self.guard_dir = dir.trim().to_string();
        }
        if let Some(fast) = settings.get("fast_commands").and_then(Value::as_bool) {
            self.fast_commands = fast;
        }

        // Если есть внешний guard.conf — берём оттуда пути sysfs и интервал,
        // а пороги и термозащиту берём из настроек панели YaJarvis.
        if let Some(dir) = self.external_dir() {
            let conf_path = dir.join("guard.conf");
            if let Ok(loaded) = load_config(&conf_path.to_string_lossy()) {
                self.cfg.charger_dir = loaded.charger_dir;
                self.cfg.battery_dir = loaded.battery_dir;
                self.cfg.switch_node = loaded.switch_node;
                self.cfg.vbus_node = loaded.vbus_node;
                self.cfg.interval = loaded.interval;
            }
        }

        // Позволяет переопределять пути через settings в автотестах.
        if let Some(v) = settings.get("charger_dir").and_then(Value::as_str) {
            if !v.is_empty() {
                self.cfg.charger_dir = v.to_string();
            }
        }
        if let Some(v) = settings.get("battery_dir").and_then(Value::as_str) {
            if !v.is_empty() {
                self.cfg.battery_dir = v.to_string();
            }
        }
        if let Some(v) = settings.get("vbus_node").and_then(Value::as_str) {
            self.cfg.vbus_node = v.to_string();
        }

        if let Some(v) = settings.get("home_hi").and_then(Value::as_i64) {
            self.cfg.wire_hi = (v as i32).clamp(25, 100);
        }
        if let Some(v) = settings.get("home_lo").and_then(Value::as_i64) {
            self.cfg.wire_lo = (v as i32).clamp(15, 95);
        }
        if self.cfg.wire_lo >= self.cfg.wire_hi {
            self.cfg.wire_lo = (self.cfg.wire_hi - 5).max(10);
        }

        if let Some(v) = settings.get("street_hi").and_then(Value::as_i64) {
            self.cfg.street_hi = (v as i32).clamp(50, 100);
        }
        if let Some(v) = settings.get("street_lo").and_then(Value::as_i64) {
            self.cfg.street_lo = (v as i32).clamp(40, 95);
        }
        if self.cfg.street_lo >= self.cfg.street_hi {
            self.cfg.street_lo = (self.cfg.street_hi - 5).max(40);
        }

        if let Some(v) = settings.get("temp_stop").and_then(Value::as_i64) {
            // В панели задаётся в целых °C (35..55), в Config хранится в десятых долях °C.
            let c = (v as i32).clamp(30, 70);
            self.cfg.temp_stop = c * 10;
        }

        if sync_external_conf {
            if let Some(dir) = self.external_dir() {
                let conf_path = dir.join("guard.conf");
                if let Err(e) = write_config(&conf_path, &self.cfg) {
                    eprintln!("street-battery-guard: не удалось обновить {}: {e}", conf_path.display());
                }
            }
        }
    }
}

fn read_frame(r: &mut impl Read) -> io::Result<Option<Value>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let text = std::str::from_utf8(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let val = json::parse(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

fn write_frame(w: &mut impl Write, val: &Value) -> io::Result<()> {
    let data = val.to_json_string();
    let bytes = data.as_bytes();
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response frame too large",
        ));
    }
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)?;
    w.flush()
}

fn tool_definitions() -> Value {
    Value::arr(vec![
        Value::obj(vec![
            ("type", Value::s("function")),
            ("name", Value::s("battery_status")),
            (
                "description",
                Value::s(
                    "Узнать текущий заряд аккумулятора колонки в процентах, идёт ли зарядка, \
                     подключён ли кабель, температуру и активный режим АКБ («Дом» 45–50% или \
                     «Улица» до 100%). Вызывай при вопросах «какой заряд», «сколько процентов», \
                     «какой режим батареи/АКБ», «заряжается ли колонка».",
                ),
            ),
            (
                "parameters",
                Value::obj(vec![
                    ("type", Value::s("object")),
                    ("properties", Value::obj(vec![])),
                    ("required", Value::arr(vec![])),
                ]),
            ),
        ]),
        Value::obj(vec![
            ("type", Value::s("function")),
            ("name", Value::s("battery_set_mode")),
            (
                "description",
                Value::s(
                    "Переключить режим зарядки аккумулятора колонки. \
                     «home» (режим Дом / на проводе) — ограничивает заряд полосой 45–50% для \
                     сохранения ресурса АКБ на постоянном питании. \
                     «street» (режим Улица) — заряжает аккумулятор до 100% перед выходом. \
                     «off» — снимает ограничение заряда (до 100%). \
                     Вызывай при просьбах «включи режим улица», «включи режим дом», \
                     «заряди до ста», «ограничь заряд».",
                ),
            ),
            (
                "parameters",
                Value::obj(vec![
                    ("type", Value::s("object")),
                    (
                        "properties",
                        Value::obj(vec![(
                            "mode",
                            Value::obj(vec![
                                ("type", Value::s("string")),
                                (
                                    "enum",
                                    Value::arr(vec![
                                        Value::s("home"),
                                        Value::s("street"),
                                        Value::s("off"),
                                    ]),
                                ),
                                (
                                    "description",
                                    Value::s(
                                        "Режим зарядки: home — Дом (45–50%), \
                                         street — Улица (заряд до 100%), off — без лимита.",
                                    ),
                                ),
                            ]),
                        )]),
                    ),
                    ("required", Value::arr(vec![Value::s("mode")])),
                ]),
            ),
        ]),
    ])
}

fn do_status(st: &State) -> String {
    let mode = read_mode(&st.mode_file());
    let snap = BatterySnapshot::read(&st.cfg);
    snap.format_status_ru(mode, &st.cfg)
}

fn do_set_mode(st: &State, mode: Mode) -> Result<String, String> {
    let mf = st.mode_file();
    apply_mode_now(mode, &mf, &st.cfg, false)
}

/// Разбор быстрых голосовых команд (приходит уже нормализованная строка нижнего регистра).
fn match_fast_command(text: &str) -> Option<FastCmd> {
    let norm: String = text
        .to_lowercase()
        .replace('ё', "е")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let t = norm.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        return None;
    }

    // Явные запросы статуса заряда / режима батареи
    const STATUS_EXACT: &[&str] = &[
        "какой заряд",
        "какой заряд батареи",
        "какой заряд акб",
        "какой заряд у колонки",
        "сколько заряд",
        "сколько заряда",
        "сколько заряда батареи",
        "сколько процентов батареи",
        "сколько процентов заряда",
        "заряд батареи",
        "заряд акб",
        "уровень заряда",
        "уровень заряда батареи",
        "статус батареи",
        "статус акб",
        "состояние батареи",
        "состояние акб",
        "какой режим",
        "какой режим батареи",
        "какой режим акб",
        "какой режим зарядки",
        "какой режим заряда",
        "режим батареи",
        "режим акб",
    ];
    if STATUS_EXACT.contains(&t.as_str()) {
        return Some(FastCmd::Status);
    }

    // Режим «Дом» (45–50%)
    const HOME_EXACT: &[&str] = &[
        "режим дом",
        "включи режим дом",
        "включить режим дом",
        "поставь режим дом",
        "переключи режим дом",
        "переключи в режим дом",
        "переведи в режим дом",
        "домашний режим",
        "включи домашний режим",
        "режим дома",
        "включи режим дома",
        "режим на проводе",
        "включи режим на проводе",
        "поставь режим на проводе",
        "батарея режим дом",
        "акб режим дом",
    ];
    if HOME_EXACT.contains(&t.as_str()) {
        return Some(FastCmd::SetMode(Mode::Wire));
    }

    // Режим «Улица» (заряд до 100%)
    const STREET_EXACT: &[&str] = &[
        "режим улица",
        "включи режим улица",
        "включить режим улица",
        "поставь режим улица",
        "переключи режим улица",
        "переключи в режим улица",
        "переведи в режим улица",
        "режим на улицу",
        "включи режим на улицу",
        "уличный режим",
        "включи уличный режим",
        "батарея режим улица",
        "акб режим улица",
        "заряди до ста",
        "заряди до ста процентов",
        "заряди до 100",
        "заряди до 100 процентов",
        "заряжай до ста",
        "заряжай до 100",
    ];
    if STREET_EXACT.contains(&t.as_str()) {
        return Some(FastCmd::SetMode(Mode::Street));
    }

    // Снять лимит
    const OFF_EXACT: &[&str] = &[
        "сними лимит заряда",
        "сними ограничение заряда",
        "режим без лимита",
        "включи режим без лимита",
    ];
    if OFF_EXACT.contains(&t.as_str()) {
        return Some(FastCmd::SetMode(Mode::Off));
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastCmd {
    Status,
    SetMode(Mode),
}

fn handle_request(
    shared: &Arc<(Mutex<State>, Condvar)>,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match method {
        "configure" => {
            let (lock, cv) = &**shared;
            let mut st = lock.lock().unwrap();
            st.apply_settings(params, true);
            cv.notify_all();
            Ok(Value::Null)
        }
        "tool" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").unwrap_or(&Value::Null);
            let st = shared.0.lock().unwrap();
            match name {
                "battery_status" => Ok(Value::s(do_status(&st))),
                "battery_set_mode" => {
                    let raw = args
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let Some(mode) = Mode::parse(raw) else {
                        return Err(format!(
                            "Неизвестный режим «{raw}». Доступны: home (Дом), street (Улица), off (без лимита)."
                        ));
                    };
                    do_set_mode(&st, mode).map(Value::s)
                }
                _ => Err(format!("Неизвестный инструмент «{name}»")),
            }
        }
        "command" => {
            let text = params.as_str().unwrap_or("");
            let st = shared.0.lock().unwrap();
            if !st.fast_commands {
                return Ok(Value::Null);
            }
            match match_fast_command(text) {
                Some(FastCmd::Status) => Ok(Value::s(do_status(&st))),
                Some(FastCmd::SetMode(m)) => do_set_mode(&st, m).map(Value::s),
                None => Ok(Value::Null),
            }
        }
        "panel.action" => {
            let action = params.get("action").and_then(Value::as_str).unwrap_or("");
            let st = shared.0.lock().unwrap();
            let message = match action {
                "status" => do_status(&st),
                "mode-home" => do_set_mode(&st, Mode::Wire)?,
                "mode-street" => do_set_mode(&st, Mode::Street)?,
                _ => return Err(format!("Неизвестное действие «{action}»")),
            };
            Ok(Value::obj(vec![("message", Value::s(message))]))
        }
        _ => Ok(Value::Null),
    }
}

/// Фоновый цикл контроля заряда. Если рядом запущен автономный демон `battery-guard`,
/// тик пропускается (нет гонки за `switch_charge`); иначе плагин сам охраняет АКБ.
fn spawn_guard_loop(shared: Arc<(Mutex<State>, Condvar)>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut tick: u64 = 0;
        let (lock, cv) = &*shared;
        loop {
            let (cfg, mode_file, stopped) = {
                let st = lock.lock().unwrap();
                (st.cfg.clone(), st.mode_file(), st.stop)
            };
            if stopped {
                break;
            }
            tick += 1;

            if !standalone_daemon_running() {
                let mode = read_mode(&mode_file);
                let snap = BatterySnapshot::read(&cfg);
                if snap.cable_connected {
                    if let (Ok(cap), Some(sw)) = (snap.capacity, snap.switch_charge) {
                        let (desired, reason) = decide(mode, cap, snap.temp_tenths, sw, &cfg);
                        if desired != sw {
                            let switch_path = Path::new(&cfg.charger_dir).join(&cfg.switch_node);
                            match fs::write(&switch_path, desired.to_string()) {
                                Ok(()) => {
                                    let back = read_int(&switch_path).ok();
                                    let ok = back == Some(desired);
                                    eprintln!(
                                        "street-battery-guard: режим={} кап={} темп={:.1} switch {}→{} ({}){}",
                                        mode.name(),
                                        cap,
                                        snap.temp_tenths.unwrap_or(0) as f64 / 10.0,
                                        sw,
                                        desired,
                                        reason,
                                        if ok { "" } else { " (не подтвердилось)" }
                                    );
                                }
                                Err(e) => {
                                    eprintln!(
                                        "street-battery-guard: ошибка записи {}: {e}",
                                        switch_path.display()
                                    );
                                }
                            }
                        } else if tick % HEARTBEAT == 1 {
                            eprintln!(
                                "street-battery-guard: пульс режим={} кап={} темп={:.1} switch={}",
                                mode.name(),
                                cap,
                                snap.temp_tenths.unwrap_or(0) as f64 / 10.0,
                                sw
                            );
                        }
                    }
                }
            }

            let wait = cfg.interval.max(Duration::from_secs(5));
            let st = lock.lock().unwrap();
            if st.stop {
                break;
            }
            let _ = cv.wait_timeout(st, wait);
        }
    })
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();

    let init = match read_frame(&mut input) {
        Ok(Some(v)) => v,
        Ok(None) => return,
        Err(e) => {
            eprintln!("street-battery-guard: init read error: {e}");
            std::process::exit(1);
        }
    };

    let method = init.get("method").and_then(Value::as_str).unwrap_or("");
    let params = init.get("params").unwrap_or(&Value::Null);
    let api = params.get("api").and_then(Value::as_i64).unwrap_or(0);
    if method != "init" || api != PROTOCOL_API {
        let _ = write_frame(
            &mut output,
            &Value::obj(vec![("error", Value::s("Unsupported plugin protocol"))]),
        );
        std::process::exit(1);
    }

    let mut state = State::new();
    if let Some(settings) = params.get("settings") {
        // При старте синхронизируем пороги с внешним guard.conf, если каталог существует.
        state.apply_settings(settings, true);
    }
    eprintln!(
        "street-battery-guard: плагин v{} запущен (дом {}–{}%, улица до {}%, защита {}°C, внешний демон: {})",
        VERSION.trim_start_matches('v'),
        state.cfg.wire_lo,
        state.cfg.wire_hi,
        state.cfg.street_hi,
        state.cfg.temp_stop / 10,
        if standalone_daemon_running() { "активен" } else { "нет, работаю автономно" }
    );

    let shared = Arc::new((Mutex::new(state), Condvar::new()));
    let worker = spawn_guard_loop(shared.clone());

    let init_reply = Value::obj(vec![(
        "result",
        Value::obj(vec![
            ("api", Value::n(PROTOCOL_API)),
            ("tools", tool_definitions()),
        ]),
    )]);
    if let Err(e) = write_frame(&mut output, &init_reply) {
        eprintln!("street-battery-guard: init write error: {e}");
        std::process::exit(1);
    }

    loop {
        let call = match read_frame(&mut input) {
            Ok(Some(v)) => v,
            Ok(None) => break,
            Err(e) => {
                eprintln!("street-battery-guard: frame read error: {e}");
                break;
            }
        };
        let method = call.get("method").and_then(Value::as_str).unwrap_or("");
        let params = call.get("params").unwrap_or(&Value::Null);
        if method == "shutdown" {
            let _ = write_frame(&mut output, &Value::obj(vec![("result", Value::Null)]));
            break;
        }
        let reply = match handle_request(&shared, method, params) {
            Ok(val) => Value::obj(vec![("result", val)]),
            Err(err) => Value::obj(vec![("error", Value::s(err))]),
        };
        if let Err(e) = write_frame(&mut output, &reply) {
            eprintln!("street-battery-guard: frame write error: {e}");
            break;
        }
    }

    {
        let (lock, cv) = &*shared;
        let mut st = lock.lock().unwrap();
        st.stop = true;
        cv.notify_all();
    }
    let _ = worker.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_commands_match() {
        assert_eq!(match_fast_command("какой заряд"), Some(FastCmd::Status));
        assert_eq!(match_fast_command("Какой режим?"), Some(FastCmd::Status));
        assert_eq!(
            match_fast_command("включи режим улица"),
            Some(FastCmd::SetMode(Mode::Street))
        );
        assert_eq!(
            match_fast_command("включи режим дом"),
            Some(FastCmd::SetMode(Mode::Wire))
        );
        assert_eq!(
            match_fast_command("заряди до 100"),
            Some(FastCmd::SetMode(Mode::Street))
        );
        // Не перехватываем посторонние фразы
        assert_eq!(match_fast_command("какая погода на улице"), None);
        assert_eq!(match_fast_command("включи свет дома"), None);
    }
}
