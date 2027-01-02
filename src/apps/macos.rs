//! Launch Services, which Finder asks as well. Programs are known by the path
//! of their bundle.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use image::RgbaImage;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::NSObjectProtocol;
use objc2::sel;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSError, NSFileManager, NSString, NSURL};

use super::{App, Suitable, Target};

/// Starting a large program can take a while.
const TIME_LIMIT: Duration = Duration::from_secs(30);

const FOLDERS: [&str; 4] = [
    "/Applications",
    "/Applications/Utilities",
    "/System/Applications",
    "/System/Applications/Utilities",
];

fn url(path: &Path) -> Option<Retained<NSURL>> {
    Some(NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?)))
}

fn app(path: &str) -> App {
    let name = NSFileManager::defaultManager().displayNameAtPath(&NSString::from_str(path));
    let name = name.to_string();
    App { id: path.to_owned(), name: name.strip_suffix(".app").unwrap_or(&name).to_owned() }
}

pub fn suitable(target: &Target) -> Suitable {
    autoreleasepool(|_| {
        let Some(file) = url(&target.path) else { return Suitable::default() };
        let workspace = NSWorkspace::sharedWorkspace();
        let path = |url: Retained<NSURL>| Some(url.path()?.to_string());
        let default = workspace.URLForApplicationToOpenURL(&file).and_then(path);
        let has_default = default.is_some();
        let mut paths = Vec::from_iter(default);
        // Since macOS 12.
        if workspace.respondsToSelector(sel!(URLsForApplicationsToOpenURL:)) {
            let others = workspace.URLsForApplicationsToOpenURL(&file);
            for other in others.iter().filter_map(path) {
                if !paths.contains(&other) {
                    paths.push(other);
                }
            }
        }
        Suitable { apps: paths.iter().map(|p| app(p)).collect(), has_default }
    })
}

pub fn all() -> Vec<App> {
    let own = dirs::home_dir().map(|home| home.join("Applications"));
    let folders = FOLDERS.iter().map(PathBuf::from).chain(own);
    let entries = folders.filter_map(|folder| std::fs::read_dir(folder).ok()).flatten().flatten();
    let bundles = entries.map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "app"));
    autoreleasepool(|_| bundles.filter_map(|p| Some(app(p.to_str()?))).collect())
}

pub fn icon(id: &str, side: u32) -> Option<RgbaImage> {
    autoreleasepool(|_| {
        let image = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(id));
        let data = image.TIFFRepresentation()?.to_vec();
        crate::preview::decode(std::io::Cursor::new(data), side)
    })
}

/// What went wrong, if anything.
fn outcome(error: *mut NSError) -> Result<(), String> {
    // SAFETY: it is either null or valid while the block runs.
    match unsafe { error.as_ref() } {
        Some(error) => Err(error.localizedDescription().to_string()),
        None => Ok(()),
    }
}

pub fn open(id: &str, paths: &[PathBuf]) -> Result<(), String> {
    let (done, result) = mpsc::channel();
    autoreleasepool(|_| {
        let app = url(Path::new(id)).ok_or("This program can't be found")?;
        let files: Vec<_> = paths.iter().filter_map(|p| url(p)).collect();
        let block = RcBlock::new(move |_: *mut NSRunningApplication, error: *mut NSError| {
            // Nobody listens any more once the time is up.
            let _ = done.send(outcome(error));
        });
        NSWorkspace::sharedWorkspace()
            .openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_retained_slice(&files),
                &app,
                &NSWorkspaceOpenConfiguration::configuration(),
                Some(&block),
            );
        Ok::<_, String>(())
    })?;
    // Slow isn't the same as failed.
    result.recv_timeout(TIME_LIMIT).unwrap_or(Ok(()))
}

pub fn set_default(id: &str, path: &Path) -> Result<(), String> {
    let (done, result) = mpsc::channel();
    autoreleasepool(|_| {
        let app = url(Path::new(id)).ok_or("This program can't be found")?;
        let file = url(path).ok_or("This file can't be found")?;
        let workspace = NSWorkspace::sharedWorkspace();
        let method =
            sel!(setDefaultApplicationAtURL:toOpenContentTypeOfFileAtURL:completionHandler:);
        if !workspace.respondsToSelector(method) {
            return Err("This needs macOS 12 or later".to_owned());
        }
        let block = RcBlock::new(move |error: *mut NSError| {
            let _ = done.send(outcome(error));
        });
        workspace.setDefaultApplicationAtURL_toOpenContentTypeOfFileAtURL_completionHandler(
            &app,
            &file,
            Some(&block),
        );
        Ok(())
    })?;
    // macOS may ask the user first.
    result.recv_timeout(TIME_LIMIT).unwrap_or(Ok(()))
}
