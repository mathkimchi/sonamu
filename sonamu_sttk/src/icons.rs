//! Freedesktop icons by name (or path), or a wl client's by its app id, loaded on a thread: the GTK icon theme (and
//! what it inherits), then hicolor, then pixmaps; PNG, or SVG rasterized with resvg

use sonamu_common::sap::packets::AppIcon;
use sonamu_ui::ui_element::Image;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        mpsc::{self, Sender},
    },
    thread,
};

/// Rasterized at this many px square (drawn smaller)
const SIZE: u32 = 48;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    /// An icon name or path
    Name(String),
    /// A wl client's app id: its `.desktop` file's icon, else the icon named like it
    App(String),
}

/// Loaded icons, by name; requests go to the loading thread
pub struct Icons {
    /// `None`: there is none
    loaded: Arc<Mutex<HashMap<Key, Option<Image>>>>,
    requested: Mutex<HashSet<Key>>,
    requests: Sender<Key>,
}

impl Icons {
    /// `changed` is called after each load
    pub fn start(changed: Arc<dyn Fn() + Send + Sync>) -> Self {
        let loaded = Arc::new(Mutex::new(HashMap::new()));
        let (requests, receiver) = mpsc::channel::<Key>();
        {
            let loaded = Arc::clone(&loaded);
            thread::spawn(move || {
                // built on the first request
                let mut index = None;
                for key in receiver {
                    let index = index.get_or_insert_with(Index::build);
                    let path = match &key {
                        Key::Name(name) => index.find(name),
                        Key::App(app_id) => index.find_app(app_id),
                    };
                    let image = path.and_then(|path| load(&path));
                    loaded.lock().unwrap().insert(key, image);
                    changed();
                }
            });
        }
        Self {
            loaded,
            requested: Mutex::new(HashSet::new()),
            requests,
        }
    }

    /// The icon if it's loaded; else asks for it (and is called back once it is)
    pub fn get(&self, name: &str) -> Option<Image> {
        self.lookup(Key::Name(name.to_string()))
    }

    /// The wl client's icon if it's loaded; else asks for it (and is called back once it is)
    pub fn get_app(&self, app_id: &str) -> Option<Image> {
        self.lookup(Key::App(app_id.to_string()))
    }

    /// `icon` if it's loaded (an image always is); else asks for it (and is called back once it is)
    pub fn get_icon(&self, icon: &AppIcon) -> Option<Image> {
        match icon {
            AppIcon::App(app_id) => self.get_app(app_id),
            AppIcon::Name(name) => self.get(name),
            AppIcon::Image(image) => Some(image.clone()),
        }
    }

    fn lookup(&self, key: Key) -> Option<Image> {
        if matches!(&key, Key::Name(name) | Key::App(name) if name.is_empty()) {
            return None;
        }
        if let Some(image) = self.loaded.lock().unwrap().get(&key) {
            return image.clone();
        }
        if self.requested.lock().unwrap().insert(key.clone()) {
            let _ = self.requests.send(key);
        }
        None
    }
}

/// Called after each load of `apps`; dropped once it returns `false`
type Listener = Box<dyn Fn() -> bool + Send>;
static LISTENERS: Mutex<Vec<Listener>> = Mutex::new(Vec::new());

/// Wl clients' icons, shared by the world's threads (the root's, groups'), which `listen` for loads
pub fn apps() -> &'static Icons {
    static APPS: LazyLock<Icons> = LazyLock::new(|| {
        Icons::start(Arc::new(|| {
            LISTENERS.lock().unwrap().retain(|listener| listener());
        }))
    });
    &APPS
}

/// Calls `listener` after each load of `apps` until it returns `false` (eg its thread ended)
pub fn listen(listener: impl Fn() -> bool + Send + 'static) {
    LISTENERS.lock().unwrap().push(Box::new(listener));
}

/// Every icon file of the themes, by name, best first; apps' icon names by desktop id and by window class
struct Index {
    icons: HashMap<String, PathBuf>,
    /// Lowercase desktop ids (file stems)
    app_ids: HashMap<String, String>,
    /// Lowercase `StartupWMClass`es
    app_classes: HashMap<String, String>,
}

