//! What the project view (#190) shows that is slow to read (the store, git, Claude Code's sessions), read on a
//! thread of its own every `AGE` while a project is watched

use super::project_link;
use crate::project_store::{ProjectId, ProjectMeta, ProjectTree};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, SystemTime},
};

/// How often it reads again
const AGE: Duration = Duration::from_secs(2);
/// The newest sessions listed
const MAX_SESSIONS: usize = 30;

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub project: ProjectId,
    pub meta: Option<ProjectMeta>,
    /// Its subtree in the store
    pub tree: Option<ProjectTree>,
    pub metas: HashMap<ProjectId, ProjectMeta>,
    /// Newest first
    pub sessions: Vec<ClaudeSession>,
    /// `Err`: why there are none (eg not a repository)
    pub git: Result<Git, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeSession {
    pub id: String,
    pub title: String,
    pub modified: SystemTime,
    /// Its running `claude`, by its own record (`~/.claude/sessions/<pid>.json`)
    pub live: Option<Live>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Live {
    pub pid: u32,
    pub busy: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Git {
    pub branches: Vec<Branch>,
    /// Remote branches, eg `origin/main`
    pub remotes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
    /// Commits ahead of and behind its upstream
    pub ahead: u32,
    pub behind: u32,
}

pub enum ToWatcher {
    /// Reads this project from now on (`None`: nothing, the view isn't shown)
    Watch(Option<ProjectId>),
    /// `git switch`es the directory to the branch (a remote one: its local name), then reads again
    Switch { directory: PathBuf, branch: String },
}

pub enum FromWatcher {
    Loaded(Box<Loaded>),
    /// How a switch went: git's refusal
    Switched(Result<(), String>),
}

/// Starts the thread; what it reads goes to `send`
pub fn start(send: impl Fn(FromWatcher) -> bool + Send + 'static) -> mpsc::Sender<ToWatcher> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("project view".to_string())
        .spawn(move || watch(&receiver, &send))
        .expect("a thread");
    sender
}

fn watch(receiver: &mpsc::Receiver<ToWatcher>, send: &dyn Fn(FromWatcher) -> bool) {
    let mut project = None;
    let mut last: Option<Loaded> = None;
    let mut titles = Titles::default();
    loop {
        match receiver.recv_timeout(AGE) {
            Ok(ToWatcher::Watch(watched)) => {
                if watched != project {
                    last = None;
                }
                project = watched;
            }
            Ok(ToWatcher::Switch { directory, branch }) => {
                if !send(FromWatcher::Switched(switch(&directory, &branch))) {
                    return;
                }
                last = None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let Some(project) = project else {
            continue;
        };
        let loaded = load(project, &mut titles);
        if last.as_ref() != Some(&loaded) {
            last = Some(loaded.clone());
            if !send(FromWatcher::Loaded(Box::new(loaded))) {
                return;
            }
        }
    }
}

fn load(project: ProjectId, titles: &mut Titles) -> Loaded {
    let store = project_link::store();
    let meta = store.as_ref().and_then(|store| store.load_meta(project));
    let tree = store
        .as_ref()
        .and_then(|store| store.load_tree().find(project).cloned());
    let metas = match (&store, &tree) {
        (Some(store), Some(tree)) => tree
            .descendants()
            .into_iter()
            .filter_map(|id| Some((id, store.load_meta(id)?)))
            .collect(),
        _ => HashMap::new(),
    };
    let directory = meta.as_ref().and_then(|meta| meta.directory.clone());
    let (sessions, git) = match &directory {
        Some(directory) => (sessions(directory, titles), git(directory)),
        None => (Vec::new(), Err(String::new())),
    };
    Loaded {
        project,
        meta,
        tree,
        metas,
        sessions,
        git,
    }
}

/// `git` in `directory`: its stdout, else its first line of stderr
fn run_git(directory: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|err| format!("git: {err}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(stderr.lines().next().unwrap_or("git failed").to_string())
    }
}

fn git(directory: &Path) -> Result<Git, String> {
    if run_git(directory, &["rev-parse", "--git-dir"]).is_err() {
        return Err("not a git repository".to_string());
    }
    let branches = run_git(
        directory,
        &[
            "for-each-ref",
            "--format=%(HEAD)%00%(refname:short)%00%(upstream:track,nobracket)",
            "refs/heads",
        ],
    )?;
    let remotes = run_git(
        directory,
        &["for-each-ref", "--format=%(refname:short)", "refs/remotes"],
    )?;
    Ok(Git {
        branches: branches.lines().filter_map(parse_branch).collect(),
        // `origin` alone is `origin/HEAD`
        remotes: remotes
            .lines()
            .filter(|remote| remote.contains('/'))
            .map(str::to_string)
            .collect(),
    })
}

/// A `for-each-ref` line: `*` if checked out, the name, then eg `ahead 1, behind 2`
fn parse_branch(line: &str) -> Option<Branch> {
    let mut fields = line.split('\0');
    let current = fields.next()? == "*";
    let name = fields.next()?.to_string();
    let (mut ahead, mut behind) = (0, 0);
    for part in fields.next().unwrap_or_default().split(", ") {
        match part.split_once(' ') {
            Some(("ahead", count)) => ahead = count.parse().unwrap_or(0),
            Some(("behind", count)) => behind = count.parse().unwrap_or(0),
            _ => {}
        }
    }
    Some(Branch {
        name,
        current,
        ahead,
        behind,
    })
}

fn switch(directory: &Path, branch: &str) -> Result<(), String> {
    run_git(directory, &["switch", branch]).map(drop)
}

/// `$CLAUDE_CONFIG_DIR`, else `~/.claude`
fn claude_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
}

/// Claude Code's folder name for a directory's sessions: every char but letters and digits made `-`
fn sessions_folder(directory: &Path) -> String {
    directory
        .to_string_lossy()
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() {
                char
            } else {
                '-'
            }
        })
        .collect()
}

/// A session file's title as read so far: files only grow, so each read goes on from where the last stopped
#[derive(Default)]
struct Title {
    read: u64,
    /// The newest one it was given (`custom-title`, else `ai-title`)
    title: Option<String>,
    custom: bool,
    first_prompt: Option<String>,
}

type Titles = HashMap<PathBuf, Title>;

fn sessions(directory: &Path, titles: &mut Titles) -> Vec<ClaudeSession> {
    let Some(claude) = claude_dir() else {
        return Vec::new();
    };
    let Ok(read_dir) = std::fs::read_dir(claude.join("projects").join(sessions_folder(directory)))
    else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, SystemTime)> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .filter_map(|path| {
            let modified = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()?;
            Some((path, modified))
        })
        .collect();
    files.sort_by(|(_, a), (_, b)| b.cmp(a));
    files.truncate(MAX_SESSIONS);
    let live = live_sessions(&claude);
    files
        .into_iter()
        .map(|(path, modified)| {
            let title = titles.entry(path.clone()).or_default();
            read_title(&path, title);
            let id = path
                .file_stem()
                .map_or_default(|stem| stem.to_string_lossy().into_owned());
            ClaudeSession {
                live: live.get(&id).copied(),
                title: title
                    .title
                    .clone()
                    .or_else(|| title.first_prompt.clone())
                    .unwrap_or_else(|| id.clone()),
                id,
                modified,
            }
        })
        .collect()
}

