//! Sonamu's own Chromium (#163): one process with its own profile, driven over the DevTools protocol on a pipe
//! (`--remote-debugging-pipe`: fds 3 and 4, messages JSON ended by a NUL). Each page is an app window (`--app`: no
//! tab strip or toolbar), opened at a marker url (`data:,sonamu-<pid>-<n>`) so its app id names it for good
//! (`app_id`), then sent to its url, or its history rebuilt (`Restore`).

use base64::Engine;
use serde_json::{Value, json};
use sonamu_sttk::{icons, nodular_applet::AppletWaker, session, standard_keybinds};
use sonamu_ui::ui_element::Image;
use std::{
    collections::{HashMap, VecDeque},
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
#[derive(Debug, Clone, PartialEq)]
pub enum PageEvent {
    /// Its url changed (its title comes as its window's, which Chromium keeps current; the protocol doesn't)
    Url(String),
    /// Its back/forward list, after its url changed
    History(History),
    Loading(bool),
    /// Its favicon, fetched after each load (`FAVICON_URL`); `None`: it has none
    Favicon(Option<Image>),
    /// It opened a new window (eg a `target=_blank` link, `window.open`): that window is closed, and this url should
    /// open in a new page, its child (a window that kept a way back, eg a sign-in popup, loses it)
    OpenPage(String),
}

/// A page's back/forward list
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    pub urls: Vec<String>,
    /// Index of the url it's at
    pub current: usize,
}
impl History {
    /// Just `url`
    pub fn of(url: String) -> Self {
        Self {
            urls: vec![url],
            current: 0,
        }
    }

    pub fn url(&self) -> &str {
        &self.urls[self.current]
    }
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
    /// In a new app window with `history` (rebuilt: `Restore`), starting Chromium if it isn't running
    pub fn open(history: &History, listener: Listener) -> io::Result<Self> {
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
            restore: Restore::new(history),
            fresh: true,
            loads: 0,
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
                // it stops rebuilding its history
                if entry.restore.take().is_some_and(|restore| restore.faking) {
                    self.browser
                        .send("Fetch.disable", &json!({}), Some(session));
                }
                self.browser
                    .send("Page.navigate", &json!({ "url": url }), Some(session));
            }
            None => entry.restore = Restore::new(&History::of(url)),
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

