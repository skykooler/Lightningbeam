//! iOS's document picker, plus a name prompt for saving.
//!
//! Projects are live SQLite databases, which aren't safe to edit in place in iCloud or another
//! app's folder. So they stay in our Documents folder, which the Files app shows, and files from
//! anywhere else are copied in.

use super::{FileDialog, PendingFile};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_ui_kit::{
    UIAlertAction, UIAlertActionStyle, UIAlertController, UIAlertControllerStyle, UIApplication,
    UIDocumentPickerDelegate, UIDocumentPickerViewController, UIGraphicsImageRenderer, UIGraphicsImageRendererContext,
    UIGraphicsImageRendererFormat, UIImage, UITextField, UIViewController,
};
use objc2_uniform_type_identifiers::{UTType, UTTypeItem};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

mod photos;
pub use photos::{cancel_transfer, download, transfers};

type Answer = Sender<Option<PathBuf>>;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn documents_dir() -> PathBuf {
    home().join("Documents")
}

pub fn exports_dir() -> Option<PathBuf> {
    let dir = documents_dir().join("Exports");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// iOS can give the app's folder a new path when the app is updated
pub fn relocate(path: PathBuf) -> PathBuf {
    if path.exists() {
        return path;
    }
    let mut parts = path.components();
    match parts.by_ref().find(|part| part.as_os_str() == "Documents") {
        Some(_) => documents_dir().join(parts.as_path()),
        None => path,
    }
}

/// `dir/name`, or `dir/name 2` and so on if that's taken
fn unused_path(dir: &Path, name: &Path) -> PathBuf {
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let extension = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut path = dir.join(name);
    let mut number = 2;
    while path.exists() {
        path = dir.join(format!("{stem} {number}{extension}"));
        number += 1;
    }
    path
}

enum Purpose {
    /// Keep a copy for the project to import
    Import,
    /// Open it, copying it into Documents first if it's elsewhere
    Project,
}

struct PickerState {
    purpose: Purpose,
    answer: Answer,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and we don't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PickerState]
    struct PickerDelegate;

    unsafe impl NSObjectProtocol for PickerDelegate {}

    unsafe impl UIDocumentPickerDelegate for PickerDelegate {
        #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
        fn picked(&self, _picker: &UIDocumentPickerViewController, urls: &NSArray<NSURL>) {
            let path = urls.firstObject().and_then(|url| {
                accept(&url, &self.ivars().purpose)
                    .inspect_err(|e| crate::notifications::notify_error("Couldn't Open File", &e.to_string()))
                    .ok()
            });
            self.finish(path);
        }

        #[unsafe(method(documentPickerWasCancelled:))]
        fn cancelled(&self, _picker: &UIDocumentPickerViewController) {
            self.finish(None);
        }
    }
);

thread_local! {
    /// Pickers only hold a weak reference to their delegate. Only one can be open at a time.
    static DELEGATE: RefCell<Option<Retained<PickerDelegate>>> = const { RefCell::new(None) };
}

impl PickerDelegate {
    fn new(mtm: MainThreadMarker, purpose: Purpose, answer: Answer) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PickerState { purpose, answer });
        // SAFETY: NSObject's init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    fn finish(&self, path: Option<PathBuf>) {
        let _ = self.ivars().answer.send(path);
        crate::system::request_repaint();
    }
}

/// The path to use for a picked file, copied into the app if necessary
fn accept(url: &NSURL, purpose: &Purpose) -> std::io::Result<PathBuf> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let picked = PathBuf::from(url.path().ok_or_else(invalid)?.to_string());
    let name = PathBuf::from(picked.file_name().ok_or_else(invalid)?);

    let dir = match purpose {
        Purpose::Project => {
            let documents = documents_dir().canonicalize()?;
            if picked.canonicalize().is_ok_and(|path| path.starts_with(&documents)) {
                return Ok(picked);
            }
            documents
        }
        // The project gets its own copy when it's saved, but reads this one until then
        Purpose::Import => imports_dir(),
    };
    std::fs::create_dir_all(&dir)?;
    let copy = unused_path(&dir, &name);

    // SAFETY: balanced by the call below, if it succeeded.
    let scoped = unsafe { url.startAccessingSecurityScopedResource() };
    let result = std::fs::copy(&picked, &copy);
    if scoped {
        // SAFETY: as above
        unsafe { url.stopAccessingSecurityScopedResource() };
    }
    result?;
    match purpose {
        Purpose::Import => Ok(make_readable(copy)),
        Purpose::Project => Ok(copy),
    }
}

