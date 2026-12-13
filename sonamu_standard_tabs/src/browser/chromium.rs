//! Sonamu's own Chromium (#163): one process with its own profile, driven over the DevTools protocol on a pipe
//! (`--remote-debugging-pipe`: fds 3 and 4, messages JSON ended by a NUL). Each page is an app window (`--app`: no
//! tab strip or toolbar), opened at a marker url (`data:,sonamu-<pid>-<n>`) so its app id names it for good
//! (`app_id`), then sent to its url.

use serde_json::{Value, json};
use sonamu_sttk::{nodular_applet::AppletWaker, session, standard_keybinds};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, PipeWriter, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
};

/// What a page tells its applet
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageEvent {
    /// Its url changed (its title comes as its window's, which Chromium keeps current; the protocol doesn't)
    Url(String),
    Loading(bool),
    /// It opened a link in a new window without a way back to it (eg `target=_blank`): that window is closed, and
    /// this url should open in a new page
    OpenPage(String),
}

/// Where a page's events go: sent, then the applet woken
pub struct Listener {
    pub events: Sender<PageEvent>,
    pub waker: AppletWaker,
}
impl Listener {
    fn send(&self, event: PageEvent) {
        if self.events.send(event).is_ok() {
            self.waker.wake();
        }
    }
}

/// A page Sonamu opened, until it's dropped (which closes it)
pub struct Page {
    marker: String,
    browser: Arc<Browser>,
}
impl Page {
    /// In a new app window, starting Chromium if it isn't running
    pub fn open(url: String, listener: Listener) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let marker = format!(
            "sonamu-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let entry = Entry {
            listener,
            target: None,
            session: None,
            url: Some(url),
            fresh: true,
        };
        let mut running = lock(&BROWSER);
        let browser = if let Some(browser) = running.as_ref().filter(|browser| browser.alive()) {
            let browser = Arc::clone(browser);
            lock(&browser.state).pages.insert(marker.clone(), entry);
            // it hands the url to the running instance and exits
            let mut helper = chromium_command();
            helper.arg(format!("--app={}", marker_url(&marker)));
            if let Err(err) = sonamu_common::spawn_reaped(&mut helper) {
                lock(&browser.state).pages.remove(&marker);
                return Err(err);
            }
            browser
        } else {
            let browser = Browser::launch(&marker, entry)?;
            *running = Some(Arc::clone(&browser));
            browser
        };
        Ok(Self { marker, browser })
    }

    /// Its window's app id, fixed by the url it opened at (Chromium's `chrome-<app name>-<profile>`)
    pub fn app_id(&self) -> String {
        app_id(&self.marker)
    }

    /// Goes to `url` (once it's attached, if it isn't yet)
    pub fn navigate(&self, url: String) {
        let mut state = lock(&self.browser.state);
        let Some(entry) = state.pages.get_mut(&self.marker) else {
            return;
        };
        match &entry.session {
            Some(session) => {
                self.browser
                    .send("Page.navigate", &json!({ "url": url }), Some(session));
            }
            None => entry.url = Some(url),
        }
    }

    pub fn back(&self) {
        self.go(-1);
    }

    pub fn forward(&self) {
        self.go(1);
    }

    /// Moves `offset` entries in its history (asked first, then gone to, as the browser's buttons do: a page can't
    /// stop it)
    fn go(&self, offset: i64) {
        let mut state = lock(&self.browser.state);
        if let Some(session) = state
            .pages
            .get(&self.marker)
            .and_then(|entry| entry.session.clone())
        {
            let id = self
                .browser
                .send("Page.getNavigationHistory", &json!({}), Some(&session));
            state.waiting.insert(id, Waiting::Go(offset));
        }
    }

    pub fn reload(&self) {
        self.on_session("Page.reload", &json!({}));
    }

    /// Sends it to the page if it's attached
    fn on_session(&self, method: &str, params: &Value) {
        let state = lock(&self.browser.state);
        if let Some(session) = state
            .pages
            .get(&self.marker)
            .and_then(|entry| entry.session.as_deref())
        {
            self.browser.send(method, params, Some(session));
        }
    }
}
impl Drop for Page {
    /// Closes its window, which nothing else shows
    fn drop(&mut self) {
        let entry = lock(&self.browser.state).pages.remove(&self.marker);
        if let Some(target) = entry.and_then(|entry| entry.target) {
            self.browser
                .send("Target.closeTarget", &json!({ "targetId": target }), None);
        }
    }
}

/// The running Chromium, if any
static BROWSER: Mutex<Option<Arc<Browser>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Browser {
    /// To its fd 3
    writer: Mutex<PipeWriter>,
    next_id: AtomicU64,
    /// Until its pipe ends (it exited)
    alive: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By marker
    pages: HashMap<String, Entry>,
    /// Calls whose answer is used, by id
    waiting: HashMap<u64, Waiting>,
    /// Windows our pages opened without a way back (`canAccessOpener` false) whose url isn't known yet: their
    /// opener's marker, by target id
    orphans: HashMap<String, String>,
}