    /// It was clicked in: a new window without an opener (eg a Ctrl+click's tab) is taken as its
    pub fn clicked(&self) {
        lock(&self.browser.state).clicked = Some(self.marker.clone());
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
    /// Windows our pages opened whose url isn't known yet: their opener's marker, by target id
    orphans: HashMap<String, String>,
    /// The page last clicked in (`Page::clicked`)
    clicked: Option<String>,
    /// Downloads not finished yet: their suggested file name, by guid
    downloads: HashMap<String, String>,
}

enum Waiting {
    /// `Target.attachToTarget` for the page with this marker: its session
    Attach(String),
    /// `Page.getNavigationHistory`: the entry this far from the current one is gone to
    Go(i64),
    /// `Page.getNavigationHistory`: told to its page (by session)
    History,
    /// `Runtime.evaluate` of `FAVICON_URL` after its page's load `Entry::loads` was this
    FaviconUrl(u64),
    /// `Network.loadNetworkResource` of its favicon
    FaviconLoad(u64),
    /// `IO.read` of its favicon's `stream`, with what was read before
    FaviconRead {
        load: u64,
        stream: String,
        data: Vec<u8>,
    },
}

struct Entry {
    listener: Listener,
    target: Option<String>,
    /// Its flat-mode session, once attached
    session: Option<String>,
    /// Its history to build once attached, until built
    restore: Option<Restore>,
    /// Its history still holds the marker url, cleared once its first url commits
    fresh: bool,
    /// Loads started or stopped: a favicon fetched for an earlier one is dropped
    loads: u64,
}

impl Browser {
    /// Starts Chromium at the page's marker url, reading its pipe on a thread
    fn launch(marker: &str, entry: Entry) -> io::Result<Arc<Self>> {
        let (chromium_reads, writer) = io::pipe()?;
        let (reader, chromium_writes) = io::pipe()?;
        let mut command = chromium_command();
        command.args([
            "--remote-debugging-pipe",
            // The pipe sets `navigator.webdriver`, so Google refuses sign-in ("may not be secure")
            "--disable-blink-features=AutomationControlled",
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
        // saved where Chromium saves them, and told: an app window has no toolbar to show them
        browser.send(
            "Browser.setDownloadBehavior",
            &json!({ "behavior": "default", "eventsEnabled": true }),
            None,
        );
        Ok(browser)
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// `entry`'s url is `url` now: if it's rebuilding its history, the next url is gone to, or once rebuilt, the
    /// current one loaded. Else its history is asked for. A call whose answer is used, with its id.
    fn committed(&self, entry: &mut Entry, url: &str, session: &str) -> Option<(u64, Waiting)> {
        if let Some(restore) = entry.restore.as_mut().filter(|restore| restore.faking) {
            // else eg its title changed
            if restore.urls.front().is_none_or(|next| next != url) {
                return None;
            }
            restore.urls.pop_front();
            if let Some(next) = restore.urls.front() {
                self.send("Page.navigate", &json!({ "url": next }), Some(session));
                return None;
            }
            let back = restore.back;
            entry.restore = None;
            self.send("Fetch.disable", &json!({}), Some(session));
            if back == 0 {
                self.send("Page.reload", &json!({}), Some(session));
                return None;
            }
            let id = self.send("Page.getNavigationHistory", &json!({}), Some(session));
            return Some((id, Waiting::Go(-back)));
        }
        // its one url committed (perhaps redirected)
        entry.restore = None;
        let id = self.send("Page.getNavigationHistory", &json!({}), Some(session));
        Some((id, Waiting::History))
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
                } else if !url.starts_with("devtools://")
                    // a popup that posts back to its opener (eg sign-in) stays Chromium's window
                    && info["canAccessOpener"] != true
                    && let Some(opener) = opener(state, info["openerId"].as_str())
                {
                    state.orphans.insert(target.to_owned(), opener);
                }
            }
            Some("Target.targetInfoChanged") => {
                if let Some((marker, entry)) = by_target(&mut state.pages, target) {
                    if url != marker_url(marker) {
                        entry.listener.send(PageEvent::Url(url.to_owned()));
                        // its url committed (`Page.frameNavigated` may come before `Page.enable` took)
                        if let Some(session) = entry.session.clone() {
                            if entry.fresh {
                                entry.fresh = false;
                                self.send(
                                    "Page.resetNavigationHistory",
                                    &json!({}),
                                    Some(&session),
                                );
                            }
                            if let Some((id, waiting)) = self.committed(entry, url, &session) {
                                state.waiting.insert(id, waiting);
                            }
                        }
                    }
                } else if !url.is_empty()
                    // `window.open()` commits it first; a url may follow
                    && url != "about:blank"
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
            Some("Fetch.requestPaused") => {
                let session = message["sessionId"].as_str();
                let faking = by_session(&mut state.pages, session.unwrap_or_default())
                    .and_then(|entry| entry.restore.as_ref())
                    .is_some_and(|restore| restore.faking);
                let request = json!({ "requestId": params["requestId"] });
                if faking {
                    let mut fake = request;
                    fake["responseCode"] = 200.into();
                    fake["responseHeaders"] = json!([
                        { "name": "Content-Type", "value": "text/html" },
                        // nor cached
                        { "name": "Cache-Control", "value": "no-store" },
                    ]);
                    fake["body"] = FAKE_PAGE.into();
                    self.send("Fetch.fulfillRequest", &fake, session);
                } else {
                    self.send("Fetch.continueRequest", &request, session);
                }
            }
            Some(method @ ("Page.frameStartedLoading" | "Page.frameStoppedLoading")) => {
                let frame = params["frameId"].as_str().unwrap_or_default();
                self.loading(state, frame, method == "Page.frameStartedLoading");
            }
            Some(method @ ("Browser.downloadWillBegin" | "Browser.downloadProgress")) => {
                download(&mut state.downloads, method, params);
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
                    if let Some(restore) = &entry.restore {
                        if restore.faking {
                            let documents =
                                json!([{ "urlPattern": "*", "resourceType": "Document" }]);
                            self.send(
                                "Fetch.enable",
                                &json!({ "patterns": documents }),
                                Some(session),
                            );
                        }
                        self.send(
                            "Page.navigate",
                            &json!({ "url": restore.urls[0] }),
                            Some(session),
                        );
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
            Some(Waiting::History) => {
                let urls: Option<Vec<String>> = result["entries"].as_array().map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry["url"].as_str().map(str::to_owned))
                        .collect()
                });
                let current = result["currentIndex"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok());
                if let Some((urls, current)) = urls
                    .zip(current)
                    .filter(|(urls, current)| current < &urls.len())
                    && let Some(entry) = by_session(
                        &mut state.pages,
                        message["sessionId"].as_str().unwrap_or_default(),
                    )
                {
                    entry
                        .listener
                        .send(PageEvent::History(History { urls, current }));
                }
            }
            Some(waiting) => self.favicon_step(state, waiting, message),
            None => {}
        }
    }

