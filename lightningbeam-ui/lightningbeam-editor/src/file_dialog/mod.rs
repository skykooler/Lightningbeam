//! File pickers, for every platform.
//!
//! Desktop pickers block until the user answers; phones' don't. So showing one returns a
//! [`PendingFile`], which has the answer at once on desktops and some frames later elsewhere.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
use ios as platform;

#[cfg(target_os = "android")]
#[path = "android.rs"]
mod platform;

#[cfg(sailfish)]
#[path = "sailfish.rs"]
mod platform;

#[cfg(not(phone))]
#[path = "desktop.rs"]
mod platform;

#[cfg(phone)]
mod sandbox;
#[cfg(not(phone))]
use platform as sandbox;

/// For phones whose system has no such prompts
#[cfg(all(phone, not(target_os = "ios")))]
mod prompts;

/// Whether the app can only write to its own folders. Then users name files rather than choose where
/// they go, and imported media has to be stored in the project.
pub const SANDBOXED: bool = cfg!(phone);

/// Where the user finds what's saved, if they can't choose that
pub const FOLDER: &str = if cfg!(target_os = "ios") {
    "Files › On My iPhone › Lightningbeam"
} else if cfg!(sailfish) {
    "Documents › Lightningbeam"
} else {
    "Files › Lightningbeam"
};

/// What to call one of [`transfers`]
pub const TRANSFER: &str = if cfg!(target_os = "ios") { "Importing from Photos" } else { "Copying" };

/// The answer to a picker, once there is one
pub struct PendingFile {
    answer: mpsc::Receiver<Option<PathBuf>>,
    /// Where the file will be described, if that's possible
    expected: Option<mpsc::Receiver<Expected>>,
}

/// A video that was chosen but is still arriving, such as from iCloud
pub struct Expected {
    /// Which of [`transfers`] it is
    pub transfer: u64,
    /// What [`download`] needs to fetch it again
    pub source: String,
    pub name: String,
    /// In seconds
    pub duration: f64,
    pub width: f64,
    pub height: f64,
    pub thumbnail: Option<image::RgbaImage>,
}

impl PendingFile {
    fn new() -> (mpsc::Sender<Option<PathBuf>>, Self) {
        let (tx, rx) = mpsc::channel();
        (tx, Self { answer: rx, expected: None })
    }

    /// Details of the file, once, if it's taking a while and they can be had before it arrives
    pub fn expected(&self) -> Option<Expected> {
        self.expected.as_ref()?.try_recv().ok()
    }

    /// `None` while the picker is open, then the chosen file, or `Some(None)` if it was cancelled
    pub fn poll(&self) -> Option<Option<PathBuf>> {
        match self.answer.try_recv() {
            Ok(answer) => Some(answer),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
        }
    }
}

/// Work waiting for a picker's answer. `F` is what to do with the file.
pub struct FileRequests<F>(Vec<(PendingFile, F)>);

impl<F> Default for FileRequests<F> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<F> FileRequests<F> {
    pub fn push(&mut self, file: PendingFile, then: F) {
        self.0.push((file, then));
    }

    /// Take the next chosen file and what to do with it. Cancelled requests are dropped.
    pub fn next(&mut self) -> Option<(PathBuf, F)> {
        let mut index = 0;
        while index < self.0.len() {
            match self.0[index].0.poll() {
                None => index += 1,
                Some(None) => drop(self.0.remove(index)),
                Some(Some(path)) => return Some((path, self.0.remove(index).1)),
            }
        }
        None
    }
}

#[derive(Default)]
#[cfg_attr(phone, allow(dead_code))] // phones' pickers have no title or named filters
pub struct FileDialog {
    title: Option<String>,
    filters: Vec<(String, Vec<String>)>,
    file_name: Option<String>,
    directory: Option<PathBuf>,
}

