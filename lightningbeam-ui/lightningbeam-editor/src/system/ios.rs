use super::{request_repaint, AUDIO_INTERRUPTED, KEYBOARD_HEIGHT, SUSPENDED, SUSPENDING, UNFINISHED_WORK};
use block2::RcBlock;
use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
use objc2::{define_class, ClassType, MainThreadMarker, MainThreadOnly};
use objc2_avf_audio::{
    AVAudioSessionInterruptionNotification, AVAudioSessionInterruptionType, AVAudioSessionInterruptionTypeKey,
};
use objc2_core_foundation::CGRect;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNotificationName, NSNumber, NSObjectProtocol, NSOperationQueue, NSString, NSTimer, NSValue};
use objc2_ui_kit::{
    NSValueUIGeometryExtensions, UIApplication, UIApplicationDidEnterBackgroundNotification,
    UIApplicationWillResignActiveNotification, UIBackgroundTaskInvalid, UIKeyboardFrameEndUserInfoKey,
    UIKeyboardWillChangeFrameNotification, UIKeyboardWillHideNotification, UIResponder, UISceneDelegate, UIScreen, UIView,
    UIWindowScene, UIWindowSceneDelegate,
};
use std::cell::Cell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

// iOS 27 only runs apps that use scenes, which winit 0.30 doesn't (rust-windowing/winit#4723). It only
// needs a delegate to exist, and the window to be put in the scene. Once winit does this itself,
// remove this along with UIApplicationSceneManifest in Info.plist.
define_class!(
    // SAFETY: UIResponder has no subclassing requirements, and we don't implement Drop.
    #[unsafe(super(UIResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "LightningbeamSceneDelegate"] // as in Info.plist
    struct SceneDelegate;

    unsafe impl NSObjectProtocol for SceneDelegate {}
    unsafe impl UISceneDelegate for SceneDelegate {}
    unsafe impl UIWindowSceneDelegate for SceneDelegate {}
);

/// UIKit looks the class up by name, so it has to be registered before the app launches
pub fn register_scene_delegate() {
    let _ = SceneDelegate::class();
}

pub fn show_in_scene(cc: &eframe::CreationContext) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Ok(RawWindowHandle::UiKit(handle)) = cc.window_handle().map(|h| h.as_raw()) else { return };
    // SAFETY: it's the view of the window we were just given.
    let view: &UIView = unsafe { handle.ui_view.cast().as_ref() };
    let Some(window) = view.window() else { return };
    if let Some(controller) = window.rootViewController() {
        play_at_the_edges(&controller);
    }
    let scenes = UIApplication::sharedApplication(mtm).connectedScenes();
    // winit creates the window when the app becomes active, which is after its scene connects
    match scenes.iter().find_map(|scene| scene.downcast::<UIWindowScene>().ok()) {
        Some(scene) => {
            window.setWindowScene(Some(&scene));
            // The controller was set before there was a scene. Unless it's set again, the safe area stays as it
            // is now when the phone is turned, so the notch covers things.
            if let Some(controller) = window.rootViewController() {
                window.setRootViewController(None);
                window.setRootViewController(Some(&controller));
            }
            window.makeKeyAndVisible();
            start_touches_at_once(&window);
        }
        None => eprintln!("No scene to show the window in"),
    }
}

fn on(name: &NSNotificationName, handler: impl Fn(&NSNotification) + 'static) {
    let handler = RcBlock::new(move |notification: NonNull<NSNotification>| {
        // SAFETY: the notification center passes a valid notification.
        handler(unsafe { notification.as_ref() });
        request_repaint();
    });
    // SAFETY: the handler runs on the main queue, where it was made, so it needn't be Send. The
    // center keeps it for as long as the app runs, which is what we want.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(name),
            None,
            Some(&NSOperationQueue::mainQueue()),
            &handler,
        );
    }
}

fn user_info<T: objc2::DowncastTarget>(notification: &NSNotification, key: &NSString) -> Option<objc2::rc::Retained<T>> {
    notification.userInfo()?.objectForKey(key)?.downcast::<T>().ok()
}