    /// A page's main frame (its id is its target's) started or stopped loading: once stopped, its favicon is
    /// fetched, as Chromium's window icon isn't it when cached (#189)
    fn loading(&self, state: &mut State, frame: &str, started: bool) {
        let Some((_, entry)) = by_target(&mut state.pages, frame) else {
            return;
        };
        entry.listener.send(PageEvent::Loading(started));
        entry.loads += 1;
        if !started && let Some(session) = &entry.session {
            let expression = json!({ "expression": FAVICON_URL, "returnByValue": true });
            let id = self.send("Runtime.evaluate", &expression, Some(session));
            state.waiting.insert(id, Waiting::FaviconUrl(entry.loads));
        }
    }

    /// The answer to a favicon fetch's step: its next step, else the favicon told
    fn favicon_step(&self, state: &mut State, waiting: Waiting, message: &Value) {
        let result = &message["result"];
        match waiting {
            Waiting::FaviconUrl(load) => {
                let session = message["sessionId"].as_str().unwrap_or_default();
                let Some(entry) = loaded(state, session, load) else {
                    return;
                };
                match (result["result"]["value"].as_str(), &entry.target) {
                    (Some(url), Some(frame)) if !url.is_empty() => {
                        let options = json!({ "disableCache": false, "includeCredentials": false });
                        let params = json!({ "frameId": frame, "url": url, "options": options });
                        let id = self.send("Network.loadNetworkResource", &params, Some(session));
                        state.waiting.insert(id, Waiting::FaviconLoad(load));
                    }
                    _ => entry.listener.send(PageEvent::Favicon(None)),
                }
            }
            Waiting::FaviconLoad(load) => {
                let session = message["sessionId"].as_str().unwrap_or_default();
                let Some(entry) = loaded(state, session, load) else {
                    return;
                };
                let resource = &result["resource"];
                match resource["stream"]
                    .as_str()
                    .filter(|_| resource["success"] == true)
                {
                    Some(stream) => {
                        let id = self.send("IO.read", &json!({ "handle": stream }), Some(session));
                        let data = Vec::new();
                        let stream = stream.to_owned();
                        state
                            .waiting
                            .insert(id, Waiting::FaviconRead { load, stream, data });
                    }
                    None => entry.listener.send(PageEvent::Favicon(None)),
                }
            }
            Waiting::FaviconRead {
                load,
                stream,
                mut data,
            } => {
                let session = message["sessionId"].as_str().unwrap_or_default();
                let chunk = result["data"].as_str().and_then(|chunk| {
                    if result["base64Encoded"] == true {
                        base64::engine::general_purpose::STANDARD.decode(chunk).ok()
                    } else {
                        Some(chunk.as_bytes().to_vec())
                    }
                });
                let entry = loaded(state, session, load);
                if let (Some(entry), Some(chunk)) = (&entry, chunk) {
                    data.extend(chunk);
                    if result["eof"] != true && data.len() <= MAX_FAVICON_BYTES {
                        let id = self.send("IO.read", &json!({ "handle": stream }), Some(session));
                        state
                            .waiting
                            .insert(id, Waiting::FaviconRead { load, stream, data });
                        return;
                    }
                    entry
                        .listener
                        .send(PageEvent::Favicon(icons::decode(&data)));
                }
                self.send("IO.close", &json!({ "handle": stream }), Some(session));
            }
            _ => {}
        }
    }
}

/// The page attached as `session`, if `load` is still its last (`Entry::loads`)
fn loaded<'a>(state: &'a mut State, session: &str, load: u64) -> Option<&'a mut Entry> {
    by_session(&mut state.pages, session).filter(|entry| entry.loads == load)
}