/// iPhones take photos in formats that we can't read but iOS can, so save those as JPEGs. Anything else
/// is left alone.
fn make_readable(path: PathBuf) -> PathBuf {
    use lightningbeam_core::file_types::get_file_type;
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if get_file_type(&extension).is_some() {
        return path;
    }
    let Some(photo) = UIImage::imageWithContentsOfFile(&NSString::from_str(&path.to_string_lossy())) else { return path };
    // Drawing it applies its rotation, which a JPEG might otherwise only have as a note
    let format = UIGraphicsImageRendererFormat::preferredFormat();
    // SAFETY: plain property reads
    let (size, scale) = unsafe { (photo.size(), photo.scale()) };
    format.setScale(scale);
    format.setOpaque(true);
    let renderer = UIGraphicsImageRenderer::initWithSize_format(UIGraphicsImageRenderer::alloc(), size, &format);
    let draw = RcBlock::new(move |_: std::ptr::NonNull<UIGraphicsImageRendererContext>| {
        photo.drawAtPoint(objc2_core_foundation::CGPoint::default());
    });
    // SAFETY: the block only draws, and is called before this returns
    let jpeg = unsafe { renderer.JPEGDataWithCompressionQuality_actions(0.95, &*draw as *const _ as *mut _) };
    let converted = unused_path(path.parent().unwrap_or(Path::new("")), &PathBuf::from(path.file_name().unwrap_or_default()).with_extension("jpg"));
    if std::fs::write(&converted, jpeg.to_vec()).is_err() {
        return path;
    }
    let _ = std::fs::remove_file(&path);
    converted
}

static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn all_imports_dir() -> PathBuf {
    home().join("Library/Application Support/lightningbeam/imports")
}

/// This session's
fn imports_dir() -> PathBuf {
    all_imports_dir().join(SESSION.get().map_or("", String::as_str))
}

pub fn recordings_dir() -> Option<PathBuf> {
    std::fs::create_dir_all(imports_dir()).ok()?;
    Some(imports_dir())
}

