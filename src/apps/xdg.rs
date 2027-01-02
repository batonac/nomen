//! Linux and the like. Programs describe themselves in desktop entries, with
//! the types of files that they open. Which one the user prefers is in
//! `mimeapps.list`, which all desktops share.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use image::RgbaImage;

use super::{App, Suitable, Target, in_common};
use crate::desktop::{ANYTHING, FOLDER, TEXT, Types, find_program, replace_file, section};
use crate::preview::file_uri;

const DEFAULT: &str = "Default Applications";
const ADDED: &str = "Added Associations";
const REMOVED: &str = "Removed Associations";

/// Terminals, and what goes in front of a command. The first is a standard that
/// lets the user choose; GNOME looks for the others too.
const TERMINALS: [(&str, &[&str]); 14] = [
    ("xdg-terminal-exec", &[]),
    ("kgx", &["--"]),
    ("gnome-terminal", &["--"]),
    ("ptyxis", &["--"]),
    ("konsole", &["-e"]),
    ("xfce4-terminal", &["-x"]),
    ("mate-terminal", &["-x"]),
    ("ghostty", &["-e"]),
    ("foot", &[]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("footclient", &[]),
    ("xterm", &["-e"]),
];

/// Folders of icons, the best size first. Programs install theirs in hicolor;
/// the others are for entries that use one of the theme's.
const ICONS: [&str; 15] = [
    "icons/hicolor/48x48/apps",
    "icons/hicolor/64x64/apps",
    "icons/hicolor/scalable/apps",
    "icons/hicolor/128x128/apps",
    "icons/hicolor/96x96/apps",
    "icons/hicolor/256x256/apps",
    "icons/hicolor/512x512/apps",
    "icons/hicolor/1024x1024/apps",
    "icons/hicolor/32x32/apps",
    "icons/hicolor/24x24/apps",
    "icons/Adwaita/48x48/apps",
    "icons/Adwaita/scalable/apps",
    "icons/breeze/apps/48",
    "icons/breeze/apps/64",
    "pixmaps",
];

pub struct Xdg {
    /// The user's own come first in both.
    data: Vec<PathBuf>,
    config: Vec<PathBuf>,
    /// The names of the desktop that is running, in lower case.
    desktops: Vec<String>,
    /// Such as `de_AT`.
    language: String,
    registry: Mutex<Option<Arc<Registry>>>,
}

impl Xdg {
    pub fn new(data: Vec<PathBuf>, config: Vec<PathBuf>, desktops: &str, language: &str) -> Self {
        let desktops = desktops.split(':').filter(|d| !d.is_empty()).map(str::to_lowercase);
        let language = language.split(['.', '@']).next().unwrap_or_default().to_owned();
        Self { data, config, desktops: desktops.collect(), language, registry: Mutex::default() }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn detect() -> Self {
        let variable = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let language = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(variable);
        let desktops = variable("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let (data, config) = (crate::desktop::data_dirs(), crate::desktop::config_dirs());
        Self::new(data, config, &desktops, &language.unwrap_or_default())
    }

    /// The names of lists in a folder, the more important ones first.
    fn list_names(&self) -> impl Iterator<Item = String> {
        let own = self.desktops.iter().map(|desktop| format!("{desktop}-mimeapps.list"));
        own.chain(std::iter::once("mimeapps.list".to_owned()))
    }

    /// Changes along with what is installed and preferred.
    fn stamp(&self) -> Vec<(PathBuf, Option<SystemTime>)> {
        let lists = self.config.iter().flat_map(|d| self.list_names().map(|n| d.join(n)));
        let entries = self.data.iter().map(|d| d.join("applications"));
        let data_lists = entries.clone().flat_map(|d| self.list_names().map(move |n| d.join(n)));
        let types = self.data.iter().map(|d| d.join("mime/globs2"));
        let stamp = |path: PathBuf| {
            // On NixOS only what a link leads to changes, and never its date.
            let real = fs::canonicalize(path).ok()?;
            let time = fs::metadata(&real).and_then(|m| m.modified()).ok();
            Some((real, time))
        };
        lists.chain(entries).chain(data_lists).chain(types).filter_map(stamp).collect()
    }

    fn registry(&self) -> Arc<Registry> {
        // Kept while reading, so that it is only done once.
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let stamp = self.stamp();
        if let Some(known) = registry.as_ref().filter(|r| r.stamp == stamp) {
            return Arc::clone(known);
        }
        let new = Arc::new(Registry::read(self, stamp));
        *registry = Some(Arc::clone(&new));
        new
    }

    pub(super) fn suitable(&self, targets: &[Target]) -> Suitable {
        let registry = self.registry();
        let mut found =
            in_common(registry.kinds(targets).iter().map(|kind| registry.suitable(kind)));
        registry.merge(&mut found.apps);
        found
    }

    pub(super) fn default_for(&self, target: &Target) -> Option<String> {
        let registry = self.registry();
        let kind = registry.kinds(std::slice::from_ref(target)).pop()?;
        registry.suitable(&kind).apps.into_iter().next().map(|app| app.id)
    }

    pub(super) fn all(&self) -> Vec<App> {
        let registry = self.registry();
        let mut entries: Vec<&Entry> = registry.entries.values().filter(|e| e.listed).collect();
        entries.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut apps = entries.into_iter().map(Entry::app).collect();
        registry.merge(&mut apps);
        apps
    }

    pub(super) fn icon(&self, id: &str, side: u32) -> Option<RgbaImage> {
        let registry = self.registry();
        let icon = registry.entries.get(id)?.icon.clone()?;
        if icon.starts_with('/') {
            return crate::preview::icon(Path::new(&icon), side);
        }
        // Some have an extension although they should not.
        let name = [".png", ".svg", ".xpm"].iter().find_map(|e| icon.strip_suffix(e));
        let name = name.unwrap_or(&icon);
        let files = registry.icon_folders.iter().flat_map(|folder| {
            ["png", "svg"].map(|extension| folder.join(format!("{name}.{extension}")))
        });
        files.filter(|f| f.is_file()).find_map(|f| crate::preview::icon(&f, side))
    }

    pub(super) fn open(&self, id: &str, paths: &[PathBuf]) -> Result<(), String> {
        let registry = self.registry();
        let entry = registry.entries.get(id).ok_or("This program is no longer installed")?;
        for mut command in entry.commands(paths)? {
            let fail = |e| format!("Could not start {}: {e}", entry.name);
            let mut child = command.spawn().map_err(fail)?;
            // Otherwise what is left of it stays around until Nomen is closed.
            std::thread::spawn(move || child.wait());
        }
        Ok(())
    }

    /// How many types these files have, and whether they are merely any text.
    /// `None` if one could be anything, as its type is then the one of all
    /// files that nothing is known about.
    pub(super) fn alike(&self, targets: &[Target]) -> Option<(usize, bool)> {
        let registry = self.registry();
        let kinds = registry.kinds(targets);
        if kinds.iter().any(|kind| kind == ANYTHING) {
            return None;
        }
        Some((kinds.len(), kinds == [TEXT]))
    }

    pub(super) fn set_default(&self, id: &str, targets: &[Target]) -> Result<(), String> {
        let registry = self.registry();
        let folder = self.config.first().ok_or("There is no folder for settings")?;
        for kind in registry.kinds(targets) {
            // A list only for this desktop would win over the one for all.
            let lists: Vec<PathBuf> = self.list_names().map(|name| folder.join(name)).collect();
            let text = |list: &Path| fs::read_to_string(list);
            let decides = |list: &PathBuf| {
                text(list).is_ok_and(|t| section(&t, DEFAULT).contains_key(&*kind))
            };
            let list = lists.iter().find(|list| decides(list)).or(lists.last());
            let list = list.ok_or("There is no folder for settings")?;
            let fail = |e| format!("{}: {e}", list.display());
            let old = match text(list) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                result => result.map_err(fail)?,
            };
            let new = prefer(&old, &kind, id);
            if new != old {
                replace_file(list, &new).map_err(fail)?;
            }
        }
        Ok(())
    }
}

/// Make `id` the default for `kind` in the text of a `mimeapps.list`.
fn prefer(text: &str, kind: &str, id: &str) -> String {
    let others = |value: Option<&str>| -> Vec<String> {
        ids(value.unwrap_or_default()).filter(|other| *other != id).map(str::to_owned).collect()
    };
    let text = edit(text, DEFAULT, kind, |_| Some(format!("{id};")));
    let text = edit(&text, ADDED, kind, |old| {
        let all: Vec<String> = std::iter::once(id.to_owned()).chain(others(old)).collect();
        Some(format!("{};", all.join(";")))
    });
    edit(&text, REMOVED, kind, |old| {
        let others = others(old);
        (!others.is_empty()).then(|| format!("{};", others.join(";")))
    })
}

/// Change the value of a key below a heading, and leave all else as it is.
fn edit(
    text: &str,
    heading: &str,
    key: &str,
    change: impl FnOnce(Option<&str>) -> Option<String>,
) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let heading = format!("[{heading}]");
    let start = lines.iter().position(|l| l.trim() == heading);
    let end = start.map_or(lines.len(), |start| {
        let next = lines[start + 1..].iter().position(|l| l.trim_start().starts_with('['));
        next.map_or(lines.len(), |next| start + 1 + next)
    });
    let found = start.and_then(|start| {
        let is_key = |l: &String| l.split_once('=').is_some_and(|(k, _)| k.trim() == key);
        lines[start + 1..end].iter().position(is_key).map(|i| start + 1 + i)
    });
    let old = found.and_then(|i| lines[i].split_once('=')).map(|(_, value)| value.trim());
    match (change(old), found, start) {
        (Some(new), Some(i), _) => lines[i] = format!("{key}={new}"),
        (Some(new), None, Some(start)) => lines.insert(start + 1, format!("{key}={new}")),
        (Some(new), None, None) => {
            if lines.last().is_some_and(|l| !l.is_empty()) {
                lines.push(String::new());
            }
            lines.extend([heading, format!("{key}={new}")]);
        }
        (None, Some(i), _) => {
            lines.remove(i);
        }
        (None, None, _) => return text.to_owned(),
    }
    lines.join("\n") + "\n"
}

/// The programs in a value such as `a.desktop;b.desktop;`.
fn ids(value: &str) -> impl Iterator<Item = &str> {
    value.split(';').map(str::trim).filter(|id| !id.is_empty())
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    name: String,
    /// A program and its arguments, with codes for the files.
    exec: Vec<String>,
    icon: Option<String>,
    kinds: Vec<String>,
    terminal: bool,
    folder: Option<PathBuf>,
    file: PathBuf,
    /// Which of the data folders it is in.
    dir: usize,
    /// Whether it is among all programs, and not only for its own types.
    listed: bool,
}

/// Undo what the format of strings in desktop entries needs.
fn unescape(value: &str) -> String {
    let mut result = String::new();
    let mut characters = value.chars();
    while let Some(c) = characters.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        match characters.next() {
            Some('s') => result.push(' '),
            Some('n') => result.push('\n'),
            Some('t') => result.push('\t'),
            Some('r') => result.push('\r'),
            Some('\\') => result.push('\\'),
            Some(other) => result.extend(['\\', other]),
            None => result.push('\\'),
        }
    }
    result
}

