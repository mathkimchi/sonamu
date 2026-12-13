//! A prompt with its history, shared by the command hub (Luau by default) and the root's buffer line (the agent):
//! `!` Luau (`sonamu_script`), `$` shell, `?` a web search

use super::{
    PROMPT,
    agent::{self, Streamed},
    shell::{self, Shell},
};
use crate::standard_keybinds::{self, Browser};
use crate::ui::{bg, raised_bg as bar_bg};
use crate::ui::{
    fields::{Edit, TextInput},
    fill_row, put,
};
use serde_json::json;
use sonamu_common::command::Value;
use sonamu_common::settings::ERROR;
use sonamu_common::settings::Palette;
use sonamu_script::EvalHandle;
use sonamu_ui::color::Color;
use sonamu_ui::{
    text::Span,
    ui_element::{CharCellStyle, CharGrid, UIElement},
    ui_event::{KeyModifiers, KeySymbol},
};
use std::{
    fmt::Write as _,
    sync::{Arc, Mutex, PoisonError, atomic::AtomicBool, mpsc},
};

/// Kept; older ones are dropped
const MAX_ENTRIES: usize = 200;
/// Entered commands, for Up/Down; shared by every prompt (hubs and the buffer line), like nvim's cmdline history
static RECALL: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Longer outputs are cut off
const MAX_OUTPUT_LINES: usize = 500;
/// Longer prints are cut off (eg `$ yes`, which never ends): every redraw wraps them
const MAX_PRINTED_BYTES: usize = MAX_OUTPUT_LINES * 200;
/// Ends prints that were cut off
const PRINTS_CUT: &str = "... (cut off)\n";
/// The agent's last exchanges it's given
const MAX_CHAT_ENTRIES: usize = 20;

/// What an entered line runs: by its first char, else the prompt's default
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Agent,
    /// `!`
    Luau,
    /// `$`
    Shell,
    /// `?`: a Google search in a new browser page (run as Luau: `search_code`)
    Search,
}
impl Kind {
    /// The kind of `line` and the rest of it
    fn of(line: &str, default: Self) -> (Self, &str) {
        let kind = match line.chars().next() {
            Some('!') => Self::Luau,
            Some('$') => Self::Shell,
            Some('?') => Self::Search,
            _ => return (default, line),
        };
        (kind, &line[1..])
    }
}

pub(crate) enum Output {
    Text(String),
    Error(String),
    /// Still running on the script thread
    Running(u64),
}

pub(crate) struct Entry {
    pub kind: Kind,
    /// As typed (with its prefix)
    pub command: String,
    /// Its `print`s so far
    pub printed: String,
    pub output: Output,
    /// The agent's messages after the user's (replies, tool calls and results), for later turns
    pub messages: Vec<serde_json::Value>,
}

/// An entry running
struct Eval {
    job: u64,
    running: Running,
}
enum Running {
    /// On the script thread
    Luau {
        handle: EvalHandle,
        outputs: mpsc::Receiver<sonamu_script::Output>,
    },
    Agent {
        cancel: Arc<AtomicBool>,
        outputs: mpsc::Receiver<Streamed>,
    },
    Shell {
        shell: Shell,
        outputs: mpsc::Receiver<Streamed>,
    },
}
impl Running {
    fn cancel(&self) {
        match self {
            Self::Luau { handle, .. } => handle.cancel(),
            Self::Agent { cancel, .. } => cancel.store(true, std::sync::atomic::Ordering::Relaxed),
            Self::Shell { shell, .. } => shell.cancel(),
        }
    }

    fn try_next(&self) -> Result<Next, mpsc::TryRecvError> {
        Ok(match self {
            Self::Luau { outputs, .. } => match outputs.try_recv()? {
                sonamu_script::Output::Print(line) => Next::Text(line + "\n"),
                sonamu_script::Output::Done(result) => Next::Done(trimmed(shown(result))),
            },
            Self::Agent { outputs, .. } | Self::Shell { outputs, .. } => {
                match outputs.try_recv()? {
                    Streamed::Text(text) => Next::Text(text),
                    Streamed::Ask(answer) => Next::Ask(answer),
                    Streamed::Message(message) => Next::Message(message),
                    Streamed::Done(Ok(())) => Next::Done(Output::Text(String::new())),
                    Streamed::Done(Err(err)) => Next::Done(Output::Error(err)),
                }
            }
        })
    }
}

