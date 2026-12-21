//! Photos and videos from the photo library, through the system's picker. It runs outside the app and
//! only hands over what's chosen, so it needs no permission.
//!
//! Handing over a video that's in iCloud takes minutes, and only with permission to read the library can
//! we find out about it before then. So if one is slow we ask, once, and do without if the answer is no
//! or doesn't include that video.

use super::*;
use objc2::runtime::AnyObject;
use objc2::{extern_class, ClassType};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSBundle, NSData, NSDictionary, NSError, NSItemProvider, NSNumber, NSProgress};
use objc2_photos::{
    PHAccessLevel, PHAsset, PHAssetResource, PHAssetResourceManager, PHAssetResourceRequestOptions, PHAssetResourceType,
    PHAuthorizationStatus, PHImageManager, PHImageRequestOptions, PHImageRequestOptionsDeliveryMode, PHImageResultIsDegradedKey, PHPhotoLibrary,
};
use std::io::Write;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::Expected;

// objc2-photos-ui only has the macOS picker
#[link(name = "PhotosUI", kind = "framework")]
unsafe extern "C" {}

extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "PHPickerConfiguration"]
    struct Configuration;
);
extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "PHPickerFilter"]
    struct Filter;
);
extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "PHPickerResult"]
    struct Picked;
);

/// `PHPickerConfigurationAssetRepresentationModeCurrent`: files as they are, rather than converted,
/// which takes minutes for long videos
const AS_THEY_ARE: isize = 1;

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and we don't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = (Answer, Sender<Expected>)]
    struct PhotosDelegate;

    impl PhotosDelegate {
        #[unsafe(method(picker:didFinishPicking:))]
        fn finished(&self, picker: &UIViewController, results: &NSArray<Picked>) {
            picker.dismissViewControllerAnimated_completion(true, None);
            let (answer, tell) = self.ivars().clone();
            match results.firstObject() {
                Some(picked) => {
                    // SAFETY: the properties have these types
                    let (item, asset): (Retained<NSItemProvider>, Option<Retained<NSString>>) =
                        unsafe { (msg_send![&*picked, itemProvider], msg_send![&*picked, assetIdentifier]) };
                    load(&item, asset.map(|a| a.to_string()), answer, tell);
                }
                None => finish(&answer, None),
            }
        }
    }
);

thread_local! {
    /// The picker only holds a weak reference to its delegate
    static DELEGATE: RefCell<Option<Retained<PhotosDelegate>>> = const { RefCell::new(None) };
    static TRANSFERS: RefCell<Vec<Transfer>> = const { RefCell::new(Vec::new()) };
}

/// How long a video may take before we show a placeholder for it
const SLOW: Duration = Duration::from_millis(1500);

struct Transfer {
    id: u64,
    kind: Kind,
    /// Arrived, failed or cancelled
    finished: Arc<AtomicBool>,
    started: Instant,
    /// Who wants to know about the video, until they've been told or it turns out to be impossible
    wanted: Option<Wanted>,
}

enum Kind {
    Picked(Retained<NSProgress>),
    Downloaded { request: i32, progress: Arc<AtomicU32> },
}

struct Wanted {
    asset: String,
    name: String,
    tell: Sender<Expected>,
}

fn add_transfer(id: u64, kind: Kind, finished: Arc<AtomicBool>, wanted: Option<Wanted>) {
    let started = Instant::now();
    TRANSFERS.with_borrow_mut(|transfers| transfers.push(Transfer { id, kind, finished, started, wanted }));
    keep_screen_on(true);
    crate::system::request_repaint();
}

fn new_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

pub fn transfers() -> Vec<(u64, f32)> {
    let mut describe = Vec::new();
    let progress = TRANSFERS.with_borrow_mut(|transfers| {
        let before = transfers.len();
        transfers.retain(|t| !t.finished.load(Relaxed));
        if transfers.is_empty() && before > 0 {
            keep_screen_on(false);
        }
        for transfer in transfers.iter_mut().filter(|t| t.wanted.is_some() && t.started.elapsed() > SLOW) {
            match library_access() {
                Access::Unanswered => {}
                Access::Yes => describe.extend(transfer.wanted.take().map(|wanted| (transfer.id, wanted))),
                Access::No => transfer.wanted = None,
            }
        }
        let progress = |t: &Transfer| match &t.kind {
            Kind::Picked(progress) => progress.fractionCompleted() as f32,
            Kind::Downloaded { progress, .. } => f32::from_bits(progress.load(Relaxed)),
        };
        transfers.iter().map(|t| (t.id, progress(t))).collect()
    });
    for (id, wanted) in describe {
        describe_asset(id, wanted);
    }
    progress
}

