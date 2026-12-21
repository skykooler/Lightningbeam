//! Files on Android. `MainActivity` shows the system's screens and copies files; this keeps track of what
//! they're for. Projects stay in our own folder, which `ProjectsProvider` shows in the Files app.

use super::sandbox::{imports_dir, unused_path};
use super::{prompts, FileDialog, PendingFile};
use crate::system::android::app;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong};
use jni::{JNIEnv, JavaVM};
use lightningbeam_core::file_types::{get_file_type, FileType};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `system::android::prepare_files` sets it to the app's folder
fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Where projects are kept, also in ProjectsProvider.java
pub fn documents_dir() -> PathBuf {
    home().join("Documents")
}

/// For what the user doesn't need to see
pub fn data_dir() -> PathBuf {
    home().join(".local/share/lightningbeam")
}

#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    /// Keep a copy for the project to import
    Import,
    /// Open it, copying it into Documents first if it's elsewhere
    Project,
    /// Put a copy of an export somewhere else
    SaveCopy,
}

struct Request {
    id: i32,
    purpose: Purpose,
    /// Nobody is waiting for a copy
    answer: Option<Sender<Option<PathBuf>>>,
    /// When copying started, and how much is done
    copying: Option<(Instant, f32)>,
    cancelled: bool,
}

static REQUESTS: Mutex<Vec<Request>> = Mutex::new(Vec::new());

fn requests() -> MutexGuard<'static, Vec<Request>> {
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn add_request(purpose: Purpose, answer: Option<Sender<Option<PathBuf>>>) -> i32 {
    static NEXT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    // Android only takes 16 bits
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0xffff + 1;
    requests().push(Request { id, purpose, answer, copying: None, cancelled: false });
    id
}

/// Call something on our `MainActivity`
fn with_activity(work: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<()>) -> Result<(), String> {
    // SAFETY: both stay valid while the app runs
    let (vm, activity) =
        unsafe { (JavaVM::from_raw(app().vm_as_ptr().cast()), JObject::from_raw(app().activity_as_ptr().cast())) };
    let vm = vm.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    work(&mut env, &activity).map_err(|e| {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        e.to_string()
    })
}

fn failed(error: &str) {
    crate::notifications::notify_error("Couldn't Open File", error);
}

/// MIME types, or everything if there's an extension that Android doesn't know the type of
fn types(options: &FileDialog) -> String {
    let mut types: Vec<&str> = Vec::new();
    for extension in options.filters.iter().flat_map(|(_, extensions)| extensions) {
        let these: &[&str] = match get_file_type(extension) {
            Some(FileType::Image | FileType::Vector) => &["image/*"],
            Some(FileType::Audio | FileType::Midi) => &["audio/*", "application/ogg"],
            Some(FileType::Video) => &["video/*"],
            None if extension.starts_with("aif") => &["audio/*"],
            None => return "*/*".to_owned(),
        };
        types.extend(these);
    }
    types.sort();
    types.dedup();
    if types.is_empty() { "*/*".to_owned() } else { types.join(" ") }
}

fn pick(options: FileDialog, purpose: Purpose) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let id = add_request(purpose, Some(answer));
    let shown = with_activity(|env, activity| {
        let types = env.new_string(types(&options))?;
        let own_folder = JValue::Bool((purpose == Purpose::Project) as u8);
        env.call_method(activity, "openFile", "(ILjava/lang/String;Z)V", &[id.into(), (&types).into(), own_folder])?;
        Ok(())
    });
    if let Err(e) = shown {
        requests().retain(|r| r.id != id);
        failed(&e);
    }
    file
}

pub fn pick_file(options: FileDialog) -> PendingFile {
    pick(options, Purpose::Import)
}

pub fn pick_project(options: FileDialog) -> PendingFile {
    pick(options, Purpose::Project)
}

pub fn pick_folder(_options: FileDialog) -> PendingFile {
    PendingFile::new().1
}

pub fn save_file(options: FileDialog) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let name = PathBuf::from(options.file_name.unwrap_or_else(|| "Untitled".to_owned()));
    let extension = name.extension().map(|e| e.to_string_lossy().into_owned());
    let _ = std::fs::create_dir_all(documents_dir());
    prompts::ask_name(name.file_stem().unwrap_or_default().to_string_lossy().into_owned(), extension, answer);
    file
}

pub fn offer_export(path: &Path) {
    prompts::offer_export(path.to_owned());
}