/// What a running entry sent
enum Next {
    /// To append
    Text(String),
    /// The agent's question: may it run its tool call
    Ask(mpsc::Sender<bool>),
    Message(serde_json::Value),
    Done(Output),
}

/// A line of the scrollback
pub(crate) struct Line {
    pub text: String,
    pub fg: Color,
    pub bg: Color,
    /// Leading chars drawn in the palette's accent (the prompt of a command)
    pub accent: usize,
}

/// Wakes the owner's thread, which then calls `Repl::wake`
pub(crate) type Waker = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct Repl {
    pub history: Vec<Entry>,
    /// What a line without a prefix runs
    default: Kind,
    /// The thing that is currently being typed
    prompt: TextInput,
    /// Shown above the prompt until the next key (eg Tab's candidates)
    pub hint: Option<String>,
    /// Like `hint`, in red (eg that there's no agent)
    warning: Option<String>,

    /// Into `RECALL` while recalling, with the prompt from before
    recalling: Option<(usize, String)>,

    evals: Vec<Eval>,
    next_job: u64,
    /// Tab's candidates on the script thread, for this prompt
    completing: Option<(String, mpsc::Receiver<Vec<String>>)>,
    /// The agent's questions (may it run its Luau, shown in its entry), oldest first: y/Enter allows, n/Esc refuses
    asking: Vec<mpsc::Sender<bool>>,
    /// `agent::check`'s, for `warning`
    checking: Option<mpsc::Receiver<Option<String>>>,
    waker: Waker,
}
impl Repl {
    pub fn new(default: Kind, waker: Waker) -> Self {
        Self {
            history: Vec::new(),
            default,
            prompt: TextInput::new(String::new()),
            hint: None,
            warning: None,
            recalling: None,
            evals: Vec::new(),
            next_job: 0,
            completing: None,
            checking: None,
            asking: Vec::new(),
            waker,
        }
    }

    /// An eval is running: like a shell, no prompt until it ends
    pub fn running(&self) -> bool {
        !self.evals.is_empty()
    }

    /// Edits the prompt, runs it (Enter), adds a newline (Shift+Enter), recalls (Up/Down), completes (Tab), pastes
    /// (Ctrl+V), copies the last output (Ctrl+Shift+C), cancels (Ctrl+C). While running too (type-ahead: shown once it ends, Enter queues);
    /// while the agent asks, only y/n (Enter/Esc) and Ctrl+C.
    /// Returns whether it took the key.
    pub fn handle_key(&mut self, key: KeySymbol, modifiers: KeyModifiers) -> bool {
        self.hint = None;
        self.warning = None;
        let cancel = matches!(key, KeySymbol::Char('c' | 'C')) && modifiers == KeyModifiers::CTRL;
        if self.asking() && !cancel {
            let answer = match key {
                KeySymbol::Char('y' | 'Y') | KeySymbol::Enter => true,
                KeySymbol::Char('n' | 'N') | KeySymbol::Escape => false,
                // nothing else while it asks
                _ => return true,
            };
            let _ = self.asking.remove(0).send(answer);
            return true;
        }
        match key {
            KeySymbol::Enter if modifiers.shift => self.prompt.insert("\n"),
            KeySymbol::Enter => self.enter(),
            KeySymbol::ArrowKeyUp => self.recall_command(true),
            KeySymbol::ArrowKeyDown => self.recall_command(false),
            KeySymbol::Escape => self.clear_prompt(),
            KeySymbol::Char('\t') if modifiers == KeyModifiers::NONE => self.start_completion(),
            KeySymbol::Char('v') if modifiers == KeyModifiers::CTRL => self.paste(),
            KeySymbol::Char('V') if modifiers == KeyModifiers::CTRL_SHIFT => self.paste(),
            KeySymbol::Char('C') if modifiers == KeyModifiers::CTRL_SHIFT => self.copy_output(),
            _ if cancel => {
                // refused
                self.asking.clear();
                for eval in &self.evals {
                    eval.running.cancel();
                }
                // also whatever runs before them (eg a stuck binding)
                sonamu_script::interrupt();
            }
            // typing, Backspace, Left/Right
            _ => match self.prompt.handle_key(key, modifiers) {
                Edit::Changed | Edit::Moved => {}
                Edit::Commit | Edit::Cancel | Edit::Ignored => return false,
            },
        }
        true
    }

    /// The agent waits for y/n
    pub fn asking(&self) -> bool {
        !self.asking.is_empty()
    }

