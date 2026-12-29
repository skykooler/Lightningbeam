//! What a phone's system tells an app: when the on-screen keyboard covers part of it, and when it's
//! about to be suspended. Desktops have neither, so there it does nothing.

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
mod ios_audio;
#[cfg(target_os = "ios")]
mod ios_web;
#[cfg(any(target_os = "android", test))]
mod text_bridge;

use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;

/// How much of the window's bottom the keyboard covers, in points (f32 bits)
static KEYBOARD_HEIGHT: AtomicU32 = AtomicU32::new(0);
static SUSPENDING: AtomicBool = AtomicBool::new(false);
static SUSPENDED: AtomicBool = AtomicBool::new(false);
static UNFINISHED_WORK: AtomicUsize = AtomicUsize::new(0);
static AUDIO_INTERRUPTED: AtomicBool = AtomicBool::new(false);
static CONTEXT: OnceLock<egui::Context> = OnceLock::new();

/// Call before starting the event loop
pub fn before_launch() {
    #[cfg(target_os = "ios")]
    ios::register_scene_delegate();
    #[cfg(all(target_os = "ios", target_abi = "sim"))]
    ios::enable_indirect_dispatch();
}

/// Show the window and start listening to the system. Call once the window exists.
pub fn init(cc: &eframe::CreationContext) {
    let _ = CONTEXT.set(cc.egui_ctx.clone());
    #[cfg(target_os = "ios")]
    {
        ios::show_in_scene(cc);
        ios::observe();
    }
    #[cfg(target_os = "android")]
    android::set_up_keyboard();
}

/// Kinds of short vibration. Phones only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Haptic {
    /// A long press picked something up
    PickUp,
    /// Something being dragged moved to the next place it snaps to
    Tick,
    /// A gesture ran into a limit, so it does nothing more
    Limit,
}

pub fn haptic(kind: Haptic) {
    #[cfg(target_os = "ios")]
    ios::haptic(kind);
    #[cfg(target_os = "android")]
    android::haptic(kind);
    let _ = kind;
}

/// Bumps once when a gesture pushes past a limit, and again only after it lets go or moves away
#[derive(Default)]
pub struct LimitBump(bool);

impl LimitBump {
    /// `pushed`: asked to go past the limit this frame. `at`: whether it's at the limit now.
    pub fn update(&mut self, ui: &eframe::egui::Ui, pushed: bool, at: bool) {
        if pushed && !self.0 {
            haptic(Haptic::Limit);
        }
        self.0 = (self.0 || pushed) && at && ui.input(|i| i.pointer.any_down() || i.any_touches());
    }
}

/// Kinds of short vibration. Phones only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Haptic {
    /// A long press picked something up
    PickUp,
    /// Something being dragged moved to the next place it snaps to
    Tick,
    /// A gesture ran into a limit, so it does nothing more
    Limit,
}

pub fn haptic(kind: Haptic) {
    #[cfg(target_os = "ios")]
    ios::haptic(kind);
    #[cfg(target_os = "android")]
    android::haptic(kind);
    let _ = kind;
}

/// Bumps once when a gesture pushes past a limit, and again only after it lets go or moves away
#[derive(Default)]
pub struct LimitBump(bool);

impl LimitBump {
    /// `pushed`: asked to go past the limit this frame. `at`: whether it's at the limit now.
    pub fn update(&mut self, ui: &eframe::egui::Ui, pushed: bool, at: bool) {
        if pushed && !self.0 {
            haptic(Haptic::Limit);
        }
        self.0 = (self.0 || pushed) && at && ui.input(|i| i.pointer.any_down() || i.any_touches());
    }
}

/// Draw a frame even if egui is idle
pub fn request_repaint() {
    if let Some(ctx) = CONTEXT.get() {
        ctx.request_repaint();
    }
}

/// The app is about to leave the screen, so unsaved work should be put somewhere safe now. True once
/// each time.
pub fn take_suspending() -> bool {
    SUSPENDING.swap(false, Relaxed)
}

/// The app is back after having been off the screen. True once each time.
pub fn take_suspended() -> bool {
    SUSPENDED.swap(false, Relaxed)
}

/// Work such as saving, which a phone should let us finish when the app leaves the screen. It's
/// finished once this is dropped.
pub struct UnfinishedWork(());

impl UnfinishedWork {
    pub fn start() -> Self {
        UNFINISHED_WORK.fetch_add(1, Relaxed);
        Self(())
    }
}

impl Drop for UnfinishedWork {
    fn drop(&mut self) {
        UNFINISHED_WORK.fetch_sub(1, Relaxed);
    }
}

/// Something such as a phone call stopped our audio, and has now finished. True once each time.
pub fn take_audio_interrupted() -> bool {
    AUDIO_INTERRUPTED.swap(false, Relaxed)
}