/// Reads the lines added since `title.read`
fn read_title(path: &Path, title: &mut Title) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return;
    };
    if file
        .metadata()
        .is_ok_and(|metadata| metadata.len() < title.read)
    {
        // rewritten
        *title = Title::default();
    }
    if file.seek(SeekFrom::Start(title.read)).is_err() {
        return;
    }
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    // a line still being written (no `\n` yet) is read again next time
    while let Ok(read) = reader.read_line(&mut line)
        && read > 0
        && line.ends_with('\n')
    {
        title.read += read as u64;
        read_line(&line, title);
        line.clear();
    }
}

fn read_line(line: &str, title: &mut Title) {
    // most lines are neither: only parse those that may be
    let maybe_title = line.contains("-title\"");
    let maybe_prompt = title.first_prompt.is_none() && line.contains("\"type\":\"user\"");
    if !maybe_title && !maybe_prompt {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("custom-title") => {
            title.title = text("customTitle");
            title.custom = true;
        }
        Some("ai-title") if !title.custom => title.title = text("aiTitle"),
        Some("user") if title.first_prompt.is_none() => {
            // typed prompts are strings; tool results and the like are lists
            title.first_prompt = value
                .pointer("/message/content")
                .and_then(serde_json::Value::as_str)
                .filter(|prompt| !prompt.starts_with('<'))
                .map(|prompt| prompt.lines().next().unwrap_or_default().to_string());
        }
        _ => {}
    }
}

