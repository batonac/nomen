//! The thumbnailers that programs on Linux install for all file managers: a
//! `.thumbnailer` file names a command and the types of files it is for.
//!
//! They parse files from anywhere, so they run without access to the network
//! or to any other file of the user, if Bubblewrap can arrange that.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use super::Outcome;
use crate::preview::{decode, file_uri};

const TIME_LIMIT: Duration = Duration::from_secs(15);
/// The parts of the system that programs need, all of them read-only.
const VISIBLE: [&str; 15] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/nix/store",
    "/gnu/store",
    "/run/current-system",
    "/etc/alternatives",
    "/etc/fonts",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/static",
];

/// Where programs install their data, the user's own first.
#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn data_dirs() -> Vec<PathBuf> {
    let system = std::env::var_os("XDG_DATA_DIRS").filter(|dirs| !dirs.is_empty());
    let system = system.unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs::data_dir().into_iter().chain(std::env::split_paths(&system)).collect()
}

pub struct Xdg {
    dirs: Vec<PathBuf>,
    /// Read when first needed.
    registry: OnceLock<Registry>,
}

impl Xdg {
    pub fn new(data_dirs: Vec<PathBuf>) -> Self {
        Self { dirs: data_dirs, registry: OnceLock::new() }
    }

    pub(super) fn picture(&self, path: &Path, side: u32) -> Outcome {
        let registry = self.registry.get_or_init(|| Registry::read(&self.dirs));
        let Some(command) = registry.command_for(path) else { return Outcome::Nothing };
        run(command, path, side).unwrap_or(Outcome::Nothing)
    }
}

/// What is installed.
#[derive(Default)]
struct Registry {
    /// Commands by the type of files they are for.
    commands: HashMap<String, Arc<[String]>>,
    /// Types and how sure they are, by extension.
    types: HashMap<String, Vec<(u32, String)>>,
    /// The proper name of types that have several.
    aliases: HashMap<String, String>,
}

impl Registry {
    fn read(dirs: &[PathBuf]) -> Self {
        let mut registry = Self::default();
        for dir in dirs {
            let read = |name: &str| fs::read_to_string(dir.join("mime").join(name));
            registry.add_aliases(&read("aliases").unwrap_or_default());
            registry.add_types(&read("globs2").unwrap_or_default());
        }
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir.join("thumbnailers")) else { continue };
            let mut files: Vec<_> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
            files.retain(|f| f.extension().is_some_and(|e| e == "thumbnailer"));
            files.sort_unstable();
            for file in files {
                registry.add_thumbnailer(&fs::read_to_string(file).unwrap_or_default());
            }
        }
        registry
    }

    /// Lines such as `application/x-pdf application/pdf`.
    fn add_aliases(&mut self, text: &str) {
        for (alias, name) in text.lines().filter_map(|l| l.split_once(' ')) {
            self.aliases.entry(alias.to_owned()).or_insert_with(|| name.trim().to_owned());
        }
    }

    /// Lines such as `50:video/mp4:*.mp4`.
    fn add_types(&mut self, text: &str) {
        for line in text.lines() {
            let mut parts = line.split(':');
            let (Some(weight), Some(kind), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let (Ok(weight), Some(extension)) = (weight.parse(), glob.strip_prefix("*.")) else {
                continue;
            };
            let types = self.types.entry(extension.to_lowercase()).or_default();
            if types.iter().all(|(_, known)| known != kind) {
                types.push((weight, kind.to_owned()));
                // Stable, so that the user's own stay in front.
                types.sort_by_key(|(weight, _)| std::cmp::Reverse(*weight));
            }
        }
    }

    fn add_thumbnailer(&mut self, text: &str) {
        let mut lines = text.lines().map(str::trim);
        let entry: HashMap<&str, &str> = lines
            .by_ref()
            .skip_while(|l| *l != "[Thumbnailer Entry]")
            .skip(1)
            .take_while(|l| !l.starts_with('['))
            .filter_map(|l| l.split_once('='))
            .map(|(key, value)| (key.trim(), value.trim()))
            .collect();
        if entry.get("TryExec").is_some_and(|program| find_program(program).is_none()) {
            return;
        }
        let Some(command) = entry.get("Exec").and_then(|exec| shlex::split(exec)) else { return };
        if command.is_empty() {
            return;
        }
        let command: Arc<[String]> = command.into();
        for kind in entry.get("MimeType").into_iter().flat_map(|types| types.split(';')) {
            let kind = self.proper_name(kind.trim()).to_owned();
            self.commands.entry(kind).or_insert_with(|| Arc::clone(&command));
        }
    }

    fn proper_name<'a>(&'a self, kind: &'a str) -> &'a str {
        self.aliases.get(kind).map_or(kind, String::as_str)
    }

    fn command_for(&self, path: &Path) -> Option<&[String]> {
        let name = path.file_name()?.to_str()?.to_lowercase();
        // The longest known extension counts, as in `.tar.gz`.
        let extensions = name.match_indices('.').map(|(i, _)| &name[i + 1..]);
        let types = extensions.filter_map(|e| self.types.get(e)).next()?;
        types.iter().find_map(|(_, kind)| self.commands.get(self.proper_name(kind)).map(|c| &**c))
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    // An absolute path replaces the folder it is joined to.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut candidates = std::env::split_paths(&path).map(|dir| dir.join(name));
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|p| p.is_file());
    }
    candidates.find(|p| p.is_file())
}