pub fn cancel_transfer(id: u64) {
    TRANSFERS.with_borrow(|transfers| {
        if let Some(transfer) = transfers.iter().find(|t| t.id == id) {
            // Photos may take a while to notice, or even finish anyway
            transfer.finished.store(true, Relaxed);
            match &transfer.kind {
                Kind::Picked(progress) => progress.cancel(),
                // SAFETY: it's an id that this manager gave us
                Kind::Downloaded { request, .. } => unsafe {
                    PHAssetResourceManager::defaultManager().cancelDataRequest(*request);
                },
            }
        }
    });
}

enum Access {
    Yes,
    No,
    Unanswered,
}

/// Whether we can read the photo library, or the part of it that the user chose. Asks if we haven't yet;
/// iOS only ever shows that question once.
fn library_access() -> Access {
    static ASKED: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain calls, and the block can be called on any thread
    unsafe {
        match PHPhotoLibrary::authorizationStatusForAccessLevel(PHAccessLevel::ReadWrite) {
            PHAuthorizationStatus::Authorized | PHAuthorizationStatus::Limited => Access::Yes,
            PHAuthorizationStatus::NotDetermined => {
                // iOS stops apps that ask without saying why
                let reason = NSString::from_str("NSPhotoLibraryUsageDescription");
                if NSBundle::mainBundle().objectForInfoDictionaryKey(&reason).is_none() {
                    eprintln!("Info.plist has no NSPhotoLibraryUsageDescription, so not asking to read the photo library");
                    return Access::No;
                }
                if !ASKED.swap(true, Relaxed) {
                    let answered = RcBlock::new(|_: PHAuthorizationStatus| crate::system::request_repaint());
                    PHPhotoLibrary::requestAuthorizationForAccessLevel_handler(PHAccessLevel::ReadWrite, &answered);
                }
                Access::Unanswered
            }
            _ => Access::No,
        }
    }
}

/// `None` if it's gone, or isn't one of those we may see
fn find_asset(identifier: &str) -> Option<Retained<PHAsset>> {
    let identifiers = NSArray::from_retained_slice(&[NSString::from_str(identifier)]);
    // SAFETY: plain calls
    unsafe { PHAsset::fetchAssetsWithLocalIdentifiers_options(&identifiers, None).firstObject() }
}

/// Tell whoever wants to know about a video that's still arriving
fn describe_asset(transfer: u64, wanted: Wanted) {
    let Some(asset) = find_asset(&wanted.asset) else { return };
    // SAFETY: plain property reads
    let (duration, width, height) = unsafe { (asset.duration(), asset.pixelWidth() as f64, asset.pixelHeight() as f64) };
    if duration <= 0.0 || width <= 0.0 || height <= 0.0 {
        return;
    }
    let wanted = RefCell::new(Some(wanted));
    let got_picture = RcBlock::new(move |picture: *mut UIImage, info: *mut NSDictionary| {
        // SAFETY: null or valid during this call
        let (picture, info) = unsafe { (picture.as_ref(), info.as_ref()) };
        // A rough picture comes first and is good enough. If there isn't one, wait for the last call.
        let more_to_come = info.is_some_and(|info| {
            // SAFETY: a constant
            let value = info.objectForKey(unsafe { PHImageResultIsDegradedKey });
            value.and_then(|v| v.downcast::<NSNumber>().ok()).is_some_and(|v| v.boolValue())
        });
        if picture.is_none() && more_to_come {
            return;
        }
        let Some(wanted) = wanted.take() else { return };
        let _ = wanted.tell.send(Expected {
            transfer,
            source: wanted.asset,
            name: wanted.name,
            duration,
            width,
            height,
            thumbnail: picture.and_then(thumbnail),
        });
        crate::system::request_repaint();
    });
    // SAFETY: these are the methods' types; objc2-photos leaves this one out on iOS. The block is
    // called on this thread.
    unsafe {
        let options = PHImageRequestOptions::new();
        options.setDeliveryMode(PHImageRequestOptionsDeliveryMode::Opportunistic);
        options.setNetworkAccessAllowed(false);
        let size = CGSize { width: 512.0, height: 512.0 };
        let _: i32 = msg_send![
            &*PHImageManager::defaultManager(),
            requestImageForAsset: &*asset,
            targetSize: size,
            contentMode: 0isize, // to fit
            options: &*options,
            resultHandler: &*got_picture,
        ];
    }
}