enum Waiting {
    /// `Target.attachToTarget` for the page with this marker: its session
    Attach(String),
    /// `Page.getNavigationHistory`: the entry this far from the current one is gone to
    Go(i64),
}

struct Entry {
    listener: Listener,
    target: Option<String>,
    /// Its flat-mode session, once attached
    session: Option<String>,
    /// To go to once attached
    url: Option<String>,
    /// Its history still holds the marker url, cleared once its first url commits
    fresh: bool,
}

impl Browser {
    /// Starts Chromium at the page's marker url, reading its pipe on a thread
    fn launch(marker: &str, entry: Entry) -> io::Result<Arc<Self>> {
        let (chromium_reads, writer) = io::pipe()?;
        let (reader, chromium_writes) = io::pipe()?;
        let mut command = chromium_command();
        command.args([
            "--remote-debugging-pipe",
            "--no-first-run",
            "--no-default-browser-check",
            &format!("--app={}", marker_url(marker)),
        ]);
        let (read, write) = (chromium_reads.as_raw_fd(), chromium_writes.as_raw_fd());
        // SAFETY: only async-signal-safe calls (`fcntl`, `dup2`, `close`) between fork and exec
        unsafe {
            command.pre_exec(move || pipe_fds(read, write));
        }
        let mut child = command.spawn()?;
        // Chromium holds its ends now
        drop((chromium_reads, chromium_writes));
        std::thread::spawn(move || child.wait());

        let browser = Arc::new(Self {
            writer: Mutex::new(writer),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            state: Mutex::new(State::default()),
        });
        lock(&browser.state).pages.insert(marker.to_owned(), entry);
        let reading = Arc::clone(&browser);
        std::thread::spawn(move || reading.read(BufReader::new(reader)));
        // existing targets are told too
        browser.send(
            "Target.setDiscoverTargets",
            &json!({ "discover": true }),
            None,
        );
        Ok(browser)
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Sends a call, returning its id. Its answer is only read for `waiting` calls.
    fn send(&self, method: &str, params: &Value, session: Option<&str>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        if let Err(err) = lock(&self.writer).write_all(&bytes) {
            log::warn!("Chromium's pipe: {err}");
        }
        id
    }

    /// Handles its messages until it exits
    fn read(&self, mut reader: impl BufRead) {
        let mut message = Vec::new();
        loop {
            message.clear();
            match reader.read_until(0, &mut message) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if message.last() == Some(&0) {
                message.pop();
            }
            match serde_json::from_slice(&message) {
                Ok(message) => self.handle(&message),
                Err(err) => log::warn!("Chromium sent something that isn't JSON: {err}"),
            }
        }
        self.alive.store(false, Ordering::Relaxed);
    }

    fn handle(&self, message: &Value) {
        let mut state = lock(&self.state);
        let state = &mut *state;
        let params = &message["params"];
        let info = &params["targetInfo"];
        let target = info["targetId"].as_str().unwrap_or_default();
        let url = info["url"].as_str().unwrap_or_default();
        match message["method"].as_str() {
            Some("Target.targetCreated") if info["type"] == "page" => {
                if let Some((marker, entry)) = state
                    .pages
                    .iter_mut()
                    .find(|(marker, _)| url == marker_url(marker))
                {
                    entry.target = Some(target.to_owned());
                    let id = self.send(
                        "Target.attachToTarget",
                        &json!({ "targetId": target, "flatten": true }),
                        None,
                    );
                    state.waiting.insert(id, Waiting::Attach(marker.clone()));
                } else if url.starts_with(MARKER_URL) {
                    // its page was dropped before it opened
                    self.send("Target.closeTarget", &json!({ "targetId": target }), None);
                } else if info["canAccessOpener"] == false
                    && let Some(opener) = info["openerId"].as_str()
                    && let Some((marker, _)) = by_target(&mut state.pages, opener)
                {
                    state.orphans.insert(target.to_owned(), marker.clone());
                }
            }
            Some("Target.targetInfoChanged") => {
                if let Some((marker, entry)) = by_target(&mut state.pages, target) {
                    if url != marker_url(marker) {
                        entry.listener.send(PageEvent::Url(url.to_owned()));
                        // its url committed (`Page.frameNavigated` may come before `Page.enable` took)
                        if entry.fresh
                            && let Some(session) = &entry.session
                        {
                            entry.fresh = false;
                            self.send("Page.resetNavigationHistory", &json!({}), Some(session));
                        }
                    }
                } else if !url.is_empty()
                    && let Some(opener) = state.orphans.remove(target)
                {
                    self.send("Target.closeTarget", &json!({ "targetId": target }), None);
                    if let Some(entry) = state.pages.get(&opener) {
                        entry.listener.send(PageEvent::OpenPage(url.to_owned()));
                    }
                }
            }
            Some("Target.targetDestroyed") => {
                let target = params["targetId"].as_str().unwrap_or_default();
                state.orphans.remove(target);
                if let Some((_, entry)) = by_target(&mut state.pages, target) {
                    entry.target = None;
                    entry.session = None;
                }
            }
            Some(method @ ("Page.frameStartedLoading" | "Page.frameStoppedLoading")) => {
                // its main frame's id is its target's
                if let Some((_, entry)) = by_target(
                    &mut state.pages,
                    params["frameId"].as_str().unwrap_or_default(),
                ) {
                    entry
                        .listener
                        .send(PageEvent::Loading(method == "Page.frameStartedLoading"));
                }
            }
            None => self.answered(state, message),
            Some(_) => {}
        }
    }

    /// The answer to a `waiting` call
    fn answered(&self, state: &mut State, message: &Value) {
        let result = &message["result"];
        match message["id"]
            .as_u64()
            .and_then(|id| state.waiting.remove(&id))
        {
            Some(Waiting::Attach(marker)) => {
                if let Some(entry) = state.pages.get_mut(&marker)
                    && let Some(session) = result["sessionId"].as_str()
                {
                    entry.session = Some(session.to_owned());
                    self.send("Page.enable", &json!({}), Some(session));
                    if let Some(url) = entry.url.take() {
                        self.send("Page.navigate", &json!({ "url": url }), Some(session));
                    }
                }
            }
            Some(Waiting::Go(offset)) => {
                let index = result["currentIndex"]
                    .as_i64()
                    .and_then(|current| usize::try_from(current + offset).ok());
                if let Some(id) = index.and_then(|index| result["entries"][index]["id"].as_i64()) {
                    self.send(
                        "Page.navigateToHistoryEntry",
                        &json!({ "entryId": id }),
                        message["sessionId"].as_str(),
                    );
                }
            }
            None => {}
        }
    }
}

/// The page showing `target`, with its marker
fn by_target<'a>(
    pages: &'a mut HashMap<String, Entry>,
    target: &str,
) -> Option<(&'a String, &'a mut Entry)> {
    pages
        .iter_mut()
        .find(|(_, entry)| entry.target.as_deref() == Some(target))
}