    pub fn prompt_is_empty(&self) -> bool {
        self.prompt.text.is_empty()
    }

    /// Replaces the prompt, the cursor at its end
    pub fn set_prompt(&mut self, text: &str) {
        self.prompt.set(text.to_owned());
    }

    pub fn clear_prompt(&mut self) {
        self.prompt.set(String::new());
        self.recalling = None;
    }

    fn enter(&mut self) {
        let command = std::mem::take(&mut self.prompt.text);
        self.prompt.set(String::new());
        self.recalling = None;
        if command.trim().is_empty() {
            return;
        }
        let mut recall = RECALL.lock().unwrap_or_else(PoisonError::into_inner);
        if recall.last() != Some(&command) {
            recall.push(command.clone());
            if recall.len() > MAX_ENTRIES {
                recall.remove(0);
            }
        }
        drop(recall);

        let (kind, text) = Kind::of(&command, self.default);
        let job = self.next_job;
        self.next_job += 1;
        let waker = Arc::clone(&self.waker);
        let notify = move || waker();
        let running = match kind {
            Kind::Agent => {
                let mut chat = self.chat();
                chat.push(json!({"role": "user", "content": text}));
                let cancel = Arc::new(AtomicBool::new(false));
                let outputs = agent::ask(chat, Arc::clone(&cancel), notify);
                Some(Running::Agent { cancel, outputs })
            }
            Kind::Shell => shell::run(text, notify)
                .inspect_err(|err| log::warn!("`{text}` failed: {err}"))
                .ok()
                .map(|(shell, outputs)| Running::Shell { shell, outputs }),
            Kind::Luau | Kind::Search => {
                let code = if kind == Kind::Search {
                    search_code(text)
                } else if text.trim() == "help" {
                    // like the old verb
                    "help()".to_string()
                } else {
                    text.to_string()
                };
                let (handle, outputs) = sonamu_script::eval(code, notify);
                Some(Running::Luau { handle, outputs })
            }
        };
        let output = match running {
            Some(running) => {
                self.evals.push(Eval { job, running });
                Output::Running(job)
            }
            None => Output::Error("couldn't start `sh`".to_string()),
        };
        self.history.push(Entry {
            kind,
            command,
            printed: String::new(),
            output,
            messages: Vec::new(),
        });
        if self.history.len() > MAX_ENTRIES {
            self.history.remove(0);
        }
    }

    /// The agent's finished exchanges so far, as OpenAI-style messages
    fn chat(&self) -> Vec<serde_json::Value> {
        let mut exchanges: Vec<_> = self
            .history
            .iter()
            .filter(|entry| entry.kind == Kind::Agent && matches!(entry.output, Output::Text(_)))
            .collect();
        exchanges.drain(..exchanges.len().saturating_sub(MAX_CHAT_ENTRIES));
        exchanges
            .into_iter()
            .flat_map(|entry| {
                let (_, text) = Kind::of(&entry.command, self.default);
                std::iter::once(json!({"role": "user", "content": text}))
                    .chain(entry.messages.iter().cloned())
            })
            .collect()
    }

    /// Up (`back`) or Down through entered commands; Down past the newest gives back the prompt from before
    fn recall_command(&mut self, back: bool) {
        let recall = RECALL.lock().unwrap_or_else(PoisonError::into_inner);
        let index = match (&self.recalling, back) {
            (None, false) => return,
            (None, true) => recall.len().checked_sub(1),
            (Some((index, _)), true) => Some(index.saturating_sub(1)),
            (Some((index, _)), false) => Some(index + 1).filter(|&next| next < recall.len()),
        };
        match index {
            Some(index) => {
                // another prompt may have dropped old ones meanwhile
                let Some(command) = recall.get(index) else {
                    return;
                };
                let draft = match self.recalling.take() {
                    Some((_, draft)) => draft,
                    None => self.prompt.text.clone(),
                };
                self.prompt.set(command.clone());
                self.recalling = Some((index, draft));
            }
            None => {
                if let Some((_, draft)) = self.recalling.take() {
                    self.prompt.set(draft);
                }
            }
        }
    }

    /// Checks the agent, if it's the default: `warning` when there's none
    pub fn check_agent(&mut self) {
        if self.default == Kind::Agent {
            let waker = Arc::clone(&self.waker);
            self.checking = Some(agent::check(move || waker()));
        }
    }