fn thumbnail(picture: &UIImage) -> Option<image::RgbaImage> {
    let jpeg = objc2_ui_kit::UIImageJPEGRepresentation(picture, 0.9)?;
    Some(image::load_from_memory(&jpeg.to_vec()).ok()?.into_rgba8())
}

/// Fetch a video that was picked before
pub fn download(source: &str) -> Result<(u64, PendingFile), String> {
    match library_access() {
        Access::Yes => {}
        Access::No => return Err("Lightningbeam isn't allowed to read your photo library. You can choose the video again instead.".to_owned()),
        Access::Unanswered => return Err("Try again after allowing access to your photo library, or choose the video again.".to_owned()),
    }
    let asset = find_asset(source)
        .ok_or("It isn't among the photos that Lightningbeam can see. You can choose the video again instead.")?;
    // The edited version if there is one, as the picker gives
    // SAFETY: plain calls
    let resources = unsafe { PHAssetResource::assetResourcesForAsset(&asset) };
    let of_type = |wanted| resources.iter().find(|r| unsafe { r.r#type() } == wanted);
    let resource = of_type(PHAssetResourceType::FullSizeVideo)
        .or_else(|| of_type(PHAssetResourceType::Video))
        .ok_or("Photos doesn't have a video for it.")?;

    let dir = imports_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // SAFETY: a plain property read
    let name = unsafe { resource.originalFilename() }.to_string();
    let path = unused_path(&dir, Path::new(Path::new(&name).file_name().unwrap_or("Video.mov".as_ref())));
    let output = std::fs::File::create(&path).map_err(|e| e.to_string())?;

    let (answer, file) = PendingFile::new();
    let finished = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicU32::new(0));
    let failed: Arc<Mutex<Option<String>>> = Default::default();

    let failed_writing = failed.clone();
    let received = RcBlock::new(move |data: NonNull<NSData>| {
        // SAFETY: valid during this call
        if let Err(e) = (&output).write_all(&unsafe { data.as_ref() }.to_vec()) {
            failed_writing.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e.to_string());
        }
    });
    let finished_here = finished.clone();
    let unfinished = Mutex::new(Some(crate::system::UnfinishedWork::start()));
    let done = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: null or valid during this call
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        let error = error.or_else(|| failed.lock().unwrap_or_else(|e| e.into_inner()).take());
        let cancelled = finished_here.swap(true, Relaxed);
        drop(unfinished.lock().unwrap_or_else(|e| e.into_inner()).take());
        if cancelled || error.is_some() {
            let _ = std::fs::remove_file(&path);
        }
        match error {
            _ if cancelled => finish(&answer, None),
            Some(error) => {
                crate::notifications::show_in_app("Couldn't load the video from Photos", &error);
                finish(&answer, None);
            }
            None => finish(&answer, Some(path.clone())),
        }
    });
    let progress_here = progress.clone();
    let progressed = RcBlock::new(move |done: f64| progress_here.store((done as f32).to_bits(), Relaxed));
    // SAFETY: the blocks may be called on any thread, one at a time, and what they use can be sent between
    // them. The options copy the progress block.
    let request = unsafe {
        let options = PHAssetResourceRequestOptions::new();
        options.setNetworkAccessAllowed(true);
        options.setProgressHandler(RcBlock::as_ptr(&progressed));
        PHAssetResourceManager::defaultManager()
            .requestDataForAssetResource_options_dataReceivedHandler_completionHandler(&resource, Some(&options), &received, &done)
    };
    let id = new_id();
    add_transfer(id, Kind::Downloaded { request, progress }, finished, None);
    Ok((id, file))
}

/// iOS suspends the app soon after the phone locks, and a transfer with it
fn keep_screen_on(on: bool) {
    if let Some(mtm) = MainThreadMarker::new() {
        UIApplication::sharedApplication(mtm).setIdleTimerDisabled(on);
    }
}