/// Running sessions by id: `claude` writes `sessions/<pid>.json` with its session id and status
fn live_sessions(claude: &Path) -> HashMap<String, Live> {
    let Ok(read_dir) = std::fs::read_dir(claude.join("sessions")) else {
        return HashMap::new();
    };
    read_dir
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|entry| {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            let pid = u32::try_from(value.get("pid")?.as_u64()?).ok()?;
            let id = value.get("sessionId")?.as_str()?.to_string();
            let busy = value.get("status").and_then(serde_json::Value::as_str) == Some("busy");
            Path::new("/proc")
                .join(pid.to_string())
                .exists()
                .then_some((id, Live { pid, busy }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_line_tells_head_and_tracking() {
        assert_eq!(
            parse_branch("*\0dev\0ahead 2, behind 1"),
            Some(Branch {
                name: "dev".into(),
                current: true,
                ahead: 2,
                behind: 1
            })
        );
        let plain = parse_branch(" \0feature/x\0").unwrap();
        assert!(!plain.current);
        assert_eq!(
            (plain.name.as_str(), plain.ahead, plain.behind),
            ("feature/x", 0, 0)
        );
    }

    #[test]
    fn sessions_are_kept_by_the_directory_with_symbols_dashed() {
        assert_eq!(
            sessions_folder(Path::new("/home/a/my_proj.v2")),
            "-home-a-my-proj-v2"
        );
    }

    #[test]
    fn a_title_is_the_newest_given_and_a_custom_one_wins() {
        let mut title = Title::default();
        for line in [
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/clear</command-name>"}}"#,
            r#"{"type":"user","message":{"content":"fix the bug\nmore"}}"#,
            r#"{"type":"user","message":{"content":"later prompt"}}"#,
        ] {
            read_line(line, &mut title);
        }
        assert_eq!(title.first_prompt.as_deref(), Some("fix the bug"));
        read_line(r#"{"type":"ai-title","aiTitle":"First"}"#, &mut title);
        read_line(r#"{"type":"ai-title","aiTitle":"Second"}"#, &mut title);
        assert_eq!(title.title.as_deref(), Some("Second"));
        read_line(
            r#"{"type":"custom-title","customTitle":"Mine"}"#,
            &mut title,
        );
        read_line(r#"{"type":"ai-title","aiTitle":"Third"}"#, &mut title);
        assert_eq!(title.title.as_deref(), Some("Mine"));
    }

    #[test]
    fn titles_read_on_from_where_they_stopped() {
        let dir = std::env::temp_dir().join(format!("sonamu-titles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"ai-title\",\"aiTitle\":\"One\"}\n{\"type\":\"ai-ti",
        )
        .unwrap();
        let mut title = Title::default();
        read_title(&path, &mut title);
        assert_eq!(title.title.as_deref(), Some("One"));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"tle\",\"aiTitle\":\"Two\"}\n").unwrap();
        read_title(&path, &mut title);
        assert_eq!(title.title.as_deref(), Some("Two"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