    /// Asks what could follow the prompt, when the cursor is at its end: the script thread for Luau, `shell` for
    /// shell
    fn start_completion(&mut self) {
        if !self.prompt.at_end() {
            return;
        }
        let waker = Arc::clone(&self.waker);
        let notify = move || waker();
        let candidates = match Kind::of(&self.prompt.text, self.default) {
            (Kind::Luau, code) => sonamu_script::complete(code.to_string(), notify),
            (Kind::Shell, line) => shell::complete(line.to_string(), notify),
            (Kind::Agent | Kind::Search, _) => return,
        };
        self.completing = Some((self.prompt.text.clone(), candidates));
    }

    /// Completes the prompt's last word (Luau: an identifier; shell: up to whitespace): the only candidate, or what
    /// they all start with (listed in the hint)
    fn complete(&mut self, candidates: &[String]) {
        let shell = Kind::of(&self.prompt.text, self.default).0 == Kind::Shell;
        let word_start = self
            .prompt
            .text
            .char_indices()
            .rev()
            .find(|&(_, c)| {
                if shell {
                    c.is_whitespace()
                } else {
                    !(c.is_alphanumeric() || c == '_')
                }
            })
            // a shell line's first word starts after its `$`
            .map_or(usize::from(shell), |(index, c)| index + c.len_utf8());
        let completed = match candidates {
            [] => return,
            [only] => only.clone(),
            [first, rest @ ..] => {
                self.hint = Some(candidates.join("  "));
                let common = rest.iter().fold(first.as_str(), |common, candidate| {
                    let len = common
                        .chars()
                        .zip(candidate.chars())
                        .take_while(|(a, b)| a == b)
                        .map(|(a, _)| a.len_utf8())
                        .sum();
                    &common[..len]
                });
                common.to_string()
            }
        };
        let mut prompt = std::mem::take(&mut self.prompt.text);
        prompt.replace_range(word_start.., &completed);
        self.prompt.set(prompt);
    }

    /// Inserts the clipboard's text at the cursor (newlines kept: it's Luau)
    fn paste(&mut self) {
        let Some(text) = sonamu_common::clipboard::paste() else {
            return;
        };
        (self.prompt).insert(&text.trim_end_matches(['\n', '\r']).replace("\r\n", "\n"));
    }

    /// Copies the last entry's prints and result (like a terminal's Ctrl+Shift+C)
    fn copy_output(&self) {
        let Some(entry) = self.history.last() else {
            return;
        };
        let result = match &entry.output {
            Output::Text(text) | Output::Error(text) => text.as_str(),
            Output::Running(_) => "",
        };
        sonamu_common::clipboard::copy(format!("{}{result}", entry.printed));
    }