impl FileDialog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn add_filter(mut self, name: impl Into<String>, extensions: &[&str]) -> Self {
        self.filters.push((name.into(), extensions.iter().map(|e| e.to_string()).collect()));
        self
    }

    #[cfg(phone)]
    fn has_extension(&self, extension: &str) -> bool {
        self.filters.iter().any(|(_, extensions)| extensions.iter().any(|e| e == extension))
    }

    pub fn set_file_name(mut self, name: impl Into<String>) -> Self {
        self.file_name = Some(name.into());
        self
    }

    pub fn set_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    /// Choose a file to read from. Where apps are sandboxed, this is a copy of the chosen file.
    pub fn pick_file(self) -> PendingFile {
        platform::pick_file(self)
    }

    /// Choose a project to open and keep saving to
    pub fn pick_project(self) -> PendingFile {
        platform::pick_project(self)
    }

    /// Choose where to write a file. Where apps are sandboxed, this only asks for its name.
    pub fn save_file(self) -> PendingFile {
        platform::save_file(self)
    }

    /// Not available if [`SANDBOXED`]
    pub fn pick_folder(self) -> PendingFile {
        platform::pick_folder(self)
    }
}

/// Where exports go unless the user can choose for each
pub fn exports_dir() -> Option<PathBuf> {
    sandbox::exports_dir()
}

/// Where to write an export that should go to `path`: there, or where there's no save dialog to ask
/// about replacing a file, a name that isn't taken
pub fn export_path(path: PathBuf) -> PathBuf {
    sandbox::export_path(path)
}

/// A finished export is at `path`. Where apps are sandboxed, let the user put it somewhere else.
pub fn offer_export(path: &Path) {
    platform::offer_export(path);
}

/// Show our own prompts, if one is needed. Call each frame.
pub fn show_prompts(_ctx: &eframe::egui::Context) {
    #[cfg(all(phone, not(target_os = "ios")))]
    prompts::show(_ctx);
}

/// Files being copied or downloaded after they were picked: an id, and how much is done, from 0 to 1.
/// Call from the UI thread.
pub fn transfers() -> Vec<(u64, f32)> {
    platform::transfers()
}

/// Give up on one of [`transfers`]
pub fn cancel_transfer(id: u64) {
    platform::cancel_transfer(id);
}

/// Fetch a video again from its [`Expected::source`], or say why not. Also returns which of [`transfers`]
/// it is.
pub fn download(source: &str) -> Result<(u64, PendingFile), String> {
    platform::download(source)
}

/// Where recordings go until a project has its own copy, if not beside the project
pub fn recordings_dir() -> Option<PathBuf> {
    sandbox::recordings_dir()
}

/// Where apps are sandboxed, what [`FileDialog::pick_file`] copies and what's recorded goes in a folder for
/// this session from now on, as only its unsaved work needs those: projects have their own once saved. This
/// deletes the folders of all other sessions but `needed`.
pub fn start_session(id: &str, needed: &[String]) {
    sandbox::start_session(id, needed);
}

/// Delete a session's imports, once its work is saved or discarded
pub fn delete_imports(session: &str) {
    sandbox::delete_imports(session);
}

/// How much space a session's imports take, in bytes
pub fn imports_size(session: &str) -> u64 {
    sandbox::imports_size(session)
}

/// Correct a saved path to a file that has moved along with the app's own folder
pub fn relocate(path: PathBuf) -> PathBuf {
    sandbox::relocate(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_wait_for_an_answer_and_drop_cancelled_ones() {
        let mut requests = FileRequests::default();
        let (waiting, file) = PendingFile::new();
        requests.push(file, "waiting");
        let (cancelled, file) = PendingFile::new();
        requests.push(file, "cancelled");
        let (chosen, file) = PendingFile::new();
        requests.push(file, "chosen");

        assert!(requests.next().is_none());
        cancelled.send(None).unwrap();
        chosen.send(Some("a.beam".into())).unwrap();
        assert_eq!(requests.next(), Some(("a.beam".into(), "chosen")));
        assert!(requests.next().is_none());
        waiting.send(Some("b.beam".into())).unwrap();
        assert_eq!(requests.next(), Some(("b.beam".into(), "waiting")));
        assert!(requests.next().is_none());
    }
}
