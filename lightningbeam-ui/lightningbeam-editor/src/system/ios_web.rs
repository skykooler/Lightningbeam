//! Signing in to a website without leaving the app, in a sheet that shares Safari's sign-ins.

use super::on_main_thread;
use block2::{DynBlock, RcBlock};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, extern_class, extern_methods, extern_protocol, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{NSError, NSObject, NSString, NSURL};
use objc2_ui_kit::{UIApplication, UIWindow, UIWindowScene};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

// objc2-authentication-services leaves out the method that gives the sheet its window on iOS
#[link(name = "AuthenticationServices", kind = "framework")]
unsafe extern "C" {}

extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "ASWebAuthenticationSession"]
    struct WebSession;
);

impl WebSession {
    extern_methods!(
        #[unsafe(method(initWithURL:callbackURLScheme:completionHandler:))]
        #[unsafe(method_family = init)]
        unsafe fn init(
            this: Allocated<Self>,
            url: &NSURL,
            scheme: Option<&NSString>,
            finished: &DynBlock<dyn Fn(*mut NSURL, *mut NSError)>,
        ) -> Retained<Self>;

        // The session doesn't keep this alive
        #[unsafe(method(setPresentationContextProvider:))]
        #[unsafe(method_family = none)]
        unsafe fn set_window_provider(&self, provider: Option<&ProtocolObject<dyn WindowProvider>>);

        #[unsafe(method(start))]
        #[unsafe(method_family = none)]
        unsafe fn start(&self) -> bool;

        #[unsafe(method(cancel))]
        #[unsafe(method_family = none)]
        unsafe fn cancel(&self);
    );
}

extern_protocol!(
    #[name = "ASWebAuthenticationPresentationContextProviding"]
    unsafe trait WindowProvider: NSObjectProtocol + MainThreadOnly {
        #[unsafe(method(presentationAnchorForWebAuthenticationSession:))]
        #[unsafe(method_family = none)]
        unsafe fn window_for(&self, session: &WebSession) -> Retained<UIWindow>;
    }
);

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and we don't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LightningbeamWindowProvider"]
    #[ivars = Retained<UIWindow>]
    struct AppWindow;

    unsafe impl NSObjectProtocol for AppWindow {}
    unsafe impl WindowProvider for AppWindow {
        #[unsafe(method_id(presentationAnchorForWebAuthenticationSession:))]
        fn window_for(&self, _session: &WebSession) -> Retained<UIWindow> {
            self.ivars().clone()
        }
    }
);

thread_local! {
    /// The sheet that's showing. Both have to be kept while it is.
    static SHOWING: RefCell<Option<(Retained<WebSession>, Retained<AppWindow>)>> = const { RefCell::new(None) };
}

/// Show `url` in a sheet, and set `closed` if the person closes it or it can't be shown.
pub fn show(url: String, closed: Arc<AtomicBool>) {
    on_main_thread(move || {
        hide();
        if !start(&url, closed.clone()) {
            eprintln!("Couldn't show the sign-in page");
            closed.store(true, Relaxed);
        }
    });
}

fn start(url: &str, closed: Arc<AtomicBool>) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else { return false };
    let window = UIApplication::sharedApplication(mtm)
        .connectedScenes()
        .iter()
        .find_map(|scene| scene.downcast::<UIWindowScene>().ok())
        .and_then(|scene| scene.keyWindow());
    let Some(window) = window else { return false };

    // Our own server gets the result, and then hides the sheet. So this only runs if that didn't happen.
    let finished = RcBlock::new(move |_: *mut NSURL, _: *mut NSError| closed.store(true, Relaxed));
    let provider = AppWindow::alloc(mtm).set_ivars(window);
    // SAFETY: an ordinary NSObject initialiser
    let provider: Retained<AppWindow> = unsafe { objc2::msg_send![super(provider), init] };
    // SAFETY: called on the main thread, and SHOWING keeps the provider for as long as the session
    unsafe {
        let session = WebSession::init(WebSession::alloc(), &url, None, &finished);
        session.set_window_provider(Some(ProtocolObject::from_ref(&*provider)));
        let started = session.start();
        SHOWING.set(Some((session, provider)));
        started
    }
}

/// Hide the sheet if it's showing. Call on the main thread.
pub fn hide() {
    if let Some((session, _provider)) = SHOWING.take() {
        // SAFETY: called on the main thread, as it was started there
        unsafe { session.cancel() };
    }
}
