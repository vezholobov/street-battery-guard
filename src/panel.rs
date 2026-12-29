//! Установка только из аутентифицированной панели. Никаких URL, путей или
//! команд от LLM. Пакет находится рядом с текущим ELF, а не в cwd (= data/).
use super::{State, Value, VERSION};
use battery_guard::{read_mode, standalone_daemon_running, Config};
use std::path::Path;
use std::process::{Command, Stdio};

const DIR: &str = "/data/opt/battery-guard";
const INIT: &str = "/etc/init.d/S96battery-guard";

pub fn msg(text: impl Into<String>) -> Value {
    Value::obj(vec![(
        "message",
        Value::s(text.into().chars().take(490).collect::<String>()),
    )])
}

pub fn status() -> Value {
    let file = Path::new(DIR).join("battery-guard");
    let running = standalone_daemon_running();
    let version =
        std::fs::read_to_string(Path::new(DIR).join("installed-version")).unwrap_or_default();
    let state = match (running, file.is_file()) {
        (true, _) => "работает",
        (false, true) => "остановлен",
        _ => "не установлен или отключён",
    };
    let boot = if Path::new(INIT).is_file() {
        "есть"
    } else {
        "нет"
    };
    let owner = if running {
        "демон"
    } else {
        "плагин"
    };
    msg(format!("Демон АКБ: {state}. Автозапуск: {boot}. Управляет: {owner}. Версия установки из панели: {}.",
        if version.trim().is_empty() { "нет данных" } else { version.trim() }))
}

pub fn install(st: &State, params: &Value) -> Value {
    let step = params.get("step").and_then(Value::as_str).unwrap_or("");
    let value = params.get("value").and_then(Value::as_str).unwrap_or("");
    if step.is_empty() {
        let choice =
            |v, label| Value::obj(vec![("value", Value::s(v)), ("label", Value::s(label))]);
        return Value::obj(vec![("prompt",Value::obj(vec![
            ("step",Value::s("confirm-install")), ("type",Value::s("select")),
            ("label",Value::s(format!("Установить демон с автозапуском в /etc/init.d? Порог {} °C. Работает и без плагина.", st.cfg.temp_stop / 10))),
            ("options",Value::arr(vec![choice("cancel","Отмена"),choice("install","Установить и запустить")]))
        ]))]);
    }
    if step != "confirm-install" || value != "install" {
        return msg("Установка отменена.");
    }
    match run(st) {
        Ok(()) => msg(format!("Демон АКБ {} работает, автозапуск включён. Режим: {}. Защита: {} °C. Голосовые предупреждения озвучивает плагин.",
            VERSION.trim_start_matches('v'),read_mode(&st.mode_file()).ru_name(), st.cfg.temp_stop / 10)),
        Err(e) => msg(format!("Демон не установлен или установка не завершена: {e}")),
    }
}

fn run(st: &State) -> Result<(), String> {
    let cfg = &st.cfg;
    cfg.validate()?;
    let standard = Config::default();
    if st.guard_dir != DIR
        || cfg.battery_dir != standard.battery_dir
        || cfg.charger_dir != standard.charger_dir
        || cfg.switch_node != standard.switch_node
        || cfg.vbus_node != standard.vbus_node
    {
        return Err("нужны стандартные пути Стрит и /data/opt/battery-guard".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let package = exe.parent().ok_or("нет каталога плагина")?;
    let result = Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .arg("-c")
        .arg(include_str!("../panel-install.sh"))
        .arg("battery-guard-installer")
        .arg(package)
        .arg(VERSION.trim_start_matches('v'))
        .arg(cfg.to_conf_text())
        .arg(read_mode(&st.mode_file()).name())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        let why = String::from_utf8_lossy(&result.stderr);
        eprintln!("street-battery-guard: install: {why}");
        return Err(why.lines().last().unwrap_or("ошибка установки").to_owned());
    }
    if !standalone_daemon_running() || !Path::new(INIT).is_file() {
        return Err("проверка процесса или автозапуска не прошла".into());
    }
    Ok(())
}