/// How an argument takes files.
fn takes(argument: &str) -> Option<char> {
    let after = argument.split('%').skip(1);
    // What follows `%%` only looks like a code.
    let mut literal = false;
    for part in after {
        let code = part.chars().next().filter(|_| !literal);
        literal = code.is_none() && !literal;
        if let Some(code @ ('f' | 'F' | 'u' | 'U')) = code {
            return Some(code);
        }
    }
    None
}

impl Entry {
    /// `None` if it isn't a program that can open files here.
    fn parse(text: &str, id: String, file: PathBuf, dir: usize, xdg: &Xdg) -> Option<Self> {
        let entry = section(text, "Desktop Entry");
        let is = |key: &str| entry.get(key).is_some_and(|v| *v == "true");
        if entry.get("Type") != Some(&"Application") || is("Hidden") {
            return None;
        }
        if entry.get("TryExec").is_some_and(|program| find_program(&unescape(program)).is_none()) {
            return None;
        }
        let exec = shlex::split(&unescape(entry.get("Exec")?))?;
        find_program(exec.first()?)?;
        if !exec.iter().any(|a| takes(a).is_some()) {
            return None;
        }

        let language = xdg.language.split('_').next().unwrap_or_default();
        let names = [&*xdg.language, language].map(|l| format!("Name[{l}]"));
        let name = names.iter().find_map(|n| entry.get(&**n)).or_else(|| entry.get("Name"))?;
        let here = |key: &str| {
            let desktops = entry.get(key)?;
            Some(ids(desktops).any(|d| xdg.desktops.contains(&d.to_lowercase())))
        };
        let listed = !is("NoDisplay")
            && here("OnlyShowIn").unwrap_or(true)
            && !here("NotShowIn").unwrap_or(false)
            // Itself.
            && id != "nomen.desktop";
        Some(Self {
            name: unescape(name),
            exec,
            icon: entry.get("Icon").map(|i| unescape(i)).filter(|i| !i.is_empty()),
            kinds: entry
                .get("MimeType")
                .map_or_else(Vec::new, |k| ids(k).map(str::to_owned).collect()),
            terminal: is("Terminal"),
            folder: entry.get("Path").map(|p| unescape(p).into()).filter(|p: &PathBuf| p.is_dir()),
            id,
            file,
            dir,
            listed,
        })
    }

