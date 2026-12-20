//! What opens a file (#190): setting `open_with` (MIME type, `type/*` or `*` → an applet's name, else a
//! command), else Sonamu's own applet for it, else the xdg default (not Sonamu's own: they'd call back here),
//! else the code editor for text.

use crate::standard_keybinds::{BROWSER_SPAWNER, pdf_viewer};
use mime::Mime;
use sonamu_common::{command, sap::packets::OpenApplet, settings};
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};
use xdg_mime::SharedMimeInfo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opener {
    Applet(OpenApplet),
    /// A program and its args, the file among them
    Command(Vec<String>),
}

static MIME_INFO: LazyLock<SharedMimeInfo> = LazyLock::new(SharedMimeInfo::new);

/// What opens `file`; `None` if nothing does (eg a binary file without an xdg default)
#[must_use]
pub fn resolve(file: &Path) -> Option<Opener> {
    let mime = mime_type(file);
    configured(&settings::get().open_with, &mime, file, is_applet)
        .or_else(|| builtin(&mime, file))
        .or_else(|| xdg_default(&mime, file))
        .or_else(|| looks_like_text(file).then(|| applet("code_editor", file)))
}

/// Starts it in `directory`: a command at once, an applet through `open` (eg `NodeHolder::open`)
pub fn run(
    opener: Opener,
    directory: Option<&Path>,
    open: impl FnOnce(OpenApplet),
) -> Result<(), String> {
    match opener {
        Opener::Applet(applet) => {
            open(applet);
            Ok(())
        }
        Opener::Command(argv) => {
            let (program, args) = argv.split_first().ok_or("empty command")?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut command = crate::command_hub::program_command(program, &args);
            if let Some(directory) = directory {
                command.current_dir(directory);
            }
            sonamu_common::spawn_reaped(&mut command)
                .map_err(|err| format!("couldn't start {program}: {err}"))
        }
    }
}

/// Whether an applet is registered under `name`
fn is_applet(name: &str) -> bool {
    name != "wl_surface" && command::all_signatures().contains_key(name)
}

fn mime_type(file: &Path) -> Mime {
    if file.is_dir() {
        return "inode/directory".parse().expect("a MIME type");
    }
    MIME_INFO
        .guess_mime_type()
        .path(file)
        .guess()
        .mime_type()
        .clone()
}

fn applet(name: &str, file: &Path) -> Opener {
    Opener::Applet(OpenApplet {
        applet: name.to_string(),
        args: vec![file.to_string_lossy().into_owned()],
    })
}

/// Its file appended to the words of `command`
fn command_with(command: &str, file: &Path) -> Opener {
    let mut argv: Vec<String> = command.split_whitespace().map(str::to_string).collect();
    argv.push(file.to_string_lossy().into_owned());
    Opener::Command(argv)
}

/// From `open_with`: the exact type first, then `type/*`, then `*`
fn configured(
    open_with: &indexmap::IndexMap<String, String>,
    mime: &Mime,
    file: &Path,
    is_applet: impl Fn(&str) -> bool,
) -> Option<Opener> {
    let any_subtype = format!("{}/*", mime.type_());
    let value = [mime.essence_str(), &any_subtype, "*"]
        .into_iter()
        .find_map(|key| open_with.get(key))?;
    Some(if is_applet(value) {
        applet(value, file)
    } else {
        command_with(value, file)
    })
}

fn builtin(mime: &Mime, file: &Path) -> Option<Opener> {
    let essence = mime.essence_str();
    Some(match essence {
        "text/html" | "application/xhtml+xml" | "image/svg+xml" => Opener::Applet(OpenApplet {
            applet: BROWSER_SPAWNER.to_string(),
            args: vec![format!("file://{}", file.display())],
        }),
        "inode/directory" => applet("file_manager", file),
        "application/pdf" => command_with(&pdf_viewer(), file),
        _ if mime.type_() == "image" => applet("image_viewer", file),
        _ if is_text(mime) => applet("code_editor", file),
        _ => return None,
    })
}

/// Text, or a kind of it (eg `application/json`, `application/x-shellscript`)
fn is_text(mime: &Mime) -> bool {
    mime.type_() == "text" || MIME_INFO.mime_type_subclass(mime, &mime::TEXT_PLAIN)
}

/// The xdg default app's command (`xdg-mime query default`), unless it's one of Sonamu's own
fn xdg_default(mime: &Mime, file: &Path) -> Option<Opener> {
    let output = std::process::Command::new("xdg-mime")
        .args(["query", "default", mime.essence_str()])
        .output()
        .ok()?;
    let desktop_id = String::from_utf8(output.stdout).ok()?;
    let desktop_id = desktop_id.trim();
    if desktop_id.is_empty() || is_sonamus(desktop_id) {
        return None;
    }
    let entry = std::fs::read_to_string(desktop_file(desktop_id)?).ok()?;
    exec_command(&entry, file).map(Opener::Command)
}

/// Sonamu's own desktop entries (`assets/sonamu-*.desktop`), which open through Sonamu
fn is_sonamus(desktop_id: &str) -> bool {
    desktop_id.starts_with("sonamu")
}