/// A page's favicon's url: its smallest icon of at least 32 px, else its last (browsers take the last of equals),
/// else `/favicon.ico` on http(s); empty for none
const FAVICON_URL: &str = r#"(() => {
    const links = [...document.querySelectorAll('link[rel~="icon" i][href]')];
    const size = (link) => link.sizes.contains("any")
        ? Infinity
        : Math.max(0, ...[...link.sizes].map((size) => parseInt(size) || 0));
    const big = links.filter((link) => size(link) >= 32).sort((a, b) => size(a) - size(b));
    const icon = big[0] ?? links.at(-1);
    if (icon) return icon.href;
    return /^https?:$/.test(location.protocol) ? location.origin + "/favicon.ico" : "";
})()"#;

/// Past this, a favicon isn't read further (and won't decode)
const MAX_FAVICON_BYTES: usize = 1 << 20;

/// A page's history rebuilt (Chromium's protocol can't set it): each url gone to in turn, faked (`Fetch` answers
/// with an empty page: `FAKE_PAGE`, which nothing keeps), then the current one loaded for real. Just one url: it's
/// just loaded. Unlike Chromium's own restore, scroll positions and form contents aren't kept, and a POST is a GET.
struct Restore {
    /// Still to go to, the next one being loaded
    urls: VecDeque<String>,
    /// Entries back from the last one it ends at
    back: i64,
    /// `Fetch` is enabled
    faking: bool,
}

impl Restore {
    /// None for no urls. Only urls a navigation commits are kept (else it'd wait for the commit forever), the
    /// current one always, and none the same as the one before (a navigation to the same url adds no entry).
    fn new(history: &History) -> Option<Self> {
        let mut urls = VecDeque::new();
        let mut back = 0;
        for (index, url) in history.urls.iter().enumerate() {
            let current = index == history.current;
            if current || urls.back() != Some(url) && rebuildable(url) {
                if urls.back() != Some(url) {
                    urls.push_back(url.clone());
                }
                // counting those after it
                back = if current { 0 } else { back + 1 };
            }
        }
        (!urls.is_empty()).then_some(Self {
            faking: urls.len() > 1,
            urls,
            back,
        })
    }
}