    fn app(&self) -> App {
        App { id: self.id.clone(), name: self.name.clone() }
    }

    /// What to run to open these files: once, or for each if it takes only one.
    fn commands(&self, paths: &[PathBuf]) -> Result<Vec<Command>, String> {
        let many = self.exec.iter().any(|a| matches!(takes(a), Some('F' | 'U')));
        let groups = if many { vec![paths] } else { paths.chunks(1).collect() };
        groups.into_iter().map(|paths| self.command(paths)).collect()
    }

    fn command(&self, paths: &[PathBuf]) -> Result<Command, String> {
        let mut words: Vec<OsString> = Vec::new();
        for argument in &self.exec {
            match argument.as_str() {
                "%F" => words.extend(paths.iter().map(|p| p.clone().into_os_string())),
                "%U" => words.extend(paths.iter().map(|p| file_uri(p).into())),
                "%i" => {
                    if let Some(icon) = &self.icon {
                        words.extend(["--icon".into(), icon.into()]);
                    }
                }
                _ => words.extend(self.fill_in(argument, paths.first())),
            }
        }
        if self.terminal {
            let preferred = std::env::var("TERMINAL").ok().filter(|t| find_program(t).is_some());
            let known = TERMINALS.iter().find(|(name, _)| find_program(name).is_some());
            let mut all: Vec<OsString> = match (known, preferred) {
                (Some((name @ "xdg-terminal-exec", _)), _) => vec![name.into()],
                (_, Some(own)) => {
                    let name = Path::new(&own).file_name();
                    let known = TERMINALS.iter().find(|(known, _)| name == Some(OsStr::new(known)));
                    let arguments = known.map_or(&["-e"][..], |(_, arguments)| arguments);
                    std::iter::once(own.clone().into())
                        .chain(arguments.iter().map(Into::into))
                        .collect()
                }
                (Some((name, arguments)), None) => {
                    std::iter::once(name).chain(*arguments).map(Into::into).collect()
                }
                (None, None) => {
                    return Err(format!("{} needs a terminal, and none was found", self.name));
                }
            };
            all.append(&mut words);
            words = all;
        }

        let mut command = Command::new(&words[0]);
        command.args(&words[1..]);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(folder) = &self.folder {
            command.current_dir(folder);
        }
        // So that it isn't stopped along with Nomen by Ctrl+C in a terminal.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        Ok(command)
    }