pub fn observe() {
    // SAFETY: these statics are constants, set before the app starts.
    let (keyboard_changed, keyboard_hidden, keyboard_frame) =
        unsafe { (UIKeyboardWillChangeFrameNotification, UIKeyboardWillHideNotification, UIKeyboardFrameEndUserInfoKey) };
    on(keyboard_changed, move |notification| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(frame) = user_info::<NSValue>(notification, keyboard_frame) else { return };
        // SAFETY: this key's value is a CGRect.
        let frame: CGRect = unsafe { frame.CGRectValue() };
        #[allow(deprecated)] // we only run on the phone's own screen
        let screen = UIScreen::mainScreen(mtm).bounds();
        let covered = (screen.size.height - frame.origin.y).max(0.0);
        KEYBOARD_HEIGHT.store((covered as f32).to_bits(), Relaxed);
    });
    on(keyboard_hidden, |_| KEYBOARD_HEIGHT.store(0, Relaxed));

    // SAFETY: as above
    let (resigning, backgrounded) =
        unsafe { (UIApplicationWillResignActiveNotification, UIApplicationDidEnterBackgroundNotification) };
    on(resigning, |_| SUSPENDING.store(true, Relaxed));
    // SAFETY: as above
    on(unsafe { objc2_ui_kit::UIApplicationDidBecomeActiveNotification }, |_| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        #[allow(deprecated)] // we only ever have one window
        let windows = UIApplication::sharedApplication(mtm).windows();
        for window in windows.iter() {
            start_touches_at_once(&window);
        }
    });
    on(backgrounded, |_| {
        SUSPENDED.store(true, Relaxed);
        finish_in_background();
    });

    // SAFETY: as above
    let (interruption, interruption_type) =
        unsafe { (AVAudioSessionInterruptionNotification, AVAudioSessionInterruptionTypeKey) };
    if let (Some(interruption), Some(key)) = (interruption, interruption_type) {
        on(interruption, move |notification| {
            let kind = user_info::<NSNumber>(notification, key).map(|n| n.unsignedIntegerValue());
            if kind == Some(AVAudioSessionInterruptionType::Ended.0) {
                // Restart the stream once the session is back
                std::thread::spawn(|| match daw_backend::activate_audio_session() {
                    Ok(()) => {
                        AUDIO_INTERRUPTED.store(true, Relaxed);
                        request_repaint();
                    }
                    Err(e) => eprintln!("[AUDIO] Couldn't reactivate the audio session: {e}"),
                });
            }
        });
    }
}

/// Ask for some time to finish the autosave before iOS stops our threads, and say when it's done:
/// iOS kills apps that keep the time for too long.
fn finish_in_background() {
    const LONGEST: Duration = Duration::from_secs(20);

    let Some(mtm) = MainThreadMarker::new() else { return };
    // SAFETY: a constant
    let none = unsafe { UIBackgroundTaskInvalid };
    let task = Rc::new(Cell::new(none));
    let end = {
        let task = task.clone();
        move || {
            let task = task.replace(none);
            if task != none {
                UIApplication::sharedApplication(mtm).endBackgroundTask(task);
            }
        }
    };
    let expired = RcBlock::new(end.clone());
    task.set(UIApplication::sharedApplication(mtm).beginBackgroundTaskWithExpirationHandler(Some(&expired)));

    // Frames may no longer run now, so look for ourselves. SUSPENDING is set until a frame has started
    // the autosave, and frames run on this thread, so this can't look halfway through one.
    let started = Instant::now();
    let check = RcBlock::new(move |timer: NonNull<NSTimer>| {
        let working = SUSPENDING.load(Relaxed) || UNFINISHED_WORK.load(Relaxed) > 0;
        if !working || started.elapsed() > LONGEST {
            // SAFETY: the timer passes itself
            unsafe { timer.as_ref() }.invalidate();
            end();
        }
    });
    // SAFETY: the block runs on this thread's run loop, so it needn't be Send
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.25, true, &check) };
}

/// The Simulator's GPU reports fewer features than any iPhone since 2015, so wgpu thinks it can't do
/// indirect dispatch, which Vello needs. It can, as it's really the Mac's GPU. So say that it's an
/// "iOS GPU family 3" one, which is what wgpu looks for.
#[cfg(target_abi = "sim")]
pub fn enable_indirect_dispatch() {
    use objc2::runtime::{AnyObject, Bool, Imp, Sel};
    use objc2::sel;
    use std::sync::OnceLock;

    type SupportsFeatureSet = unsafe extern "C-unwind" fn(&AnyObject, Sel, usize) -> Bool;
    static ORIGINAL: OnceLock<SupportsFeatureSet> = OnceLock::new();
    const IOS_GPU_FAMILY_3_V1: usize = 4;

    unsafe extern "C-unwind" fn supports_feature_set(device: &AnyObject, cmd: Sel, set: usize) -> Bool {
        // SAFETY: this is the method that we replaced, called with its own arguments.
        Bool::new(set == IOS_GPU_FAMILY_3_V1 || ORIGINAL.get().is_some_and(|f| unsafe { f(device, cmd, set) }.as_bool()))
    }

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> Option<NonNull<AnyObject>>;
    }

    // SAFETY: the replacement has the same signature, and is in place before wgpu uses Metal.
    unsafe {
        let Some(device) = MTLCreateSystemDefaultDevice() else { return };
        let Some(method) = device.as_ref().class().instance_method(sel!(supportsFeatureSet:)) else { return };
        let original = method.implementation();
        let _ = ORIGINAL.set(std::mem::transmute::<Imp, SupportsFeatureSet>(original));
        method.set_implementation(std::mem::transmute::<SupportsFeatureSet, Imp>(supports_feature_set));
    }
}