fn finish(answer: &Answer, path: Option<PathBuf>) {
    let _ = answer.send(path);
    crate::system::request_repaint();
}

/// Copy what was picked into the app, which may have to download it first
fn load(item: &NSItemProvider, asset: Option<String>, answer: Answer, tell: Sender<Expected>) {
    let kinds = ["public.image", "public.movie"].map(NSString::from_str);
    let Some(kind) = kinds.iter().find(|kind| item.hasItemConformingToTypeIdentifier(kind)) else {
        crate::notifications::show_in_app("Couldn't import that", "It isn't a photo or a video.");
        return finish(&answer, None);
    };
    let finished = Arc::new(AtomicBool::new(false));
    let finished_here = finished.clone();
    let started = Instant::now();
    // Cancelling can call the block twice
    let unfinished = Mutex::new(Some(crate::system::UnfinishedWork::start()));
    let loaded = RcBlock::new(move |url: *mut NSURL, error: *mut NSError| {
        if finished_here.load(Relaxed) {
            drop(unfinished.lock().unwrap_or_else(|e| e.into_inner()).take());
            return finish(&answer, None);
        }
        // SAFETY: each is null or valid during this call, and the file exists only until it returns
        let path = match unsafe { (url.as_ref(), error.as_ref()) } {
            (Some(url), _) => accept(url, &Purpose::Import).map_err(|e| e.to_string()),
            (None, Some(error)) => Err(error.localizedDescription().to_string()),
            (None, None) => Err("Photos didn't provide it.".to_owned()),
        };
        eprintln!("Photos handed over the file in {:.1?}", started.elapsed());
        finished_here.store(true, Relaxed);
        drop(unfinished.lock().unwrap_or_else(|e| e.into_inner()).take());
        if let Err(e) = &path {
            crate::notifications::show_in_app("Couldn't import from Photos", e);
        }
        finish(&answer, path.ok());
    });
    // SAFETY: the block may be called on any thread, and what it uses can be sent between them
    let progress = unsafe { item.loadFileRepresentationForTypeIdentifier_completionHandler(kind, &loaded) };
    let name = item.suggestedName().map_or_else(|| "Video".to_owned(), |name| name.to_string());
    let wanted = asset.filter(|_| *kind == kinds[1]).map(|asset| Wanted { asset, name, tell });
    add_transfer(new_id(), Kind::Picked(progress), finished, wanted);
}

pub(super) fn pick(images: bool, videos: bool, answer: Answer, tell: Sender<Expected>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    // SAFETY: these methods all have these signatures, and the delegate has the method that
    // PHPickerViewControllerDelegate requires
    let picker: Retained<UIViewController> = unsafe {
        let mut kinds: Vec<Retained<Filter>> = Vec::new();
        if images {
            kinds.push(msg_send![Filter::class(), imagesFilter]);
        }
        if videos {
            kinds.push(msg_send![Filter::class(), videosFilter]);
        }
        let kinds = NSArray::from_retained_slice(&kinds);
        let filter: Retained<Filter> = msg_send![Filter::class(), anyFilterMatchingSubfilters: &*kinds];
        // Naming the library makes the picker say which videos are chosen. That doesn't need permission,
        // but looking them up does.
        let configuration: objc2::rc::Allocated<Configuration> = msg_send![Configuration::class(), alloc];
        let configuration: Retained<Configuration> =
            msg_send![configuration, initWithPhotoLibrary: &*PHPhotoLibrary::sharedPhotoLibrary()];
        let _: () = msg_send![&*configuration, setFilter: &*filter];
        let _: () = msg_send![&*configuration, setPreferredAssetRepresentationMode: AS_THEY_ARE];

        let class = objc2::class!(PHPickerViewController);
        let picker: objc2::rc::Allocated<UIViewController> = msg_send![class, alloc];
        let picker: Retained<UIViewController> = msg_send![picker, initWithConfiguration: &*configuration];
        let delegate = PhotosDelegate::alloc(mtm).set_ivars((answer, tell));
        let delegate: Retained<PhotosDelegate> = msg_send![super(delegate), init];
        let _: () = msg_send![&*picker, setDelegate: &*delegate as &AnyObject];
        DELEGATE.with(|d| d.replace(Some(delegate)));
        picker
    };
    present(mtm, &picker);
}