    /// Replace the codes in an argument. Nothing is left of one that was only
    /// a code without a meaning.
    fn fill_in(&self, argument: &str, path: Option<&PathBuf>) -> Option<OsString> {
        let mut result = OsString::new();
        let mut rest = argument;
        while let Some((before, after)) = rest.split_once('%') {
            result.push(before);
            let mut characters = after.chars();
            match (characters.next(), path) {
                (Some('f' | 'F'), Some(path)) => result.push(path),
                (Some('u' | 'U'), Some(path)) => result.push(file_uri(path)),
                (Some('c'), _) => result.push(&self.name),
                (Some('k'), _) => result.push(&self.file),
                (Some('%') | None, _) => result.push("%"),
                _ => {}
            }
            rest = characters.as_str();
        }
        result.push(rest);
        (argument.is_empty() || !result.is_empty()).then_some(result)
    }
}

/// What a `mimeapps.list` says, by type.
#[derive(Default)]
struct List {
    defaults: HashMap<String, Vec<String>>,
    added: HashMap<String, Vec<String>>,
    removed: HashMap<String, Vec<String>>,
}

impl List {
    fn parse(text: &str, types: &Types) -> Self {
        let read = |heading: &str| {
            let mut result: HashMap<String, Vec<String>> = HashMap::new();
            let mut lines: Vec<_> = section(text, heading).into_iter().collect();
            // What is under another name of a type comes second.
            lines.sort_unstable_by_key(|(kind, _)| (types.proper_name(kind) != *kind, *kind));
            for (kind, value) in lines {
                let known = result.entry(types.proper_name(kind).to_owned()).or_default();
                known.extend(ids(value).map(str::to_owned));
            }
            result
        };
        Self { defaults: read(DEFAULT), added: read(ADDED), removed: read(REMOVED) }
    }
}