    /// Takes what threads sent: evals' prints and results, Tab's candidates, the agent's check
    pub fn wake(&mut self) {
        if let Some(checking) = &self.checking
            && let Ok(warning) = checking.try_recv()
        {
            self.warning = warning;
            self.checking = None;
        }
        if let Some((prompt, candidates)) = &self.completing
            && let Ok(candidates) = candidates.try_recv()
        {
            // unless it was typed on meanwhile
            if *prompt == self.prompt.text {
                self.complete(&candidates);
            }
            self.completing = None;
        }
        let mut finished = Vec::new();
        for eval in &self.evals {
            let Some(entry) = self.history.iter_mut().find(
                |entry| matches!(entry.output, Output::Running(running) if running == eval.job),
            ) else {
                // its entry was cleared (or dropped as old): nothing to show it in
                eval.running.cancel();
                finished.push(eval.job);
                continue;
            };
            loop {
                let next = match eval.running.try_next() {
                    Ok(next) => next,
                    Err(mpsc::TryRecvError::Empty) => break,
                    // eg it panicked
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Next::Done(Output::Error("its thread ended".to_string()))
                    }
                };
                match next {
                    Next::Text(text) => print(&mut entry.printed, &text),
                    Next::Ask(answer) => self.asking.push(answer),
                    Next::Message(message) => entry.messages.push(message),
                    Next::Done(output) => {
                        entry.output = output;
                        break;
                    }
                }
            }
            if !matches!(entry.output, Output::Running(_)) {
                finished.push(eval.job);
            }
        }
        self.evals.retain(|eval| !finished.contains(&eval.job));
    }

    /// The scrollback from entry `from` on, wrapped at `width`, then the hint and warning; text in the palette's colors
    pub fn lines(&self, width: usize, from: usize, palette: &Palette) -> Vec<Line> {
        let mut lines = Vec::new();
        for entry in self.history.iter().skip(from) {
            for (index, text) in wrap(&format!("{PROMPT}{}", entry.command), width).enumerate() {
                lines.push(Line {
                    text,
                    fg: palette.fg,
                    bg: bar_bg(palette),
                    accent: if index == 0 { PROMPT.len() } else { 0 },
                });
            }
            lines.extend(wrap(&entry.printed, width).map(|text| Line {
                text,
                fg: palette.fg,
                bg: bg(palette),
                accent: 0,
            }));
            let (text, fg) = match &entry.output {
                Output::Text(text) => (text.as_str(), palette.fg),
                Output::Error(err) => (err.as_str(), ERROR),
                Output::Running(_) => ("", palette.fg),
            };
            if !text.is_empty() {
                lines.extend(wrap(text, width).map(|text| Line {
                    text,
                    fg,
                    bg: bg(palette),
                    accent: 0,
                }));
            }
        }
        if let Some(hint) = &self.hint {
            lines.extend(text_lines(hint, palette.inactive, width, palette));
        }
        if let Some(warning) = &self.warning {
            lines.extend(text_lines(warning, ERROR, width, palette));
        }
        lines
    }

    /// The prompt on `row` of `grid` (bar background, `PROMPT`, the cursor), scrolled sideways to keep the cursor in
    /// view; nothing while running, like a shell, but the agent's question
    pub fn draw_prompt(&self, grid: &mut CharGrid, row: usize, palette: &Palette) {
        let width = grid.width();
        if self.asking() {
            fill_row(grid, row, bar_bg(palette));
            put(grid, row, 0, "Run this? y/n", palette.accent);
            return;
        }
        if self.running() {
            return;
        }
        fill_row(grid, row, bar_bg(palette));
        put(grid, row, 0, PROMPT, palette.accent);
        let (start, skip) = self.grid_start(width);
        let cursor = self.prompt.cursor_chars();
        // a pasted newline shows as `↵`
        let visible: String = self
            .prompt
            .text
            .chars()
            .skip(skip)
            .map(|c| if c == '\n' { '↵' } else { c })
            .collect();
        put(grid, row, start, &visible, palette.fg);
        // the text fields' line (`TextInput`), on the char after it
        if let Some(cell) =
            (start + cursor - skip < width).then(|| grid.get_char_mut(row, start + cursor - skip))
        {
            cell.set_fg(palette.fg)
                .combine_style(CharCellStyle::CURSOR_LINE);
        }
    }

    /// Where the prompt's text starts on its row, in `width` columns as `draw_prompt` draws it: the column and the
    /// first char shown
    fn grid_start(&self, width: usize) -> (usize, usize) {
        let start = PROMPT.len();
        let room = width.saturating_sub(start).max(1);
        (start, self.prompt.cursor_chars().saturating_sub(room - 1))
    }

    /// A click on the prompt's row at `column` of `width` (`draw_prompt`'s) puts the cursor there
    pub fn click_grid(&mut self, column: usize, width: usize) {
        let (start, skip) = self.grid_start(width);
        self.prompt.move_to(skip + column.saturating_sub(start));
    }

    /// A click `x` px into `prompt_element(columns)` puts the cursor there
    pub fn click(&mut self, x: f32, columns: usize) {
        let columns = columns.saturating_sub(PROMPT.len());
        self.prompt
            .click(x - crate::ui::text_width(PROMPT), columns);
    }

    /// The prompt as a line of text (`PROMPT`, then the field), its start cut to keep the cursor within `columns`;
    /// nothing while running, like a shell, but the agent's question
    pub fn prompt_element(&self, columns: usize, palette: &Palette) -> UIElement {
        if self.asking() {
            return crate::ui::text("Run this? y/n", palette.accent);
        }
        if self.running() {
            return UIElement::Nothing;
        }
        let field = self
            .prompt
            .spans(true, palette, columns.saturating_sub(PROMPT.len()));
        crate::ui::styled([Span::new(PROMPT, palette.accent)].into_iter().chain(field))
    }
}

/// Its hub closed (or the root ended): nothing waits for what still runs
impl Drop for Repl {
    fn drop(&mut self) {
        for eval in &self.evals {
            eval.running.cancel();
        }
    }
}

