//! Where iOS sends sound and takes it from, and whether the app may use the microphone. iOS chooses
//! the devices itself; an app can only state preferences and show the system's output picker.

use super::{request_repaint, AudioPort, AudioRoutes, MicrophoneAccess};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::{extern_class, MainThreadMarker, MainThreadOnly};
use objc2_avf_audio::{AVAudioSession, AVAudioSessionRecordPermission};
use objc2_core_foundation::CGRect;
use objc2_foundation::NSObject;
use objc2_ui_kit::{UIApplication, UIButton, UIControlEvents, UIResponder, UIView, UIWindowScene};
use std::cell::RefCell;

// AVKit's output picker, which only comes as a view with a button. objc2-av-kit only has the macOS one.
#[link(name = "AVKit", kind = "framework")]
unsafe extern "C" {}

extern_class!(
    #[unsafe(super(UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AVRoutePickerView"]
    struct AVRoutePickerView;
);

fn session() -> Retained<AVAudioSession> {
    // SAFETY: a singleton that any thread can use
    unsafe { AVAudioSession::sharedInstance() }
}

#[allow(deprecated)] // AVAudioApplication replaces these from iOS 17, and we support 16
pub fn microphone_access() -> MicrophoneAccess {
    // SAFETY: a plain query
    match unsafe { session().recordPermission() } {
        AVAudioSessionRecordPermission::Granted => MicrophoneAccess::Allowed,
        AVAudioSessionRecordPermission::Denied => MicrophoneAccess::Denied,
        _ => MicrophoneAccess::NotAsked,
    }
}

#[allow(deprecated)] // as above
pub fn ask_for_microphone() {
    let answered = RcBlock::new(|allowed: Bool| {
        if allowed.as_bool() {
            crate::notifications::show_in_app("Microphone allowed", "Press record again to start recording.");
        }
        request_repaint();
    });
    // SAFETY: the block may be called on any thread, which the code it calls allows.
    unsafe { session().requestRecordPermission(&answered) };
}

pub fn routes() -> AudioRoutes {
    let session = session();
    // SAFETY: plain queries
    let (route, available) = unsafe { (session.currentRoute(), session.availableInputs()) };
    // SAFETY: as above
    let name = |ports: Retained<objc2_foundation::NSArray<objc2_avf_audio::AVAudioSessionPortDescription>>| {
        ports.firstObject().map(|port| unsafe { port.portName() }.to_string())
    };
    // SAFETY: as above
    let (output, input) = unsafe { (name(route.outputs()), name(route.inputs())) };
    let inputs = available
        .map(|ports| {
            ports
                .iter()
                // SAFETY: as above
                .map(|port| unsafe { AudioPort { id: port.UID().to_string(), name: port.portName().to_string() } })
                .collect()
        })
        .unwrap_or_default();
    AudioRoutes { output: output.unwrap_or_else(|| "None".to_string()), inputs, input }
}

thread_local! {
    /// The picker has to stay in a window for its list to show
    static PICKER: RefCell<Option<Retained<AVRoutePickerView>>> = const { RefCell::new(None) };
}

/// Show the system's list of outputs by pressing the picker's button for the user
pub fn choose_output() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    PICKER.with_borrow_mut(|picker| {
        if picker.is_none() {
            let window = UIApplication::sharedApplication(mtm)
                .connectedScenes()
                .iter()
                .find_map(|scene| scene.downcast::<UIWindowScene>().ok())
                .and_then(|scene| scene.keyWindow());
            let Some(window) = window else { return };
            let frame = CGRect::default();
            // SAFETY: an ordinary UIView initialiser
            let view: Retained<AVRoutePickerView> =
                unsafe { objc2::msg_send![AVRoutePickerView::alloc(mtm), initWithFrame: frame] };
            view.setAlpha(0.0);
            window.addSubview(&view);
            *picker = Some(view);
        }
        let Some(view) = picker else { return };
        match view.subviews().iter().find_map(|sub| sub.downcast::<UIButton>().ok()) {
            Some(button) => {
                eprintln!("[AUDIO] Showing the output picker");
                button.sendActionsForControlEvents(UIControlEvents::TouchUpInside);
            }
            None => eprintln!("[AUDIO] The output picker has no button"),
        }
    });
}

/// Off the main thread, since reconfiguring the session can take a while
pub fn apply_settings(bluetooth_microphones: bool, input: Option<String>) {
    daw_backend::BLUETOOTH_INPUT.store(bluetooth_microphones, std::sync::atomic::Ordering::Relaxed);
    std::thread::spawn(move || {
        if let Err(e) = daw_backend::activate_audio_session() {
            eprintln!("[AUDIO] Couldn't apply the audio settings: {e}");
            return;
        }
        let session = session();
        // SAFETY: plain queries and a setter, on a session any thread can use
        unsafe {
            let port = input.and_then(|id| {
                session.availableInputs()?.iter().find(|port| port.UID().to_string() == id)
            });
            if let Err(e) = session.setPreferredInput_error(port.as_deref()) {
                eprintln!("[AUDIO] Couldn't choose the microphone: {e}");
            }
        }
        request_repaint();
    });
}