/// Whether websites can be signed in to inside the app. Elsewhere the person's own browser does it.
pub const SIGNS_IN_ON_THE_WEB: bool = cfg!(phone);

/// Show a website's sign-in page over the app, on any thread. Sets `closed` if the person closes it, where
/// the system says so, or if it can't be shown.
/// Only where [`SIGNS_IN_ON_THE_WEB`].
pub fn show_sign_in_page(url: &str, closed: std::sync::Arc<AtomicBool>) {
    #[cfg(target_os = "ios")]
    ios_web::show(url.to_string(), closed);
    #[cfg(target_os = "android")]
    android::show_page(url, closed);
    #[cfg(not(phone))]
    let _ = (url, closed);
}

/// Hide that page again, on any thread
pub fn hide_sign_in_page() {
    #[cfg(target_os = "ios")]
    on_main_thread(ios_web::hide);
    #[cfg(target_os = "android")]
    android::hide_page();
}

#[cfg(target_os = "ios")]
fn on_main_thread(work: impl Fn() + Send + 'static) {
    let work = block2::RcBlock::new(work);
    // SAFETY: the block is Send, and only runs once
    unsafe { objc2_foundation::NSOperationQueue::mainQueue().addOperationWithBlock(&work) };
}

/// Whether the app may record from the microphone
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(phone), allow(dead_code))] // only phones ask
pub enum MicrophoneAccess {
    Allowed,
    /// The user hasn't been asked yet
    NotAsked,
    Denied,
}

pub fn microphone_access() -> MicrophoneAccess {
    #[cfg(target_os = "ios")]
    return ios_audio::microphone_access();
    #[cfg(target_os = "android")]
    return android::microphone_access();
    #[cfg(not(phone))]
    MicrophoneAccess::Allowed
}

/// Ask the user to allow the microphone. The answer comes later; this doesn't wait for it.
pub fn ask_for_microphone() {
    #[cfg(target_os = "ios")]
    ios_audio::ask_for_microphone();
    #[cfg(target_os = "android")]
    android::ask_for_microphone();
}

/// Where the user can allow what they've refused, such as "Camera"
pub fn permission_settings(kind: &str) -> String {
    if cfg!(target_os = "android") {
        return "Settings › Apps › Lightningbeam › Permissions".to_owned();
    }
    let settings = if cfg!(target_os = "macos") { "System Settings" } else { "Settings" };
    format!("{settings} › Privacy & Security › {kind}")
}

/// Tell the user why recording didn't start, if the microphone isn't allowed, and ask if they haven't
/// been asked. True if it's allowed.
pub fn check_microphone() -> bool {
    match microphone_access() {
        MicrophoneAccess::Allowed => true,
        MicrophoneAccess::NotAsked => {
            ask_for_microphone();
            false
        }
        MicrophoneAccess::Denied => {
            let place = permission_settings("Microphone");
            crate::notifications::show_in_app(
                "Microphone access is off",
                &format!("To record, allow Lightningbeam to use the microphone in {place}."),
            );
            false
        }
    }
}

/// Turn the camera's pictures the way up the app is
pub fn match_camera_to_screen() {
    #[cfg(target_os = "ios")]
    lightningbeam_core::webcam::set_orientation(ios::orientation());
}

/// A place sound can come from
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPort {
    /// The system's ID for it, which stays the same while it's connected and usually afterwards
    pub id: String,
    pub name: String,
}

/// Where sound goes and comes from, on systems that decide it themselves rather than letting the app
/// pick a device, as phones do
pub struct AudioRoutes {
    /// What's playing the sound now
    pub output: String,
    /// The microphones that could be used
    pub inputs: Vec<AudioPort>,
    /// The microphone in use now, by name
    pub input: Option<String>,
}

/// `None` where the app picks devices itself, or not at all
pub fn audio_routes() -> Option<AudioRoutes> {
    #[cfg(target_os = "ios")]
    return Some(ios_audio::routes());
    #[cfg(not(target_os = "ios"))]
    None
}

/// Show the system's list of outputs, such as headphones and AirPlay speakers
pub fn choose_audio_output() {
    #[cfg(target_os = "ios")]
    ios_audio::choose_output();
}

/// Use the audio settings from the preferences. Call at launch, before audio starts, and when they
/// change.
pub fn apply_audio_settings(bluetooth_microphones: bool, input: Option<String>) {
    #[cfg(target_os = "ios")]
    ios_audio::apply_settings(bluetooth_microphones, input);
    #[cfg(not(target_os = "ios"))]
    let _ = (bluetooth_microphones, input);
}