/// Where the desktop entry `id` is: `$XDG_DATA_HOME/applications`, then each of `$XDG_DATA_DIRS`'
fn desktop_file(id: &str) -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    data_home
        .into_iter()
        .chain(data_dirs.split(':').map(PathBuf::from))
        .map(|dir| dir.join("applications").join(id))
        .find(|path| path.is_file())
}

/// The `[Desktop Entry]`'s `Exec` with `file` for its field code (appended if it has none)
fn exec_command(entry: &str, file: &Path) -> Option<Vec<String>> {
    let exec = entry
        .lines()
        .skip_while(|line| line.trim() != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| line.strip_prefix("Exec="))?;
    let file = file.to_string_lossy().into_owned();
    let mut argv = Vec::new();
    let mut has_file = false;
    for word in exec_words(exec) {
        match word.as_str() {
            "%f" | "%F" | "%u" | "%U" => {
                argv.push(file.clone());
                has_file = true;
            }
            // deprecated or about the entry itself
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            _ => argv.push(word.replace("%%", "%")),
        }
    }
    if !has_file {
        argv.push(file);
    }
    (!argv.is_empty()).then_some(argv)
}

/// `Exec`'s words: split at spaces outside double quotes, in which `\` escapes the next char
fn exec_words(exec: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(char) = chars.next() {
        match char {
            '"' => quoted = !quoted,
            '\\' if quoted => word.extend(chars.next()),
            ' ' if !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(char),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Whether `file` starts as UTF-8 text (a char cut at the end is fine): reading all of a big one on every hover
/// was slow, and the editor shows the error if it isn't text further on
#[must_use]
pub fn looks_like_text(file: &Path) -> bool {
    use std::io::Read as _;
    let mut start = Vec::new();
    std::fs::File::open(file)
        .and_then(|file| file.take(64 * 1024).read_to_end(&mut start))
        .is_ok()
        && std::str::from_utf8(&start)
            .err()
            .is_none_or(|err| err.error_len().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mime(essence: &str) -> Mime {
        essence.parse().unwrap()
    }

    fn opened_with(opener: Option<Opener>) -> Option<String> {
        opener.map(|opener| match opener {
            Opener::Applet(open) => open.applet,
            Opener::Command(argv) => argv.join(" "),
        })
    }

    #[test]
    fn open_with_prefers_the_exact_type_then_its_kind_then_anything() {
        let open_with = indexmap::IndexMap::from([
            ("*".to_string(), "xdg-open".to_string()),
            ("text/*".to_string(), "code_editor".to_string()),
            ("text/markdown".to_string(), "glow -p".to_string()),
        ]);
        let file = Path::new("/a.md");
        let opened = |essence| {
            opened_with(configured(&open_with, &mime(essence), file, |name| {
                name == "code_editor"
            }))
        };
        assert_eq!(opened("text/markdown").as_deref(), Some("glow -p /a.md"));
        assert_eq!(opened("text/x-rust").as_deref(), Some("code_editor"));
        assert_eq!(opened("image/png").as_deref(), Some("xdg-open /a.md"));
        assert_eq!(
            opened_with(configured(
                &indexmap::IndexMap::new(),
                &mime("text/plain"),
                file,
                |_| true
            )),
            None
        );
    }

    #[test]
    fn sonamu_opens_web_pages_images_folders_and_text() {
        let file = Path::new("/p/a");
        let opened = |essence| opened_with(builtin(&mime(essence), file));
        assert_eq!(opened("text/html").as_deref(), Some(BROWSER_SPAWNER));
        assert_eq!(opened("image/svg+xml").as_deref(), Some(BROWSER_SPAWNER));
        assert_eq!(opened("image/png").as_deref(), Some("image_viewer"));
        assert_eq!(opened("inode/directory").as_deref(), Some("file_manager"));
        assert_eq!(opened("text/x-rust").as_deref(), Some("code_editor"));
        assert_eq!(opened("application/zip"), None);
        let Some(Opener::Applet(page)) = builtin(&mime("text/html"), file) else {
            panic!("a page");
        };
        assert_eq!(page.args, ["file:///p/a"]);
    }

    #[test]
    fn a_desktop_entrys_exec_gets_the_file() {
        let file = Path::new("/a b.txt");
        let entry = "[Desktop Action new]\nExec=other\n[Desktop Entry]\nName=Ed\nExec=ed --x \"quoted arg\" %F %i\n";
        assert_eq!(
            exec_command(entry, file).unwrap(),
            ["ed", "--x", "quoted arg", "/a b.txt"]
        );
        let without_code = "[Desktop Entry]\nExec=viewer\n";
        assert_eq!(
            exec_command(without_code, file).unwrap(),
            ["viewer", "/a b.txt"]
        );
        assert_eq!(
            exec_words(r#"a "b \"c\"" 100%%"#),
            ["a", "b \"c\"", "100%%"]
        );
        assert_eq!(exec_command("[Desktop Entry]\nName=x\n", file), None);
    }
}