impl Index {
    fn build() -> Self {
        let data_dirs = data_dirs();
        let mut themes = Vec::new();
        let mut next = vec![gtk_theme().unwrap_or_else(|| "hicolor".to_string())];
        // the theme, what it inherits, then hicolor
        while let Some(theme) = next.pop() {
            if themes.contains(&theme) {
                continue;
            }
            for dir in &data_dirs {
                let index = dir.join("icons").join(&theme).join("index.theme");
                if let Some(inherits) = fs::read_to_string(index).ok().and_then(|text| {
                    text.lines()
                        .find_map(|line| line.strip_prefix("Inherits=").map(str::to_string))
                }) {
                    next.extend(inherits.split(',').rev().map(|s| s.trim().to_string()));
                    break;
                }
            }
            themes.push(theme);
        }
        if !themes.iter().any(|theme| theme == "hicolor") {
            themes.push("hicolor".to_string());
        }
        let mut icons: HashMap<String, (usize, u32, PathBuf)> = HashMap::new();
        for (rank, theme) in themes.iter().enumerate() {
            for dir in &data_dirs {
                walk(&dir.join("icons").join(theme), &mut |path| {
                    let Some((name, score)) = icon_file(path) else {
                        return;
                    };
                    // earlier themes first, then the size nearest `SIZE`
                    let better = icons
                        .get(&name)
                        .is_none_or(|(r, s, _)| (rank, score) < (*r, *s));
                    if better {
                        icons.insert(name, (rank, score, path.to_path_buf()));
                    }
                });
            }
        }
        for dir in &data_dirs {
            walk(&dir.join("pixmaps"), &mut |path| {
                if let Some((name, _)) = icon_file(path) {
                    icons
                        .entry(name)
                        .or_insert((usize::MAX, 0, path.to_path_buf()));
                }
            });
        }
        let (mut app_ids, mut app_classes) = (HashMap::new(), HashMap::new());
        // earlier data dirs win
        for dir in &data_dirs {
            let Ok(entries) = fs::read_dir(dir.join("applications")) else {
                continue;
            };
            for path in entries.flatten().map(|entry| entry.path()) {
                let Some(id) = path
                    .file_name()
                    .and_then(|name| name.to_str()?.strip_suffix(".desktop"))
                else {
                    continue;
                };
                let Some((icon, class)) = fs::read_to_string(&path).ok().and_then(|text| {
                    let (icon, class) = desktop_icon(&text);
                    Some((icon?, class))
                }) else {
                    continue;
                };
                if let Some(class) = class {
                    app_classes
                        .entry(class.to_lowercase())
                        .or_insert(icon.clone());
                }
                app_ids.entry(id.to_lowercase()).or_insert(icon);
            }
        }
        Self {
            icons: icons
                .into_iter()
                .map(|(name, (_, _, path))| (name, path))
                .collect(),
            app_ids,
            app_classes,
        }
    }

    fn find(&self, name: &str) -> Option<PathBuf> {
        let path = Path::new(name);
        if path.is_absolute() {
            return path.exists().then(|| path.to_path_buf());
        }
        self.icons.get(name).cloned()
    }

    /// The icon of the `.desktop` file named like `app_id` or with it as its window class, else the icon named
    /// like it (never a path: the client chose it)
    fn find_app(&self, app_id: &str) -> Option<PathBuf> {
        let app_id = app_id.to_lowercase();
        match self
            .app_ids
            .get(&app_id)
            .or_else(|| self.app_classes.get(&app_id))
        {
            Some(icon) => self.find(icon),
            None => self.icons.get(&app_id).cloned(),
        }
    }
}

/// A `.desktop` file's `Icon` and `StartupWMClass`
fn desktop_icon(text: &str) -> (Option<String>, Option<String>) {
    let (mut icon, mut class) = (None, None);
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some((key, value)) = line.split_once('=') {
            let value = Some(value.trim().to_string()).filter(|value| !value.is_empty());
            match key.trim() {
                "Icon" => icon = value,
                "StartupWMClass" => class = value,
                _ => {}
            }
        }
    }
    (icon, class)
}

/// An icon file's name and how far its size is from `SIZE` (scalable: 1, nearly the best)
fn icon_file(path: &Path) -> Option<(String, u32)> {
    let extension = path.extension()?.to_str()?;
    if !matches!(extension, "png" | "svg") {
        return None;
    }
    let name = path.file_stem()?.to_str()?.to_string();
    // a size in the path, eg `48x48/apps` or `apps/48`
    let size = path
        .ancestors()
        .skip(1)
        .filter_map(|dir| dir.file_name()?.to_str())
        .find_map(|dir| {
            dir.split('x')
                .next()?
                .split('@')
                .next()?
                .parse::<u32>()
                .ok()
        });
    let score = match (extension, size) {
        ("svg", _) => 1,
        (_, Some(size)) => size.abs_diff(SIZE) + 2,
        (_, None) => 100,
    };
    Some((name, score))
}