/// Where associations come from, in order of importance.
enum Level {
    List(List),
    /// The programs installed in this data folder.
    Entries(usize),
}

/// What is installed and preferred.
struct Registry {
    stamp: Vec<(PathBuf, Option<SystemTime>)>,
    types: Types,
    entries: HashMap<String, Entry>,
    levels: Vec<Level>,
    icon_folders: Vec<PathBuf>,
}

impl Registry {
    fn read(xdg: &Xdg, stamp: Vec<(PathBuf, Option<SystemTime>)>) -> Self {
        let types = Types::read(&xdg.data);
        let mut levels = Vec::new();
        let add_lists = |levels: &mut Vec<Level>, folder: &Path| {
            let texts = xdg.list_names().filter_map(|n| fs::read_to_string(folder.join(n)).ok());
            levels.extend(texts.map(|text| Level::List(List::parse(&text, &types))));
        };
        xdg.config.iter().for_each(|folder| add_lists(&mut levels, folder));

        let mut entries = HashMap::new();
        // Also those that are hidden, which hides them further down as well.
        let mut seen = HashSet::new();
        for (i, dir) in xdg.data.iter().enumerate() {
            let folder = dir.join("applications");
            add_lists(&mut levels, &folder);
            levels.push(Level::Entries(i));
            for (id, file) in desktop_files(&folder) {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&file) else { continue };
                if let Some(mut entry) = Entry::parse(&text, id, file, i, xdg) {
                    for kind in &mut entry.kinds {
                        *kind = types.proper_name(kind).to_owned();
                    }
                    entries.insert(entry.id.clone(), entry);
                }
            }
        }
        let folders = ICONS.iter().flat_map(|name| xdg.data.iter().map(move |dir| dir.join(name)));
        let icon_folders = folders.filter(|folder| folder.is_dir()).collect();
        Self { stamp, types, entries, levels, icon_folders }
    }

    /// Some programs have several entries that look and do the same.
    fn merge(&self, apps: &mut Vec<App>) {
        let mut seen = HashSet::new();
        apps.retain(|app| {
            let program = self.entries.get(&app.id).and_then(|e| e.exec.first());
            seen.insert((app.name.clone(), program))
        });
    }

    /// The different types of these files.
    fn kinds(&self, targets: &[Target]) -> Vec<String> {
        let mut kinds: Vec<String> = Vec::new();
        for target in targets {
            let kind =
                if target.folder { FOLDER.to_owned() } else { self.types.for_file(&target.path) };
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds
    }

    /// As the specification says: for the type itself and then for each more
    /// general one, first the defaults and then what else is associated.
    fn suitable(&self, kind: &str) -> Suitable {
        let mut apps: Vec<App> = Vec::new();
        let mut add = |id: &str| {
            if let Some(entry) = self.entries.get(id)
                && apps.iter().all(|app| app.id != id)
            {
                apps.push(entry.app());
            }
        };
        for kind in self.types.ancestry(kind) {
            for level in &self.levels {
                if let Level::List(list) = level {
                    list.defaults.get(&kind).into_iter().flatten().for_each(|id| add(id));
                }
            }
            let mut removed: HashSet<&str> = HashSet::new();
            for level in &self.levels {
                match level {
                    Level::List(list) => {
                        let added = list.added.get(&kind).into_iter().flatten();
                        added.filter(|id| !removed.contains(id.as_str())).for_each(|id| add(id));
                        let gone = list.removed.get(&kind).into_iter().flatten();
                        removed.extend(gone.map(String::as_str));
                    }
                    Level::Entries(dir) => {
                        let fits = |e: &&Entry| e.dir == *dir && e.kinds.contains(&kind);
                        let found = self.entries.values().filter(fits).map(|e| e.id.as_str());
                        let mut found: Vec<&str> =
                            found.filter(|id| !removed.contains(id)).collect();
                        found.sort_unstable();
                        found.into_iter().for_each(&mut add);
                    }
                }
            }
        }
        Suitable { has_default: !apps.is_empty(), apps }
    }
}

