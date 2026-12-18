//! Desktop notifications: the freedesktop Notifications D-Bus API, which the notification daemon (eg DMS) shows.
//! Sent with `busctl`, like the runner's other D-Bus calls, so there is no D-Bus crate.

use std::{
    process::Command,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

/// Tries this many times, since the daemon may not be up yet (eg DMS still starting)
const ATTEMPTS: u32 = 10;
/// Between tries
const RETRY: Duration = Duration::from_secs(1);

/// A notification that replaces the last one sent through it, rather than piling up (eg settings reloads)
pub struct Replacing {
    /// The id of the last one shown (0: none yet). Locked while one is sent, so they are shown in order.
    shown: Mutex<u32>,
    /// How many were sent: one still trying gives way to a newer one
    sends: AtomicU32,
}
impl Replacing {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shown: Mutex::new(0),
            sends: AtomicU32::new(0),
        }
    }

    /// Shows `summary` and `body` on a thread, in place of this one's last notification if still shown.
    /// `critical` ones stay until dismissed.
    pub fn send(&'static self, summary: String, body: String, critical: bool) {
        let send = self.next_send();
        thread::spawn(move || {
            let notify = |replaces| notify(&summary, &body, critical, replaces);
            if let Err(err) = self.deliver(send, notify, RETRY) {
                log::warn!("Couldn't send the notification `{summary}`: {err}");
            }
        });
    }

    /// The number of a new send, the newest from now on
    fn next_send(&self) -> u32 {
        self.sends.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Shows send number `send` with `notify` (given the id to replace, gives the new one's), trying again every
    /// `retry`; the last error if it never worked. Dropped once a newer send was made, so an old one that
    /// took long (eg the daemon wasn't up) never replaces a newer one.
    fn deliver(
        &self,
        send: u32,
        mut notify: impl FnMut(u32) -> Result<u32, String>,
        retry: Duration,
    ) -> Result<(), String> {
        let mut last_error = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                thread::sleep(retry);
            }
            let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
            if self.sends.load(Ordering::Relaxed) != send {
                return Ok(());
            }
            match notify(*shown) {
                Ok(id) => {
                    *shown = id;
                    return Ok(());
                }
                Err(err) => {
                    log::debug!("Notification not sent yet: {err}");
                    last_error = err;
                }
            }
        }
        Err(last_error)
    }
}
impl Default for Replacing {
    fn default() -> Self {
        Self::new()
    }
}

/// Shows `summary` and `body` on a thread, beside the others shown (eg each finished download)
pub fn send(summary: String, body: String) {
    thread::spawn(move || {
        if let Err(err) = notify(&summary, &body, false, 0) {
            log::warn!("Couldn't send the notification `{summary}`: {err}");
        }
    });
}

/// Sends a notification (replacing `replaces` unless it is 0); its id
fn notify(summary: &str, body: &str, critical: bool, replaces: u32) -> Result<u32, String> {
    let output = Command::new("busctl")
        .args(["--user", "call", "--"])
        .args([
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "Notify",
            "susssasa{sv}i",
            "Sonamu",
            &replaces.to_string(),
            "",
            summary,
            body,
            // no actions
            "0",
        ])
        // hints: urgency (2 is critical), then the daemon's default timeout
        .args(if critical {
            &["1", "urgency", "y", "2"][..]
        } else {
            &["0"][..]
        })
        .arg("-1")
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    // `u 42`
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .nth(1)
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| "no id in the reply".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_send_gives_way_to_a_newer_one() {
        let notification = Replacing::new();
        let older = notification.next_send();
        let newer = notification.next_send();
        let shown = |replaces: u32| Ok(replaces + 7);
        assert_eq!(notification.deliver(newer, shown, Duration::ZERO), Ok(()));
        let not_shown = |_| panic!("the older one was sent");
        assert_eq!(
            notification.deliver(older, not_shown, Duration::ZERO),
            Ok(())
        );
        // the next one replaces the newer one's id
        let next = notification.next_send();
        let replacing = |replaces| {
            assert_eq!(replaces, 7);
            Ok(8)
        };
        assert_eq!(
            notification.deliver(next, replacing, Duration::ZERO),
            Ok(())
        );
    }

    #[test]
    fn tries_again_until_it_is_shown() {
        let notification = Replacing::new();
        let mut tries = 0;
        let send = notification.next_send();
        let third_works = |_| {
            tries += 1;
            if tries < 3 {
                Err("no daemon".to_owned())
            } else {
                Ok(1)
            }
        };
        assert_eq!(
            notification.deliver(send, third_works, Duration::ZERO),
            Ok(())
        );
        assert_eq!(tries, 3);
        let send = notification.next_send();
        let never = |_| Err("no daemon".to_owned());
        assert_eq!(
            notification.deliver(send, never, Duration::ZERO),
            Err("no daemon".to_owned())
        );
    }
}