/// Bubblewrap, if it is installed and allowed to do its work here.
static BUBBLEWRAP: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    // Packages can name one that isn't on the path.
    let program = option_env!("NOMEN_BWRAP").map(PathBuf::from).filter(|p| p.is_file());
    let program = program.or_else(|| find_program("bwrap"))?;
    let works = find_program("true").is_some_and(|nothing| {
        let mut test = Command::new(&program);
        test.args(["--ro-bind", "/", "/", "--unshare-all", "--dev", "/dev", "--proc", "/proc"]);
        quiet(test.arg(nothing)).status().is_ok_and(|status| status.success())
    });
    works.then_some(program)
});

fn quiet(command: &mut Command) -> &mut Command {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
}

/// `None` if it could not be tried properly.
fn run(command: &[String], path: &Path, side: u32) -> Option<Outcome> {
    let program = find_program(&command[0])?;
    let folder = tempfile::Builder::new().prefix("nomen-").tempdir().ok()?;
    let output = folder.path().join("thumbnail.png");
    let arguments = command[1..].iter().map(|a| fill_in(a, path, &output, side));

    let mut process = match BUBBLEWRAP.as_deref() {
        Some(bubblewrap) => {
            let mut process = Command::new(bubblewrap);
            sandbox(&mut process, &program, path, folder.path());
            process.arg("--").arg(&program);
            process
        }
        None => Command::new(&program),
    };
    process.args(arguments).env("GIO_USE_VFS", "local").current_dir("/");
    let mut child = quiet(&mut process).spawn().ok()?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < TIME_LIMIT => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(40));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                // It would only take as long the next time.
                return Some(Outcome::Failed);
            }
        }
    };
    let picture = status
        .success()
        .then(|| fs::read(&output).ok())
        .flatten()
        .and_then(|data| decode(std::io::Cursor::new(data), side));
    Some(picture.map_or(Outcome::Failed, Outcome::Picture))
}

/// Only the file, the folder for the result and the system itself.
fn sandbox(process: &mut Command, program: &Path, path: &Path, folder: &Path) {
    process.args(["--unshare-all", "--die-with-parent", "--new-session"]);
    process.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
    for part in VISIBLE {
        process.args(["--ro-bind-try", part, part]);
    }
    if !VISIBLE.iter().any(|part| program.starts_with(part)) {
        process.arg("--ro-bind").args([program, program]);
    }
    process.arg("--ro-bind").args([path, path]);
    process.arg("--bind").args([folder, folder]);
    process.arg("--setenv").arg("HOME").arg(folder);
    for name in ["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
        process.args(["--unsetenv", name]);
    }
}