/// Text on the system clipboard. On iOS, reading what another app copied asks the person to allow
/// it and waits for their answer, so use [`read_clipboard_text`] from the UI thread.
fn clipboard_text() -> Option<String> {
    #[cfg(target_os = "ios")]
    // SAFETY: a plain property read on the general pasteboard
    return unsafe { objc2_ui_kit::UIPasteboard::generalPasteboard().string() }.map(|text| text.to_string());
    #[cfg(target_os = "android")]
    return android::clipboard_text();
    #[cfg(not(phone))]
    arboard::Clipboard::new().ok()?.get_text().ok()
}

/// Reads the clipboard's text on another thread, then calls `done` and redraws. On iOS, reading
/// what another app copied waits for the person to allow it, which mustn't stop the app drawing.
pub fn read_clipboard_text(done: impl FnOnce(Option<String>) + Send + 'static) {
    std::thread::spawn(move || {
        done(clipboard_text());
        request_repaint();
    });
}

/// Whether there's text to paste, found without reading it (so iOS doesn't ask the person)
pub fn clipboard_has_text() -> bool {
    #[cfg(target_os = "ios")]
    // SAFETY: a plain property read on the general pasteboard
    return unsafe { objc2_ui_kit::UIPasteboard::generalPasteboard().hasStrings() };
    #[cfg(target_os = "android")]
    return lightningbeam_core::clipboard_platform::has_text();
    #[cfg(not(phone))]
    clipboard_text().is_some_and(|text| !text.is_empty())
}

/// Whether the on-screen keyboard covers part of the window
pub fn keyboard_open() -> bool {
    f32::from_bits(KEYBOARD_HEIGHT.load(Relaxed)) > 0.0
}

/// Hide the on-screen keyboard if there's nothing to type into. iOS can bring it back by itself, such as
/// when a picker closes that was opened from a text field. Call at the end of a frame.
pub fn hide_unwanted_keyboard(ctx: &egui::Context) {
    #[cfg(target_os = "ios")]
    if keyboard_open() && ctx.output(|o| o.ime.is_none()) {
        let Some(mtm) = objc2::MainThreadMarker::new() else { return };
        if ios::covered(mtm) {
            // It may belong to what's covering us, so look again later
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        } else {
            ios::hide_keyboard(mtm);
        }
    }
    #[cfg(target_os = "android")]
    {
        android::update_keyboard(ctx);
        android::run_commands(ctx);
    }
    #[cfg(not(phone))]
    let _ = ctx;
}

/// Hide the on-screen keyboard before showing a system screen, or it comes back afterwards
#[cfg(target_os = "ios")]
pub fn before_system_screen(mtm: objc2::MainThreadMarker) {
    ios::hide_keyboard(mtm);
}

/// Adds the on-screen keyboard to egui's safe area, so that everything moves out of its way
#[derive(Default)]
pub struct KeyboardInset {
    /// The safe area without the keyboard
    base: egui::SafeAreaInsets,
    applied: f32,
}

impl KeyboardInset {
    pub fn apply(&mut self, raw_input: &mut egui::RawInput) {
        #[cfg(target_os = "android")]
        android::read_insets(raw_input);
        self.apply_height(raw_input, f32::from_bits(KEYBOARD_HEIGHT.load(Relaxed)));
    }

    fn apply_height(&mut self, raw_input: &mut egui::RawInput, height: f32) {
        // egui only gets the safe area when it changes
        if let Some(base) = raw_input.safe_area_insets {
            self.base = base;
        } else if height == self.applied {
            return;
        }
        self.applied = height;
        let mut insets = self.base;
        // The keyboard also covers the safe area at the bottom
        insets.0.bottom = insets.0.bottom.max(height);
        raw_input.safe_area_insets = Some(insets);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insets(top: f32, bottom: f32) -> egui::SafeAreaInsets {
        egui::SafeAreaInsets(egui::epaint::MarginF32 { left: 0.0, right: 0.0, top, bottom })
    }

    #[test]
    fn keyboard_replaces_the_bottom_inset_and_restores_it() {
        let mut keyboard = KeyboardInset::default();
        let mut frame = |safe_area: Option<egui::SafeAreaInsets>, height| {
            let mut raw = egui::RawInput { safe_area_insets: safe_area, ..Default::default() };
            keyboard.apply_height(&mut raw, height);
            raw.safe_area_insets
        };
        assert_eq!(frame(Some(insets(59.0, 34.0)), 0.0), Some(insets(59.0, 34.0)));
        assert_eq!(frame(None, 0.0), None);
        assert_eq!(frame(None, 336.0), Some(insets(59.0, 336.0)));
        assert_eq!(frame(None, 336.0), None);
        // A new safe area while it's open, as when rotating
        assert_eq!(frame(Some(insets(0.0, 21.0)), 336.0), Some(insets(0.0, 336.0)));
        assert_eq!(frame(None, 0.0), Some(insets(0.0, 21.0)));
    }
}