/// A url `Restore` can go to: Chromium commits it however it loads
fn rebuildable(url: &str) -> bool {
    ["http://", "https://", "file://", "data:", "about:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

/// A fake history entry's page (base64): shown again from the back/forward cache, it loads for real
const FAKE_PAGE: &str = "PHNjcmlwdD5hZGRFdmVudExpc3RlbmVyKCdwYWdlc2hvdycsZT0+ZS5wZXJzaXN0ZWQmJmxvY2F0aW9uLnJlbG9hZCgpKTwvc2NyaXB0Pg==";

/// Which page opened a new window: its opener if it's ours, else (none named: eg a Ctrl+click's tab, which
/// Chromium opens itself) the page last clicked in, else any
fn opener(state: &mut State, opener: Option<&str>) -> Option<String> {
    match opener {
        Some(opener) => by_target(&mut state.pages, opener).map(|(marker, _)| marker.clone()),
        None => state
            .clicked
            .clone()
            .filter(|marker| state.pages.contains_key(marker))
            .or_else(|| state.pages.keys().next().cloned()),
    }
}

/// A download began, or progressed: once it completed, its file name is shown in a notification
fn download(downloads: &mut HashMap<String, String>, method: &str, params: &Value) {
    if method == "Browser.downloadWillBegin" {
        if let (Some(guid), Some(name)) = (
            params["guid"].as_str(),
            params["suggestedFilename"].as_str(),
        ) {
            downloads.insert(guid.to_owned(), name.to_owned());
        }
    } else if let Some(name) = download_progress(downloads, params) {
        sonamu_common::notification::send("Downloaded".to_owned(), name);
    }
}

/// A download's progress (`Browser.downloadProgress`): once it ended, it's forgotten, and if it completed, the name
/// of the file it was saved as
fn download_progress(downloads: &mut HashMap<String, String>, params: &Value) -> Option<String> {
    let guid = params["guid"].as_str()?;
    if params["state"] == "inProgress" {
        return None;
    }
    let suggested = downloads.remove(guid)?;
    (params["state"] == "completed").then(|| {
        params["filePath"]
            .as_str()
            .and_then(|path| std::path::Path::new(path).file_name())
            .map_or(suggested, |name| name.to_string_lossy().into_owned())
    })
}

/// The page attached as `session`
fn by_session<'a>(pages: &'a mut HashMap<String, Entry>, session: &str) -> Option<&'a mut Entry> {
    pages
        .values_mut()
        .find(|entry| entry.session.as_deref() == Some(session))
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

    fn restore(urls: &[&str], current: usize) -> (Vec<String>, i64) {
        let history = History {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            current,
        };
        let restore = Restore::new(&history).expect("a url");
        (restore.urls.into(), restore.back)
    }

    #[test]
    fn restore_goes_through_its_history() {
        let (a, b, c) = ("https://a/", "https://b/", "https://c/");
        assert_eq!(
            restore(&[a, b, c], 1),
            (vec![a.into(), b.into(), c.into()], 1)
        );
        assert_eq!(restore(&[a, b, c], 2).1, 0);
        // a same-url navigation adds no entry, nor does a url it can't be sure commits
        assert_eq!(
            restore(&[a, a, "chrome://settings", b, b, c], 4),
            (vec![a.into(), b.into(), c.into()], 1)
        );
        // the current url is kept whatever it is
        assert_eq!(
            restore(&[a, "chrome://settings"], 1),
            (vec![a.into(), "chrome://settings".into()], 0)
        );
        let single = Restore::new(&History::of(a.into())).expect("a url");
        assert!(!single.faking);
    }

    #[test]
    fn a_finished_download_is_told_by_its_file_name() {
        let mut downloads = HashMap::new();
        downloads.insert("a".to_owned(), "essay.docx".to_owned());
        assert_eq!(
            download_progress(
                &mut downloads,
                &json!({ "guid": "a", "state": "inProgress" })
            ),
            None
        );
        // the file it was saved as, eg renamed to not overwrite one
        let completed = json!({ "guid": "a", "state": "completed", "filePath": "/home/u/Downloads/essay (1).docx" });
        assert_eq!(
            download_progress(&mut downloads, &completed),
            Some("essay (1).docx".to_owned())
        );
        assert!(downloads.is_empty());
        // without a path: its suggested name
        downloads.insert("b".to_owned(), "b.pdf".to_owned());
        assert_eq!(
            download_progress(
                &mut downloads,
                &json!({ "guid": "b", "state": "completed" })
            ),
            Some("b.pdf".to_owned())
        );
        downloads.insert("c".to_owned(), "c.pdf".to_owned());
        assert_eq!(
            download_progress(&mut downloads, &json!({ "guid": "c", "state": "canceled" })),
            None
        );
        assert!(downloads.is_empty());
    }

    /// As Chromium named the window opened at `data:,sonamu-11` (checked by hand)
    #[test]
    fn app_id_is_chromiums() {
        assert_eq!(marker_url("sonamu-11"), "data:,sonamu-11");
        assert_eq!(app_id("sonamu-11"), "chrome-_,sonamu-11-Default");
    }
}