/// Appends a running entry's `text` to its `printed`, cut off (`PRINTS_CUT`) past `MAX_OUTPUT_LINES` lines or
/// `MAX_PRINTED_BYTES`
fn print(printed: &mut String, text: &str) {
    if printed.ends_with(PRINTS_CUT) {
        return;
    }
    printed.push_str(text);
    let line_end = printed
        .match_indices('\n')
        .nth(MAX_OUTPUT_LINES - 1)
        .map(|(index, _)| index + 1);
    let end = line_end.unwrap_or(printed.len()).min(MAX_PRINTED_BYTES);
    if end < printed.len() {
        printed.truncate(printed.floor_char_boundary(end));
        if !printed.ends_with('\n') {
            printed.push('\n');
        }
        printed.push_str(PRINTS_CUT);
    }
}

/// An eval's return values (nothing for none), or its error
fn shown(result: Result<Vec<Value>, String>) -> Output {
    match result {
        Ok(values) => Output::Text(
            values
                .iter()
                // a string as is (eg `sonamu.help()`), not quoted
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    value => value.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Err(err) => Output::Error(err),
    }
}

/// Cuts off long outputs
fn trimmed(output: Output) -> Output {
    let trim = |text: String| {
        let count = text.lines().count();
        if count <= MAX_OUTPUT_LINES {
            return text;
        }
        let mut kept: String = text
            .lines()
            .take(MAX_OUTPUT_LINES)
            .flat_map(|line| [line, "\n"])
            .collect();
        let _ = write!(kept, "... ({} more lines)", count - MAX_OUTPUT_LINES);
        kept
    };
    match output {
        Output::Text(text) => Output::Text(trim(text)),
        Output::Error(err) => Output::Error(trim(err)),
        running @ Output::Running(_) => running,
    }
}

/// Each line of `text`, split into rows of `width` chars (tabs become spaces, other control chars are dropped)
fn wrap(text: &str, width: usize) -> impl Iterator<Item = String> {
    text.lines().flat_map(move |line| {
        let chars: Vec<char> = line
            .replace('\t', "    ")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let rows: Vec<String> = if chars.is_empty() {
            vec![String::new()]
        } else {
            chars
                .chunks(width.max(1))
                .map(|row| row.iter().collect())
                .collect()
        };
        rows
    })
}

/// `text` wrapped at `width`, in `fg` on the palette's background (eg an echoed message)
pub(crate) fn text_lines(text: &str, fg: Color, width: usize, palette: &Palette) -> Vec<Line> {
    wrap(text, width)
        .map(|text| Line {
            text,
            fg,
            bg: bg(palette),
            accent: 0,
        })
        .collect()
}

/// Draws `lines` on the grid's rows from `top`, each with its background and prompt in `accent`
pub(crate) fn draw_lines<'a>(
    grid: &mut CharGrid,
    top: usize,
    lines: impl IntoIterator<Item = &'a Line>,
    accent_color: Color,
) {
    for (row, line) in (top..).zip(lines) {
        fill_row(grid, row, line.bg);
        // the prompt is ASCII, so this is a char boundary
        let (accent, rest) = line.text.split_at(line.accent.min(line.text.len()));
        let column = put(grid, row, 0, accent, accent_color);
        put(grid, row, column, rest, line.fg);
    }
}

/// Opens a Google search for `query` like `spawn_browser` does: in the focused node, focused
fn search_code(query: &str) -> String {
    let url = format!(
        "https://www.google.com/search?q={}",
        url_encoded(query.trim())
    );
    // percent-encoded, so no `]` ends the long string
    match standard_keybinds::browser() {
        Browser::Applet(applet) => {
            format!("context.focus():add_child({applet:?}, {{ [==[{url}]==] }}):focus()")
        }
        Browser::Program(program) => {
            format!("context.focus():spawn([==[{program}]==], {{ [==[{url}]==] }})")
        }
    }
}