/// Replace the codes in an argument of the command.
fn fill_in(argument: &str, path: &Path, output: &Path, side: u32) -> OsString {
    let mut result = OsString::new();
    let mut rest = argument;
    while let Some((before, after)) = rest.split_once('%') {
        result.push(before);
        let mut characters = after.chars();
        match characters.next() {
            Some('i') => result.push(path),
            Some('u') => result.push(file_uri(path)),
            Some('o') => result.push(output),
            Some('s') => result.push(side.to_string()),
            Some('%') => result.push("%"),
            // Not one of ours to replace.
            Some(other) => result.push(format!("%{other}")),
            None => result.push("%"),
        }
        rest = characters.as_str();
    }
    result.push(OsStr::new(rest));
    result
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const PICTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/ui/icons/nomen.png");

    /// A data folder with a thumbnailer that runs this script.
    fn install(dir: &Path, script: &str) -> Xdg {
        for folder in ["mime", "thumbnailers"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let globs = "# Comment\n50:text/x-other:*.foo\n60:application/x-foo:*.foo\n\
                     50:application/x-tar-foo:*.tar.foo\n50:application/x-bar:*.bar:cs\n";
        fs::write(dir.join("mime/globs2"), globs).unwrap();
        fs::write(dir.join("mime/aliases"), "application/foo application/x-foo\n").unwrap();
        let program = dir.join("make thumbnail");
        fs::write(&program, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let program = program.display();
        let entry = format!(
            "[Thumbnailer Entry]\nTryExec={program}\n\
             Exec=\"{program}\" -s %s %u %i %o 100%%\nMimeType=application/foo;\n"
        );
        fs::write(dir.join("thumbnailers/a.thumbnailer"), entry).unwrap();
        let missing = "[Thumbnailer Entry]\nTryExec=/nowhere\nExec=/nowhere %i %o\n\
                       MimeType=application/x-bar;\n";
        fs::write(dir.join("thumbnailers/b.thumbnailer"), missing).unwrap();
        Xdg::new(vec![dir.join("absent"), dir.to_owned()])
    }

    #[test]
    fn installed_thumbnailers_are_run() {
        let dir = tempfile::tempdir().unwrap();
        // It gets the file, and can write the result only.
        let script =
            r#"[ "$1 $2 $6" = "-s 64 100%" ] && [ "${3#file:///}" != "$3" ] && cat "$4" > "$5""#;
        let xdg = install(dir.path(), script);
        let file = dir.path().join("a picture.FOO");
        fs::copy(PICTURE, &file).unwrap();
        let Outcome::Picture(picture) = xdg.picture(&file, 64) else { panic!("no picture") };
        assert_eq!(picture.width().max(picture.height()), 64);

        fs::write(&file, "broken").unwrap();
        assert_eq!(xdg.picture(&file, 64), Outcome::Failed);
        for other in ["a.tar.foo", "a.bar", "a.unknown", "foo"] {
            let file = dir.path().join(other);
            fs::copy(PICTURE, &file).unwrap();
            assert_eq!(xdg.picture(&file, 64), Outcome::Nothing, "{other}");
        }
    }

    #[test]
    fn thumbnailers_cannot_see_other_files() {
        if BUBBLEWRAP.is_none() {
            eprintln!("skipped: Bubblewrap is not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        fs::write(&secret, "x").unwrap();
        let script = format!("[ -e '{}' ] || cat \"$4\" > \"$5\"", secret.display());
        let xdg = install(dir.path(), &script);
        let file = dir.path().join("a.foo");
        fs::copy(PICTURE, &file).unwrap();
        assert!(matches!(xdg.picture(&file, 64), Outcome::Picture(_)));
    }
}