/// Chromium with Sonamu's profile, the settings' arguments, and Wayland
fn chromium_command() -> Command {
    let mut command = Command::new(standard_keybinds::chromium());
    command
        .arg(format!("--user-data-dir={}", profile_dir().display()))
        .arg("--ozone-platform=wayland")
        .args(&sonamu_common::settings::get().chromium.args);
    sonamu_common::connect_wl_client(&mut command);
    command
}

/// `$XDG_DATA_HOME/sonamu/chromium`, apart from the user's own Chromium profile (whose instance would take our
/// windows)
fn profile_dir() -> PathBuf {
    session::xdg_dir("XDG_DATA_HOME", ".local/share")
        .unwrap_or_else(std::env::temp_dir)
        .join("sonamu/chromium")
}

/// Puts the pipe's ends at fds 3 (Chromium reads) and 4 (it writes), in the child before exec
fn pipe_fds(read: i32, write: i32) -> io::Result<()> {
    // SAFETY: plain fd calls; moved above 4 first, so neither `dup2` overwrites the other's source
    unsafe {
        let read = libc::fcntl(read, libc::F_DUPFD, 5);
        let write = libc::fcntl(write, libc::F_DUPFD, 5);
        if read < 0 || write < 0 || libc::dup2(read, 3) < 0 || libc::dup2(write, 4) < 0 {
            return Err(io::Error::last_os_error());
        }
        libc::close(read);
        libc::close(write);
    }
    Ok(())
}

/// What every marker url starts with
const MARKER_URL: &str = "data:,sonamu-";

/// `marker` is `sonamu-<pid>-<n>`
fn marker_url(marker: &str) -> String {
    format!("data:,{marker}")
}

/// Chromium names an app window `chrome-<app name>-<profile>`, the app name from its url's host and path (`_` for
/// what isn't allowed): `data:,<marker>` gives `_,<marker>`
fn app_id(marker: &str) -> String {
    format!("chrome-_,{marker}-Default")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Chromium named the window opened at `data:,sonamu-11` (checked by hand)
    #[test]
    fn app_id_is_chromiums() {
        assert_eq!(marker_url("sonamu-11"), "data:,sonamu-11");
        assert_eq!(app_id("sonamu-11"), "chrome-_,sonamu-11-Default");
    }
}