/// `text` as a url's query value: unreserved bytes kept, spaces `+`, else `%XX`
fn url_encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            b' ' => encoded.push('+'),
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_pick_the_kind() {
        assert!(Kind::of("hi", Kind::Agent) == (Kind::Agent, "hi"));
        assert!(Kind::of("!print(1)", Kind::Agent) == (Kind::Luau, "print(1)"));
        assert!(Kind::of("$ls", Kind::Luau) == (Kind::Shell, "ls"));
        assert!(Kind::of("?rust & lua", Kind::Agent) == (Kind::Search, "rust & lua"));
    }

    #[test]
    fn tab_completes_shell_words() {
        let mut repl = Repl::new(Kind::Agent, Arc::new(|| {}));
        for typed in ["$ls /us", "$/us"] {
            repl.clear_prompt();
            repl.prompt.insert(typed);
            repl.handle_key(KeySymbol::Char('\t'), KeyModifiers::NONE);
            while repl.completing.is_some() {
                repl.wake();
            }
            assert_eq!(repl.prompt.text, typed.replace("/us", "/usr/"));
        }
    }

    #[test]
    fn shell_streams_stdout_and_stderr() {
        let (_shell, outputs) = shell::run("echo out; echo err >&2; exit 3", || {}).unwrap();
        let mut text = String::new();
        let result = loop {
            match outputs.recv().unwrap() {
                Streamed::Text(piece) => text.push_str(&piece),
                Streamed::Ask(_) | Streamed::Message(_) => unreachable!(),
                Streamed::Done(result) => break result,
            }
        };
        assert_eq!(text, "out\nerr\n");
        assert!(result.unwrap_err().contains('3'));
    }

    #[test]
    fn endless_prints_are_cut() {
        let mut printed = String::new();
        for _ in 0..MAX_OUTPUT_LINES * 2 {
            print(&mut printed, "y\n");
        }
        assert_eq!(printed.lines().count(), MAX_OUTPUT_LINES + 1);
        assert!(printed.ends_with(PRINTS_CUT));
        let mut printed = String::new();
        for _ in 0..MAX_PRINTED_BYTES {
            print(&mut printed, "éé");
        }
        assert!(printed.len() <= MAX_PRINTED_BYTES + 1 + PRINTS_CUT.len());
        assert!(printed.ends_with(PRINTS_CUT));
    }

    /// What runs stops with its hub, or once its entry is cleared
    #[test]
    fn closing_or_clearing_stops_a_shell() {
        let dir = std::env::temp_dir().join(format!("sonamu-repl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let typed = |file: &str| format!("$sleep 0.5; touch {}", dir.join(file).display());
        let mut closed = Repl::new(Kind::Luau, Arc::new(|| {}));
        closed.prompt.insert(&typed("closed"));
        closed.handle_key(KeySymbol::Enter, KeyModifiers::NONE);
        drop(closed);
        let mut cleared = Repl::new(Kind::Luau, Arc::new(|| {}));
        cleared.prompt.insert(&typed("cleared"));
        cleared.handle_key(KeySymbol::Enter, KeyModifiers::NONE);
        cleared.history.clear();
        cleared.wake();
        assert!(!cleared.running());
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(!dir.join("closed").exists() && !dir.join("cleared").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn y_or_n_answers_the_agent() {
        let mut repl = Repl::new(Kind::Agent, Arc::new(|| {}));
        for (key, allowed) in [(KeySymbol::Char('y'), true), (KeySymbol::Escape, false)] {
            let (answer, answered) = mpsc::channel();
            repl.asking.push(answer);
            // nothing else answers, or gets typed
            repl.handle_key(KeySymbol::Char('x'), KeyModifiers::NONE);
            assert!(repl.asking() && repl.prompt_is_empty());
            repl.handle_key(key, KeyModifiers::NONE);
            assert_eq!(answered.recv(), Ok(allowed));
        }
    }

    #[test]
    fn no_agent_warns_and_errors() {
        let mut repl = Repl::new(Kind::Agent, Arc::new(|| {}));
        repl.check_agent();
        while repl.checking.is_some() {
            repl.wake();
        }
        assert!(
            repl.warning
                .as_ref()
                .unwrap()
                .contains("`agent_url` isn't set")
        );

        repl.prompt.insert("hi");
        repl.handle_key(KeySymbol::Enter, KeyModifiers::NONE);
        while repl.running() {
            repl.wake();
        }
        let Output::Error(err) = &repl.history[0].output else {
            panic!("no error");
        };
        assert!(err.contains("`$` runs shell, `!` runs Luau"), "{err}");
    }

    #[test]
    fn searches_are_encoded() {
        assert_eq!(url_encoded("rust & lua/ü"), "rust+%26+lua%2F%C3%BC");
        assert_eq!(
            search_code(" a]==]b "),
            "context.focus():add_child(\"browser\", { [==[https://www.google.com/search?q=a%5D%3D%3D%5Db]==] }):focus()"
        );
    }
}
