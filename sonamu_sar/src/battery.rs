//! Low battery warnings (#135): a desktop notification at 20%, then a critical one at 10%, while discharging.
//! Also whether it's on battery (`on_battery`), for `battery_wallpaper`. Only the system's batteries count.

use sonamu_common::notification::Replacing;
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

/// Warned at each, highest first; the last is critical
const THRESHOLDS: [u8; 2] = [20, 10];
/// Often enough that unplugging soon switches to `battery_wallpaper`
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

static ON_BATTERY: AtomicBool = AtomicBool::new(false);

/// Whether a battery was discharging at the last check
pub fn on_battery() -> bool {
    ON_BATTERY.load(Ordering::Relaxed)
}

static NOTIFICATION: Replacing = Replacing::new();

/// Checks the batteries on a thread for as long as the process runs
pub fn watch() {
    let spawned = thread::Builder::new()
        .name("battery".to_string())
        .spawn(|| {
            // the lowest threshold warned about since it last charged
            let mut warned = None;
            loop {
                let batteries = read(Path::new("/sys/class/power_supply"));
                ON_BATTERY.store(
                    batteries.is_some_and(|(_, discharging)| discharging),
                    Ordering::Relaxed,
                );
                if let Some((capacity, discharging)) = batteries {
                    let warning = warning(capacity, discharging, warned);
                    if let Some(threshold) = warning.filter(|&threshold| Some(threshold) != warned)
                    {
                        notify(capacity, threshold);
                    }
                    warned = warning;
                }
                thread::sleep(CHECK_INTERVAL);
            }
        });
    spawned.expect("can spawn the battery thread");
}

/// The lowest threshold `capacity` is at or under while discharging, or the one already warned about if lower
/// (`None` while charging, so the next discharge warns again)
fn warning(capacity: u8, discharging: bool, warned: Option<u8>) -> Option<u8> {
    if !discharging {
        return None;
    }
    let reached = THRESHOLDS
        .iter()
        .rev()
        .find(|&&threshold| capacity <= threshold)
        .copied();
    match (reached, warned) {
        (Some(reached), Some(warned)) => Some(reached.min(warned)),
        (reached, warned) => reached.or(warned),
    }
}

fn notify(capacity: u8, threshold: u8) {
    let critical = THRESHOLDS.last() == Some(&threshold);
    NOTIFICATION.send(
        format!("Battery low: {capacity}%"),
        if critical {
            "Plug it in now"
        } else {
            "Plug it in soon"
        }
        .to_string(),
        critical,
    );
}

/// The batteries' (in `power_supplies`, sysfs') average charge (percent), and whether any is discharging; `None`
/// without a battery
fn read(power_supplies: &Path) -> Option<(u8, bool)> {
    let read = |path: &Path, name: &str| {
        fs::read_to_string(path.join(name))
            .map(|value| value.trim().to_string())
            .ok()
    };
    let batteries: Vec<(u8, bool)> = fs::read_dir(power_supplies)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| read(path, "type").as_deref() == Some("Battery"))
        // not a peripheral's (eg a wireless mouse's, always discharging)
        .filter(|path| read(path, "scope").as_deref() != Some("Device"))
        .filter_map(|path| {
            let capacity = read(&path, "capacity")?.parse().ok()?;
            Some((
                capacity,
                read(&path, "status").as_deref() == Some("Discharging"),
            ))
        })
        .collect();
    let count = u32::try_from(batteries.len())
        .ok()
        .filter(|&count| count > 0)?;
    let total: u32 = batteries
        .iter()
        .map(|&(capacity, _)| u32::from(capacity))
        .sum();
    Some((
        u8::try_from(total / count).ok()?,
        batteries.iter().any(|&(_, discharging)| discharging),
    ))
}

#[cfg(test)]
mod tests {
    use super::{read, warning};
    use std::fs;

    /// A power supply dir like sysfs'
    fn power_supplies(name: &str, supplies: &[(&str, &[(&str, &str)])]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sonamu-battery-{name}-{}", std::process::id()));
        for (supply, files) in supplies {
            fs::create_dir_all(dir.join(supply)).unwrap();
            for (file, content) in *files {
                fs::write(dir.join(supply).join(file), format!("{content}\n")).unwrap();
            }
        }
        dir
    }

    #[test]
    fn reads_the_system_batteries() {
        let dir = power_supplies(
            "system",
            &[
                ("AC", &[("type", "Mains")]),
                (
                    "BAT0",
                    &[
                        ("type", "Battery"),
                        ("capacity", "40"),
                        ("status", "Charging"),
                    ],
                ),
                (
                    "BAT1",
                    &[
                        ("type", "Battery"),
                        ("capacity", "60"),
                        ("status", "Discharging"),
                    ],
                ),
            ],
        );
        assert_eq!(read(&dir), Some((50, true)));
        fs::remove_dir_all(dir).unwrap();
    }

    /// A wireless mouse's battery is always discharging, and isn't what Sonamu runs on
    #[test]
    fn peripherals_batteries_dont_count() {
        let mouse: &[(&str, &str)] = &[
            ("type", "Battery"),
            ("scope", "Device"),
            ("capacity", "5"),
            ("status", "Discharging"),
        ];
        let dir = power_supplies(
            "mouse",
            &[("AC", &[("type", "Mains")]), ("hidpp_battery_0", mouse)],
        );
        assert_eq!(read(&dir), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn warns_once_per_threshold() {
        assert_eq!(warning(50, true, None), None);
        // the 20% one, not again at 19%
        assert_eq!(warning(20, true, None), Some(20));
        assert_eq!(warning(19, true, Some(20)), Some(20));
        // then the 10% one
        assert_eq!(warning(10, true, Some(20)), Some(10));
        assert_eq!(warning(5, true, Some(10)), Some(10));
        // charging resets
        assert_eq!(warning(5, false, Some(10)), None);
    }
}
