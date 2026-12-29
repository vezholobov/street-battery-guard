//! Состояние оповещений независимо от владельца switch_charge. Время монотонное:
//! при загрузке Стрит часы могут показывать 1970 год до синхронизации NTP.
use std::time::Duration;

const CRITICAL: i32 = 10;
const REPEAT: Duration = Duration::from_secs(30 * 60);
const REARM: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct Alerts {
    last: Option<Duration>,
    critical: bool,
    clear_since: Option<Duration>,
    unconfirmed: bool,
}

impl Alerts {
    /// Вызывать после применения решения. Для гибридного режима проверять
    /// фактический switch: демон может ещё не сделать свой очередной тик.
    pub fn update(
        &mut self,
        now: Duration,
        cap: i32,
        temp: Option<i32>,
        limit: i32,
        connected: bool,
        switch: Option<i32>,
    ) -> Option<String> {
        let hot = temp.is_some_and(|t| t >= limit);
        if !hot || !connected || !matches!(switch, Some(0 | 1)) {
            let start = *self.clear_since.get_or_insert(now);
            if now.saturating_sub(start) >= REARM {
                *self = Self::default();
            }
            return None;
        }
        if self
            .clear_since
            .take()
            .is_some_and(|s| now.saturating_sub(s) >= REARM)
        {
            *self = Self::default();
        }
        let critical = cap <= CRITICAL;
        let unconfirmed = switch != Some(0);
        let due = self.last.is_none_or(|t| now.saturating_sub(t) >= REPEAT);
        let confirmed = self.unconfirmed && !unconfirmed;
        if !due && (!critical || self.critical) && !confirmed {
            return None;
        }
        self.last = Some(now);
        self.critical |= critical;
        self.unconfirmed = unconfirmed;
        let warning = if critical {
            "Критически низкий заряд! "
        } else {
            "Внимание! "
        };
        let state = if unconfirmed {
            "Высокая температура по датчику АКБ. Отключение зарядки не подтверждено."
        } else {
            "Зарядка заблокирована из-за высокой температуры по датчику АКБ."
        };
        Some(format!(
            "{warning}{state} Температура {:.1} °C, заряд {cap}%. Дайте колонке остыть.",
            temp.unwrap() as f64 / 10.0
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_even_on_boot_then_escalate_without_flapping() {
        let mut a = Alerts::default();
        let mut tick =
            |t, cap, temp, cable| a.update(Duration::from_secs(t), cap, temp, 450, cable, Some(0));
        assert!(tick(0, 40, Some(449), true).is_none());
        assert!(tick(1, 40, Some(450), false).is_none());
        assert!(tick(2, 40, None, true).is_none());
        assert!(tick(3, 40, Some(450), true)
            .unwrap()
            .contains("заблокирована"));
        assert!(tick(48, 39, Some(455), true).is_none());
        assert!(tick(93, 30, Some(440), true).is_none());
        assert!(tick(138, 29, Some(450), true).is_none());
        assert!(tick(140, 10, Some(460), true)
            .unwrap()
            .contains("Критически"));
        assert!(tick(141, 9, Some(460), true).is_none());
        assert!(tick(1940, 8, Some(460), true).is_some());
        assert!(tick(1950, 7, Some(440), true).is_none());
        assert!(tick(2300, 6, Some(450), true).is_some());
    }
    #[test]
    fn only_claim_block_when_confirmed() {
        let mut a = Alerts::default();
        let mut event = |s| a.update(Duration::ZERO, 4, Some(400), 400, true, s);
        assert!(event(None).is_none());
        assert!(event(Some(1)).unwrap().contains("не подтверждено"));
        assert!(event(Some(0)).unwrap().contains("заблокирована"));
        assert!(event(Some(0)).is_none());
    }
}