fn walk(dir: &Path, found: &mut impl FnMut(&Path)) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, found);
        } else {
            found(&path);
        }
    }
}

/// `$XDG_DATA_HOME` and `$XDG_DATA_DIRS`
pub fn data_dirs() -> Vec<PathBuf> {
    let home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    home.into_iter().chain(env::split_paths(&dirs)).collect()
}

/// `gtk-icon-theme-name` from GTK's settings
fn gtk_theme() -> Option<String> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    ["gtk-4.0", "gtk-3.0"].iter().find_map(|gtk| {
        fs::read_to_string(config.join(gtk).join("settings.ini"))
            .ok()?
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "gtk-icon-theme-name").then(|| value.trim().to_string())
            })
    })
}

fn load(path: &Path) -> Option<Image> {
    decode(&fs::read(path).ok()?)
}

/// An image file's bytes (PNG, ICO, JPEG..., or SVG rasterized), at most twice `SIZE` (eg a page's favicon)
#[must_use]
pub fn decode(data: &[u8]) -> Option<Image> {
    if let Ok(image) = image::load_from_memory(data) {
        // drawn small, and kept: not a whole photo (eg a notification's `image-path`)
        let image = if image.width().max(image.height()) > 2 * SIZE {
            image.thumbnail(2 * SIZE, 2 * SIZE)
        } else {
            image
        };
        let image = image.into_rgba8();
        Image::new(image.width(), image.height(), image.into_raw())
    } else {
        let tree = resvg::usvg::Tree::from_data(data, &resvg::usvg::Options::default()).ok()?;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(SIZE, SIZE)?;
        let size = tree.size();
        let scale = SIZE as f32 / size.width().max(size.height());
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        let rgba = pixmap
            .pixels()
            .iter()
            .flat_map(|pixel| {
                let color = pixel.demultiply();
                [color.red(), color.green(), color.blue(), color.alpha()]
            })
            .collect();
        Image::new(SIZE, SIZE, rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A favicon may be any image format, or SVG
    #[test]
    fn decode_reads_images_and_svg() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(32, 32, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let image = decode(&png).unwrap();
        assert_eq!(image.size(), [32, 32]);
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16"/></svg>"#;
        let image = decode(svg).unwrap();
        assert_eq!(image.size(), [SIZE, SIZE]);
        assert!(decode(b"<html>not found</html>").is_none());
    }

    #[test]
    fn a_desktop_files_icon_and_class_are_its_entrys() {
        let text = "[Desktop Entry]\nName=Gimp\nIcon = gimp \nStartupWMClass=Gimp-2.10\n\
                    [Desktop Action new]\nIcon=other\n";
        assert_eq!(
            desktop_icon(text),
            (Some("gimp".into()), Some("Gimp-2.10".into()))
        );
        assert_eq!(desktop_icon("[Desktop Entry]\nIcon=\n"), (None, None));
    }

    #[test]
    fn an_app_is_found_by_desktop_id_then_class_then_icon_name() {
        let map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            (pairs.iter())
                .map(|&(key, value)| (key.into(), value.into()))
                .collect()
        };
        let index = Index {
            icons: ["gimp", "steam", "spotify", "org.app"]
                .into_iter()
                .map(|name| (name.to_string(), PathBuf::from(format!("/{name}.png"))))
                .collect(),
            app_ids: map(&[("org.gimp.gimp", "gimp"), ("spotify", "spotify")]),
            app_classes: map(&[("steam", "steam"), ("spotify", "gimp")]),
        };
        let found = |app_id| index.find_app(app_id);
        assert_eq!(found("org.gimp.GIMP"), Some("/gimp.png".into()));
        assert_eq!(found("Steam"), Some("/steam.png".into()));
        // the desktop id wins over a class
        assert_eq!(found("spotify"), Some("/spotify.png".into()));
        assert_eq!(found("org.App"), Some("/org.app.png".into()));
        assert_eq!(found("/gimp.png"), None);
        assert_eq!(found("unknown"), None);
    }

    #[test]
    fn an_icons_size_is_its_directorys() {
        let score = |path: &str| icon_file(Path::new(path)).map(|(_, score)| score);
        assert_eq!(score("/icons/hicolor/48x48/apps/app.png"), Some(2));
        assert_eq!(score("/icons/hicolor/16x16/apps/app.png"), Some(34));
        // not its name's
        assert_eq!(score("/pixmaps/32x.png"), Some(100));
        assert_eq!(score("/icons/hicolor/scalable/apps/app.svg"), Some(1));
        assert_eq!(score("/icons/hicolor/index.theme"), None);
    }
}