pub fn start_session(id: &str, needed: &[String]) {
    let _ = SESSION.set(id.to_owned());
    for entry in std::fs::read_dir(all_imports_dir()).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == id || needed.contains(&name) {
            continue;
        }
        if entry.path().is_dir() {
            delete_imports(&name);
        } else if needed.is_empty() {
            // From before sessions had folders, so any of them may need it
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub fn delete_imports(session: &str) {
    if !session.is_empty() {
        let _ = std::fs::remove_dir_all(all_imports_dir().join(session));
    }
}

pub fn imports_size(session: &str) -> u64 {
    let files = std::fs::read_dir(all_imports_dir().join(session)).into_iter().flatten().flatten();
    files.filter_map(|file| file.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()
}

fn top_view_controller(mtm: MainThreadMarker) -> Option<Retained<UIViewController>> {
    let app = UIApplication::sharedApplication(mtm);
    #[allow(deprecated)] // we only ever have one window
    let windows = app.windows();
    let mut top = windows.iter().find(|w| w.isKeyWindow()).or_else(|| windows.firstObject())?.rootViewController()?;
    while let Some(next) = top.presentedViewController() {
        top = next;
    }
    Some(top)
}

fn present(mtm: MainThreadMarker, controller: &UIViewController) {
    crate::system::before_system_screen(mtm);
    match top_view_controller(mtm) {
        Some(top) => top.presentViewController_animated_completion(controller, true, None),
        None => eprintln!("No window to show a file picker in"),
    }
}

fn content_types(options: &FileDialog) -> Retained<NSArray<UTType>> {
    // `make_readable` deals with iPhone photos
    let photos: &[&str] = if options.has_extension("jpg") { &["heic", "heif"] } else { &[] };
    let types: Vec<_> = options
        .filters
        .iter()
        .flat_map(|(_, extensions)| extensions.iter().map(String::as_str))
        .chain(photos.iter().copied())
        .filter_map(|extension| UTType::typeWithFilenameExtension(&NSString::from_str(extension)))
        .collect();
    if types.is_empty() {
        // SAFETY: a constant
        return NSArray::from_slice(&[unsafe { UTTypeItem }]);
    }
    NSArray::from_retained_slice(&types)
}

fn pick(types: &NSArray<UTType>, purpose: Purpose, answer: Answer) {
    let Some(mtm) = MainThreadMarker::new() else { return };

    let picker = UIDocumentPickerViewController::initForOpeningContentTypes_asCopy(
        UIDocumentPickerViewController::alloc(mtm),
        types,
        matches!(purpose, Purpose::Import),
    );
    if matches!(purpose, Purpose::Project) {
        let documents = NSURL::fileURLWithPath(&NSString::from_str(&documents_dir().to_string_lossy()));
        picker.setDirectoryURL(Some(&documents));
    }
    let delegate = PickerDelegate::new(mtm, purpose, answer);
    picker.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    DELEGATE.with(|d| d.replace(Some(delegate)));
    present(mtm, &picker);
}

/// Photos and videos can come from the photo library as well as Files, so ask which
pub fn pick_file(options: FileDialog) -> PendingFile {
    let (answer, mut file) = PendingFile::new();
    let Some(mtm) = MainThreadMarker::new() else { return file };
    let types = content_types(&options);
    let (images, videos) = (options.has_extension("jpg"), options.has_extension("mp4"));
    if !images && !videos {
        pick(&types, Purpose::Import, answer);
        return file;
    }

    let prompt = alert("Import From", "", mtm);
    let (expected, receiver) = std::sync::mpsc::channel();
    file.expected = Some(receiver);
    let from_photos = answer.clone();
    prompt.addAction(&action("Photos", UIAlertActionStyle::Default, mtm, move || {
        photos::pick(images, videos, from_photos.clone(), expected.clone());
    }));
    let from_files = answer.clone();
    prompt.addAction(&action("Files", UIAlertActionStyle::Default, mtm, move || {
        pick(&types, Purpose::Import, from_files.clone());
    }));
    prompt.addAction(&action("Cancel", UIAlertActionStyle::Cancel, mtm, move || {
        let _ = answer.send(None);
    }));
    present(mtm, &prompt);
    file
}

pub fn pick_project(options: FileDialog) -> PendingFile {
    let (answer, file) = PendingFile::new();
    pick(&content_types(&options), Purpose::Project, answer);
    file
}

pub fn pick_folder(_options: FileDialog) -> PendingFile {
    PendingFile::new().1
}

pub fn save_file(options: FileDialog) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let name = PathBuf::from(options.file_name.unwrap_or_else(|| "Untitled".to_owned()));
    let extension = name.extension().map(|e| e.to_string_lossy().into_owned());
    let stem = name.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    ask_name(stem, extension, "Saved in Files, under On My iPhone › Lightningbeam.", answer);
    file
}

fn action(
    title: &str,
    style: UIAlertActionStyle,
    mtm: MainThreadMarker,
    handler: impl Fn() + 'static,
) -> Retained<UIAlertAction> {
    let handler = RcBlock::new(move |_: std::ptr::NonNull<UIAlertAction>| {
        handler();
        crate::system::request_repaint();
    });
    UIAlertAction::actionWithTitle_style_handler(Some(&NSString::from_str(title)), style, Some(&handler), mtm)
}

fn alert(title: &str, message: &str, mtm: MainThreadMarker) -> Retained<UIAlertController> {
    UIAlertController::alertControllerWithTitle_message_preferredStyle(
        Some(&NSString::from_str(title)),
        Some(&NSString::from_str(message)),
        UIAlertControllerStyle::Alert,
        mtm,
    )
}

/// Ask for a file name in Documents, and again if it can't be used
fn ask_name(stem: String, extension: Option<String>, message: &str, answer: Answer) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let prompt = alert("Save As", message, mtm);
    let initial = stem.clone();
    let configure = RcBlock::new(move |field: std::ptr::NonNull<UITextField>| {
        // SAFETY: UIKit passes a valid text field.
        let field = unsafe { field.as_ref() };
        field.setText(Some(&NSString::from_str(&initial)));
    });
    prompt.addTextFieldWithConfigurationHandler(Some(&configure));

    let cancelled = answer.clone();
    prompt.addAction(&action("Cancel", UIAlertActionStyle::Cancel, mtm, move || {
        let _ = cancelled.send(None);
    }));
    let fields = prompt.textFields();
    prompt.addAction(&action("Save", UIAlertActionStyle::Default, mtm, move || {
        let text = fields.as_ref().and_then(|f| f.firstObject()).and_then(|f| f.text());
        let text = text.map(|t| t.to_string()).unwrap_or_default();
        let name = text.trim();
        if name.is_empty() || name.starts_with('.') || name.contains(['/', ':']) {
            let message = "Enter a name that doesn't start with a dot or contain a slash or colon.";
            ask_name(stem.clone(), extension.clone(), message, answer.clone());
            return;
        }
        let file_name = match &extension {
            Some(e) if !name.to_lowercase().ends_with(&format!(".{}", e.to_lowercase())) => format!("{name}.{e}"),
            _ => name.to_owned(),
        };
        let path = documents_dir().join(&file_name);
        if path.exists() {
            confirm_replace(path, name.to_owned(), extension.clone(), answer.clone());
        } else {
            let _ = answer.send(Some(path));
        }
    }));
    present(mtm, &prompt);
}

fn confirm_replace(path: PathBuf, stem: String, extension: Option<String>, answer: Answer) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let file_name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let prompt = alert(&format!("Replace “{file_name}”?"), "A file with that name already exists.", mtm);
    let again = answer.clone();
    prompt.addAction(&action("Cancel", UIAlertActionStyle::Cancel, mtm, move || {
        ask_name(stem.clone(), extension.clone(), "Choose another name.", again.clone());
    }));
    prompt.addAction(&action("Replace", UIAlertActionStyle::Destructive, mtm, move || {
        let _ = answer.send(Some(path.clone()));
    }));
    present(mtm, &prompt);
}

pub fn export_path(path: PathBuf) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => unused_path(dir, Path::new(name)),
        _ => path,
    }
}

pub fn offer_export(path: &Path) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let picker = UIDocumentPickerViewController::initForExportingURLs_asCopy(
        UIDocumentPickerViewController::alloc(mtm),
        &NSArray::from_retained_slice(&[url]),
        true,
    );
    present(mtm, &picker);
}
