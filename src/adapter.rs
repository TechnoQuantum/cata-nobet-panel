//! Detects a hung Bluetooth adapter and tries to bring it back.
//!
//! When the adapter firmware stops answering, Windows still reports the device
//! as working and scans simply find nothing, which looks exactly like a panel
//! that is switched off. The Bluetooth driver does record every unanswered
//! command in the System event log (source BTHUSB, event 3), about once a
//! minute for as long as the adapter hangs and never while it is healthy.

use std::time::{Duration, Instant};

/// Look-back window. Timeouts are logged at most ~62 s apart during a hang.
const WINDOW: Duration = Duration::from_secs(180);
/// A single timeout may be a hiccup; two within the window mean a hang.
const MIN_TIMEOUTS: usize = 2;
/// Longer than `WINDOW`, so timeouts from before a restart are not counted again.
const RETRY_AFTER: Duration = Duration::from_secs(300);
const MAX_RESTARTS: u32 = 2;
const REMIND_AFTER: Duration = Duration::from_secs(12 * 3600);

pub const HUNG: &str = "Bilgisayarın Bluetooth adaptörü yanıt vermiyor; sorun panelde değil. Düzelmezse bilgisayarı tamamen kapatın, fişini 30 saniye çekip yeniden açın.";
pub const ALERT_TITLE: &str = "Panel güncellenemiyor: Bluetooth yanıt vermiyor";
pub const ALERT_TEXT: &str = "Bilgisayarın Bluetooth adaptörü kilitlendi. Panel eski nöbeti gösteriyor olabilir.\n\nAçık işlerinizi kaydedin, bilgisayarı tamamen kapatın, fişini 30 saniye çekip yeniden açın. Yalnızca \"Yeniden başlat\" yetmeyebilir.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Restart the adapter (attempt number, from 1).
    Restart(u32),
    /// Restarting did not help: the user has to act.
    Alert,
    Recovered,
}

/// Decides what to do while the adapter hangs. The service performs the
/// restarts; the window runs the same schedule and only shows the alert, which
/// therefore appears after the service had its chances.
#[derive(Default)]
pub struct Watchdog {
    restarts: u32,
    next: Option<Instant>,
}

impl Watchdog {
    pub fn step(&mut self, now: Instant, hung: bool) -> Action {
        if !hung {
            let was = self.next.take().is_some();
            self.restarts = 0;
            return if was { Action::Recovered } else { Action::None };
        }
        if self.next.is_some_and(|t| now < t) {
            return Action::None;
        }
        if self.restarts < MAX_RESTARTS {
            self.restarts += 1;
            self.next = Some(now + RETRY_AFTER);
            Action::Restart(self.restarts)
        } else {
            self.next = Some(now + REMIND_AFTER);
            Action::Alert
        }
    }
}

/// True while the adapter ignores commands. An unreadable event log counts as
/// healthy, so the adapter is never restarted on a guess.
pub fn is_hung() -> bool {
    timeouts_within(WINDOW).map(|n| n >= MIN_TIMEOUTS).unwrap_or(false)
}

/// Number of unanswered adapter commands in the given period (counts up to 64).
pub fn timeouts_within(period: Duration) -> Result<usize, String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::System::EventLog::{EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection, EVT_HANDLE};

    let channel = HSTRING::from("System");
    let query = HSTRING::from(format!(
        "*[System[Provider[@Name='BTHUSB'] and EventID=3 and TimeCreated[timediff(@SystemTime) <= {}]]]",
        period.as_millis()
    ));
    unsafe {
        let results = EvtQuery(
            EVT_HANDLE::default(),
            PCWSTR(channel.as_ptr()),
            PCWSTR(query.as_ptr()),
            EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
        )
        .map_err(|e| format!("Olay günlüğü okunamadı: {}", e.message()))?;
        let mut events = [0isize; 64];
        let mut returned = 0u32;
        // Fails with "no more items" when nothing matches.
        let found = EvtNext(results, &mut events, 2000, 0, &mut returned).is_ok();
        let count = if found { returned as usize } else { 0 };
        for h in &events[..count] {
            let _ = EvtClose(EVT_HANDLE(*h));
        }
        let _ = EvtClose(results);
        Ok(count)
    }
}

/// Device instance IDs of the USB Bluetooth adapters currently present.
pub fn instance_ids() -> Vec<String> {
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SYSTEM\CurrentControlSet\Services\BTHUSB\Enum") else {
        return Vec::new();
    };
    let count: u32 = key.get_value("Count").unwrap_or(0);
    (0..count).filter_map(|i| key.get_value::<String, _>(i.to_string()).ok()).collect()
}

/// Restart the adapter's driver. Needs administrator rights (the service has them).
pub fn restart() -> Result<(), String> {
    let ids = instance_ids();
    if ids.is_empty() {
        return Err("Bluetooth adaptörü bulunamadı.".into());
    }
    ids.iter().try_for_each(|id| restart_device(id))
}

fn restart_device(id: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let mut child = Command::new(format!(r"{root}\System32\pnputil.exe"))
        .args(["/restart-device", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("pnputil başlatılamadı: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Ok(()),
                    Some(3010) => Err("Windows, adaptör için bilgisayarın yeniden başlatılmasını istiyor.".into()),
                    code => Err(format!("pnputil hata kodu {}", code.unwrap_or(-1))),
                };
            }
            Ok(None) if start.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("pnputil 60 sn içinde bitmedi.".into());
            }
            Err(e) => return Err(format!("pnputil izlenemedi: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn healthy_adapter_is_left_alone() {
        let (mut w, t) = (Watchdog::default(), Instant::now());
        for i in 0..100 {
            assert_eq!(w.step(t + secs(i * 20), false), Action::None);
        }
    }

    #[test]
    fn restarts_twice_then_alerts_and_reminds() {
        let (mut w, t) = (Watchdog::default(), Instant::now());
        let mut seen = Vec::new();
        for s in (0..13 * 3600).step_by(20) {
            match w.step(t + secs(s), true) {
                Action::None => {}
                a => seen.push((s, a)),
            }
        }
        assert_eq!(
            seen,
            vec![(0, Action::Restart(1)), (300, Action::Restart(2)), (600, Action::Alert), (600 + 12 * 3600, Action::Alert)]
        );
    }

    #[test]
    fn recovery_is_reported_once_and_resets() {
        let (mut w, t) = (Watchdog::default(), Instant::now());
        assert_eq!(w.step(t, true), Action::Restart(1));
        assert_eq!(w.step(t + secs(200), false), Action::Recovered);
        assert_eq!(w.step(t + secs(220), false), Action::None);
        assert_eq!(w.step(t + secs(240), true), Action::Restart(1));
    }

    #[test]
    fn old_timeouts_expire_before_the_second_restart() {
        assert!(RETRY_AFTER > WINDOW);
    }
}