/// Send a file in our Documents folder to another app
pub fn share(path: &Path) {
    let shown = with_activity(|env, activity| {
        let path = env.new_string(path.to_string_lossy())?;
        env.call_method(activity, "share", "(Ljava/lang/String;)V", &[(&path).into()])?;
        Ok(())
    });
    if let Err(e) = shown {
        crate::notifications::notify_error("Couldn't Share", &e);
    }
}

/// Let the user put a copy of a file somewhere else
pub fn save_copy(path: &Path) {
    let id = add_request(Purpose::SaveCopy, None);
    let shown = with_activity(|env, activity| {
        let path = env.new_string(path.to_string_lossy())?;
        env.call_method(activity, "saveCopy", "(ILjava/lang/String;)V", &[id.into(), (&path).into()])?;
        Ok(())
    });
    if let Err(e) = shown {
        requests().retain(|r| r.id != id);
        crate::notifications::notify_error("Couldn't Save Copy", &e);
    }
}

/// Only what takes long enough to need showing
pub fn transfers() -> Vec<(u64, f32)> {
    let requests = requests();
    let copying = requests.iter().filter(|r| !r.cancelled).filter_map(|r| Some((r.id, r.copying?)));
    copying.filter(|(_, (since, _))| since.elapsed() > Duration::from_millis(400)).map(|(id, (_, done))| (id as u64, done)).collect()
}

pub fn cancel_transfer(id: u64) {
    if let Some(request) = requests().iter_mut().find(|r| r.id as u64 == id) {
        request.cancelled = true;
        if let Some(answer) = request.answer.take() {
            let _ = answer.send(None);
        }
    }
}

pub fn download(_source: &str) -> Result<(u64, PendingFile), String> {
    Err("It's in the photo library of the phone it was imported on.".to_owned())
}

// What MainActivity.java calls, mostly from other threads

fn string(env: &mut JNIEnv, text: &JString) -> Option<String> {
    if text.is_null() {
        return None;
    }
    Some(env.get_string(text).ok()?.into())
}

#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_destination<'a>(
    mut env: JNIEnv<'a>,
    _: JClass<'a>,
    id: jint,
    name: JString<'a>,
) -> JString<'a> {
    let name = string(&mut env, &name).unwrap_or_default();
    let purpose = requests().iter().find(|r| r.id == id && !r.cancelled).map(|r| r.purpose);
    let dir = match purpose {
        // The project gets its own copy when it's saved, but reads this one until then
        Some(Purpose::Import) => imports_dir(),
        Some(Purpose::Project) => documents_dir(),
        Some(Purpose::SaveCopy) | None => return JString::default(),
    };
    let _ = std::fs::create_dir_all(&dir);
    // Another app chose the name, so take no folders from it
    let name = Path::new(&name).file_name().map_or(PathBuf::from("Untitled"), PathBuf::from);
    env.new_string(unused_path(&dir, &name).to_string_lossy()).unwrap_or_default()
}

#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_progress(
    _env: JNIEnv,
    _: JClass,
    id: jint,
    done: jlong,
    total: jlong,
) -> jboolean {
    let mut wanted = false;
    if let Some(request) = requests().iter_mut().find(|r| r.id == id) {
        let since = request.copying.map_or_else(Instant::now, |(since, _)| since);
        let done = if total > 0 { (done as f32 / total as f32).min(1.0) } else { 0.0 };
        request.copying = Some((since, done));
        wanted = !request.cancelled;
    }
    crate::system::request_repaint();
    wanted as jboolean
}

#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_finished<'a>(
    mut env: JNIEnv<'a>,
    _: JClass<'a>,
    id: jint,
    path: JString<'a>,
    error: JString<'a>,
) {
    let (path, error) = (string(&mut env, &path).map(PathBuf::from), string(&mut env, &error));
    let request = {
        let mut requests = requests();
        requests.iter().position(|r| r.id == id).map(|index| requests.remove(index))
    };
    let Some(request) = request else { return };
    if !request.cancelled {
        match (request.purpose, &error, &path) {
            (Purpose::SaveCopy, Some(e), _) => crate::notifications::notify_error("Couldn't Save Copy", e),
            (Purpose::SaveCopy, None, Some(_)) => crate::notifications::show_in_app("Copy saved", ""),
            (_, Some(e), _) => failed(e),
            _ => {}
        }
    }
    if let Some(answer) = request.answer {
        let _ = answer.send(path);
    }
    crate::system::request_repaint();
}