/// The system's gesture recognizers on the window hold back the start of touches near the screen's
/// edges, and only let them through once the finger moves or lifts. Let them through at once, as
/// games do. iOS adds the recognizers when the window is shown, so call this again whenever the app
/// becomes active.
fn start_touches_at_once(window: &objc2_ui_kit::UIWindow) {
    for recognizer in window.gestureRecognizers().iter().flatten() {
        recognizer.setDelaysTouchesBegan(false);
    }
}

/// iOS holds back touches that start at the screen's edges until it knows they aren't a system
/// gesture, so they arrive only when the finger lifts. That's too late to play a note on the piano's
/// end keys. So stop it at the sides, but not the bottom, where it would take two swipes to go home.
///
/// winit can set this, but only when it makes the window, which eframe gives us no way to do. So
/// change what winit's view controller answers instead.
fn play_at_the_edges(controller: &objc2_ui_kit::UIViewController) {
    use objc2::runtime::{AnyObject, Imp, Sel};
    use objc2::sel;
    use objc2_ui_kit::UIRectEdge;

    unsafe extern "C-unwind" fn edges(_controller: &AnyObject, _cmd: Sel) -> UIRectEdge {
        UIRectEdge::Left | UIRectEdge::Right
    }
    type Edges = unsafe extern "C-unwind" fn(&AnyObject, Sel) -> UIRectEdge;

    let Some(method) = controller.class().instance_method(sel!(preferredScreenEdgesDeferringSystemGestures)) else {
        return;
    };
    // SAFETY: the replacement has the method's signature, and doesn't use the object.
    unsafe { method.set_implementation(std::mem::transmute::<Edges, Imp>(edges)) };
    controller.setNeedsUpdateOfScreenEdgesDeferringSystemGestures();
}

/// Whether a system screen, such as a picker, is over the app
pub fn covered(mtm: MainThreadMarker) -> bool {
    #[allow(deprecated)] // we only ever have one window
    let windows = UIApplication::sharedApplication(mtm).windows();
    windows.iter().any(|window| window.rootViewController().is_some_and(|c| c.presentedViewController().is_some()))
}

pub fn hide_keyboard(mtm: MainThreadMarker) {
    #[allow(deprecated)] // as above
    for window in UIApplication::sharedApplication(mtm).windows().iter() {
        window.endEditing(true);
    }
}

/// Which way up the app is. Its values are the same as an `AVCaptureVideoOrientation`'s.
#[allow(deprecated)] // its replacement needs iOS 26, and we support 16
pub fn orientation() -> isize {
    let Some(mtm) = objc2::MainThreadMarker::new() else { return 0 };
    objc2_ui_kit::UIApplication::sharedApplication(mtm)
        .connectedScenes()
        .iter()
        .find_map(|scene| scene.downcast::<objc2_ui_kit::UIWindowScene>().ok())
        .map_or(0, |scene| scene.interfaceOrientation().0)
}

thread_local! {
    static IMPACTS: std::cell::RefCell<Vec<(objc2_ui_kit::UIImpactFeedbackStyle, objc2::rc::Retained<objc2_ui_kit::UIImpactFeedbackGenerator>)>> = const { std::cell::RefCell::new(Vec::new()) };
    static TICKS: std::cell::OnceCell<objc2::rc::Retained<objc2_ui_kit::UISelectionFeedbackGenerator>> = const { std::cell::OnceCell::new() };
}

pub fn haptic(kind: super::Haptic) {
    use objc2_ui_kit::{UIImpactFeedbackGenerator, UIImpactFeedbackStyle, UISelectionFeedbackGenerator};
    let Some(mtm) = MainThreadMarker::new() else { return };
    let style = match kind {
        super::Haptic::Tick => {
            // Kept, as UIKit expects, rather than made for each tick
            TICKS.with(|t| t.get_or_init(|| UISelectionFeedbackGenerator::init(mtm.alloc())).selectionChanged());
            return;
        }
        super::Haptic::PickUp => UIImpactFeedbackStyle::Medium,
        super::Haptic::Limit => UIImpactFeedbackStyle::Light,
    };
    IMPACTS.with(|impacts| {
        let mut impacts = impacts.borrow_mut();
        if !impacts.iter().any(|(s, _)| *s == style) {
            // The newer way needs a view, and this is fine for a whole-window app
            #[allow(deprecated)]
            impacts.push((style, UIImpactFeedbackGenerator::initWithStyle(mtm.alloc(), style)));
        }
        if let Some((_, generator)) = impacts.iter().find(|(s, _)| *s == style) {
            generator.impactOccurred();
        }
    });
}
