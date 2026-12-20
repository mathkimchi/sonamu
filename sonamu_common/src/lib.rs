//! For things that are used by both the manager and subapps.

pub mod alacritty_theme;
pub mod clipboard;
pub mod msg;
pub mod notification;
pub mod sap;
pub mod settings;
pub mod settings_file;
pub use sonamu_command as command;
pub use sonamu_sync as sync;
pub mod utils;

/// Set by the runner to its wl socket's name.
/// Not `WAYLAND_DISPLAY` itself: see `AppletRunner::run`.
pub const WAYLAND_DISPLAY_ENV: &str = "SONAMU_WAYLAND_DISPLAY";

/// In the root's buffer mode (Super+Esc): every key goes to the root, and the runner skips settings and `keymap.set`
/// bindings that would take typing (keys with a symbol, without Super)
pub static BUFFER_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The root's pinned side view (history, project) has the keyboard (a click on it, Super+H): plain keys go to the
/// root, like in buffer mode
pub static SIDE_VIEW_KEYS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Applets recording a keybind (`Capture`s held): every key goes to the focused applet; settings, `keymap.set` and
/// the root's bindings are skipped. A count, so a new capture can start before the old one drops
static KEY_CAPTURE: std::sync::Mutex<KeyCapture> =
    std::sync::Mutex::new(KeyCapture { held: 0, ended: 0 });

struct KeyCapture {
    /// `Capture`s started since the last `end_capture` and not dropped yet
    held: usize,
    /// How many times `end_capture` ended them all, to tell those `Capture`s from newer ones
    ended: usize,
}

fn key_capture() -> std::sync::MutexGuard<'static, KeyCapture> {
    KEY_CAPTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether keys are being captured
pub fn capturing() -> bool {
    key_capture().held > 0
}

/// Ends every capture, eg when focus leaves the applet capturing (its `Capture`s then do nothing)
pub fn end_capture() {
    let mut capture = key_capture();
    capture.held = 0;
    capture.ended += 1;
}

/// Holds `KEY_CAPTURE` on; dropping it (eg its applet closing) ends the capture
#[must_use = "the capture ends when it's dropped"]
pub struct Capture {
    /// `KeyCapture::ended` when it started
    ended: usize,
}
impl Capture {
    pub fn start() -> Self {
        let mut capture = key_capture();
        capture.held += 1;
        Self {
            ended: capture.ended,
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        let mut capture = key_capture();
        // one that `end_capture` ended isn't counted anymore
        if capture.ended == self.ended {
            capture.held -= 1;
        }
    }
}

/// Sonamu runs on the monitor as the actual compositor, not in a window (eg a test run); set before any client starts
pub static ON_TTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Connects the process to Sonamu if it's a wl client, with the settings' `env`.
/// Run from the dev shell, leaves out its `LD_LIBRARY_PATH`, which overrides clients' own libraries (#153: Signal
/// got the shell's OpenSSL instead of its BoringSSL).
pub fn connect_wl_client(command: &mut std::process::Command) -> &mut std::process::Command {
    command.envs(&settings::get().env);
    if let Some(socket) = std::env::var_os(WAYLAND_DISPLAY_ENV) {
        command.env("WAYLAND_DISPLAY", socket);
    }
    if std::env::var_os("IN_NIX_SHELL").is_some() {
        command.env_remove("LD_LIBRARY_PATH");
    }
    command
}

/// Starts it without waiting, but reaps it on a thread when it exits, so it doesn't stay a zombie
pub fn spawn_reaped(command: &mut std::process::Command) -> std::io::Result<()> {
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, since captures are global: a new capture before the old one's dropped (eg recording another bind)
    /// keeps capturing, and one ended by `end_capture` (focus left its applet) doesn't end a newer one when it drops
    #[test]
    fn captures() {
        drop(Capture::start());
        assert!(!capturing());

        let first = Capture::start();
        let second = Capture::start();
        drop(first);
        assert!(capturing());
        drop(second);
        assert!(!capturing());

        let ended = Capture::start();
        end_capture();
        assert!(!capturing());
        let newer = Capture::start();
        drop(ended);
        assert!(capturing());
        drop(newer);
        assert!(!capturing());
    }
}