/// The desktop entries in a folder and the ones in it, and their IDs.
fn desktop_files(folder: &Path) -> Vec<(String, PathBuf)> {
    fn walk(folder: &Path, prefix: &str, depth: usize, files: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = fs::read_dir(folder) else { return };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let id = format!("{prefix}{name}");
            if name.ends_with(".desktop") {
                files.push((id, entry.path()));
            } else if depth > 0 && entry.path().is_dir() {
                walk(&entry.path(), &format!("{id}-"), depth - 1, files);
            }
        }
    }
    let mut files = Vec::new();
    walk(folder, "", 3, &mut files);
    files.sort_unstable();
    files
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    struct System {
        dir: tempfile::TempDir,
        xdg: Xdg,
    }

    impl System {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name);
            for folder in ["own/applications", "system/applications/kde", "system/mime", "config"] {
                fs::create_dir_all(path(folder)).unwrap();
            }
            let globs = "50:text/markdown:*.md\n50:text/plain:*.txt\n50:image/png:*.png\n";
            fs::write(path("system/mime/globs2"), globs).unwrap();
            let data = vec![path("own"), path("system")];
            let xdg = Xdg::new(data, vec![path("config")], "niri:Other", "de_AT.UTF-8");
            Self { xdg, dir }
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.dir.path().join(name), text).unwrap();
        }

        fn install(&self, name: &str, more: &str) {
            let text = format!("[Desktop Entry]\nType=Application\nName={name}\n{more}\n");
            self.write(&format!("system/applications/{name}.desktop"), &text);
        }

        fn target(&self, name: &str) -> Target {
            self.write(name, "x");
            Target { path: self.dir.path().join(name), folder: false }
        }

        /// Afresh, because dates of files aren't precise enough for tests.
        fn suitable(&self, names: &[&str]) -> Vec<String> {
            *self.xdg.registry.lock().unwrap() = None;
            let targets: Vec<_> = names.iter().map(|n| self.target(n)).collect();
            self.xdg.suitable(&targets).apps.into_iter().map(|a| a.name).collect()
        }
    }

    #[test]
    fn programs_are_found_in_the_order_of_the_specification() {
        let system = System::new();
        system.install("edit", "Exec=sh %f\nMimeType=text/plain;");
        system.install("mark", "Exec=sh %f\nMimeType=text/markdown;\nName[de]=Marke");
        system.install("zeal", "Exec=sh %U\nMimeType=text/markdown;text/plain;image/png;");
        system.install("gone", "Exec=/nowhere %f\nMimeType=text/plain;");
        system.install("plain", "Exec=sh\nMimeType=text/plain;");
        system.install("kde/part", "Exec=sh %f\nMimeType=image/png;");
        system.install("kde/part2", "Exec=sh %f\nMimeType=image/png;\nNoDisplay=true");
        assert_eq!(system.suitable(&["a.txt"]), ["edit", "zeal"]);
        // Localised, and what is for any text comes later.
        assert_eq!(system.suitable(&["a.md"]), ["Marke", "zeal", "edit"]);
        assert_eq!(system.suitable(&["a.png"]), ["kde/part", "kde/part2", "zeal"]);
        assert_eq!(system.suitable(&["a.png", "a.txt"]), ["zeal"]);
        // Two entries for one program.
        let twin =
            "[Desktop Entry]\nType=Application\nName=zeal\nExec=sh %f\nMimeType=image/png;\n";
        system.write("system/applications/zeal2.desktop", twin);
        assert_eq!(system.suitable(&["a.png"]), ["kde/part", "kde/part2", "zeal"]);
        let all = system.xdg.all();
        let listed: HashSet<&str> = all.iter().map(|a| a.id.as_str()).collect();
        let expected = ["edit.desktop", "mark.desktop", "zeal.desktop", "kde-part.desktop"];
        assert_eq!(listed, HashSet::from(expected));

        // Preferences, where those of the desktop come first.
        let list = "[Default Applications]\ntext/plain=missing.desktop;zeal.desktop\n\
                    [Added Associations]\nimage/png=edit.desktop;\n\
                    [Removed Associations]\nimage/png=kde-part.desktop;\n";
        system.write("config/mimeapps.list", list);
        assert_eq!(system.suitable(&["a.txt"]), ["zeal", "edit"]);
        assert_eq!(system.suitable(&["a.png"]), ["edit", "kde/part2", "zeal"]);
        let own = "[Default Applications]\ntext/plain=edit.desktop\n";
        system.write("config/niri-mimeapps.list", own);
        assert_eq!(system.suitable(&["a.txt"]), ["edit", "zeal"]);

        // The user's own entry replaces the one of the system, even by nothing.
        system.write(
            "own/applications/zeal.desktop",
            "[Desktop Entry]\nType=Application\nHidden=true\n",
        );
        assert_eq!(system.suitable(&["a.txt"]), ["edit"]);
    }

    #[test]
    fn the_default_can_be_changed() {
        let system = System::new();
        system.install("edit", "Exec=sh %f\nMimeType=text/plain;");
        system.install("mark", "Exec=sh %f\nMimeType=text/markdown;");
        assert_eq!(system.suitable(&["a.md"]), ["mark", "edit"]);
        let file = system.target("a.md");
        system.xdg.set_default("edit.desktop", std::slice::from_ref(&file)).unwrap();
        assert_eq!(system.suitable(&["a.md"]), ["edit", "mark"]);
        let list = system.dir.path().join("config/mimeapps.list");
        let text = fs::read_to_string(&list).unwrap();
        assert_eq!(
            text,
            "[Default Applications]\ntext/markdown=edit.desktop;\n\n\
             [Added Associations]\ntext/markdown=edit.desktop;\n"
        );
        let apps = crate::apps::Apps::xdg(Xdg::new(
            system.xdg.data.clone(),
            system.xdg.config.clone(),
            "",
            "",
        ));
        let alike = |names: &[&str]| {
            let targets: Vec<_> = names.iter().map(|n| system.target(n)).collect();
            apps.alike(&targets)
        };
        assert_eq!(alike(&["a.md", "B.MD"]).as_deref(), Some(".md files"));
        assert_eq!(alike(&["a.md", "b.png"]).as_deref(), Some("files of these types"));
        assert_eq!(alike(&["a.unknown"]).as_deref(), Some("all plain text files"));
        system.write("data", "\0");
        let data = Target { path: system.dir.path().join("data"), folder: false };
        assert_eq!(apps.alike(&[data]), None);
        // Where the desktop has its own opinion, that is what has to change.
        system.write(
            "config/niri-mimeapps.list",
            "[Default Applications]\ntext/markdown=edit.desktop\n",
        );
        system.xdg.set_default("mark.desktop", &[file]).unwrap();
        assert_eq!(system.suitable(&["a.md"]), ["mark", "edit"]);
        assert_eq!(fs::read_to_string(&list).unwrap(), text);
    }

    #[test]
    fn lists_keep_everything_else() {
        let old = "# Mine\n[Added Associations]\nimage/png=a.desktop;b.desktop;\ntext/html=c.desktop\n\n\
                   [Removed Associations]\nimage/png=b.desktop\n\n[Default Applications]\nimage/png = a.desktop\n";
        assert_eq!(
            prefer(old, "image/png", "b.desktop"),
            "# Mine\n[Added Associations]\nimage/png=b.desktop;a.desktop;\ntext/html=c.desktop\n\n\
             [Removed Associations]\n\n[Default Applications]\nimage/png=b.desktop;\n"
        );
    }

    fn words(exec: &str, paths: &[&str]) -> Vec<Vec<String>> {
        let xdg = Xdg::new(Vec::new(), Vec::new(), "", "");
        let text =
            format!("[Desktop Entry]\nType=Application\nName=My App\nIcon=mine\nExec={exec}\n");
        let entry = Entry::parse(&text, "a.desktop".into(), "/a.desktop".into(), 0, &xdg).unwrap();
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        let text = |s: &OsStr| s.to_str().unwrap().to_owned();
        let words = |c: &Command| {
            std::iter::once(text(c.get_program())).chain(c.get_args().map(text)).collect()
        };
        entry.commands(&paths).unwrap().iter().map(words).collect()
    }

    #[test]
    fn commands_are_filled_in() {
        let files = ["/a b.txt", "/$(c).txt"];
        assert_eq!(words("sh -x %F", &files), [["sh", "-x", "/a b.txt", "/$(c).txt"]]);
        assert_eq!(
            words("sh %u", &files),
            [["sh", "file:///a%20b.txt"], ["sh", "file:///$(c).txt"]]
        );
        assert_eq!(words("sh --at=%f 100%% %m", &files[..1]), [["sh", "--at=/a b.txt", "100%"]]);
        assert_eq!(
            words(r#"sh "a \\"b\\"" "" %i %c %k %f"#, &files[..1]),
            [["sh", "a \"b\"", "", "--icon", "mine", "My App", "/a.desktop", "/a b.txt"]]
        );
        assert_eq!(takes("%%f"), None);
        assert_eq!(takes("%%%f"), Some('f'));
    }

    #[test]
    fn programs_are_started() {
        let system = System::new();
        let result = system.dir.path().join("result");
        let script = format!("printf '%%s\\\\n' \\\"\\$@\\\" > '{}'", result.display());
        system.install("edit", &format!("Exec=sh -c \"{script}\" sh %F\nMimeType=text/plain;"));
        let paths = [system.target("one.txt").path, system.target("it's \"two\".txt").path];
        system.xdg.open("edit.desktop", &paths).unwrap();
        let expected = format!("{}\n{}\n", paths[0].display(), paths[1].display());
        let start = Instant::now();
        while fs::read_to_string(&result).unwrap_or_default() != expected {
            assert!(start.elapsed() < Duration::from_secs(10), "{:?}", fs::read_to_string(&result));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(system.xdg.open("missing.desktop", &paths).is_err());
    }
}
