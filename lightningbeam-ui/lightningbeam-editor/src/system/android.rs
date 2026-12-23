use super::text_bridge::{difference, replace_selection, Field};
use super::{MicrophoneAccess, KEYBOARD_HEIGHT, SUSPENDED, SUSPENDING, UNFINISHED_WORK};
use eframe::egui;
use lightningbeam_core::android::{with_activity, Access, Permission};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use winit::platform::android::activity::{AndroidApp, InsetType};

static APP: OnceLock<AndroidApp> = OnceLock::new();

pub fn set_app(app: AndroidApp) {
    // SAFETY: both are valid until the app ends
    unsafe { lightningbeam_core::android::set_activity(app.vm_as_ptr(), app.activity_as_ptr()) };
    let _ = APP.set(app);
}

pub fn app() -> &'static AndroidApp {
    APP.get().expect("android_main sets it")
}

/// Android has no home folder, so use the app's own, and unpack the factory presets there, as they're only
/// in the app's package and the rest of the app needs them as files. Call before anything looks for files.
pub fn prepare_files() {
    let Some(home) = app().internal_data_path() else { return };
    // Nothing else runs yet that could be reading these
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", home.join("tmp"));
    let _ = std::fs::create_dir_all(home.join("tmp"));
    // Files that were being copied from other apps when we were last closed
    for entry in std::fs::read_dir(home.join("tmp")).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with("incoming-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if let Err(e) = unpack_presets(&home.join("presets")) {
        eprintln!("❌ Couldn't unpack the factory presets: {e}");
    }
}

fn asset(path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let path = std::ffi::CString::new(path)?;
    let mut asset = app().asset_manager().open(&path).ok_or(std::io::ErrorKind::NotFound)?;
    let mut data = Vec::new();
    asset.read_to_end(&mut data)?;
    Ok(data)
}

/// `presets.txt` lists the files, as apps can't list the folders in their package. Its first line identifies
/// this set of them.
fn unpack_presets(dir: &Path) -> std::io::Result<()> {
    let list = String::from_utf8_lossy(&asset("presets.txt")?).into_owned();
    let done = dir.join("unpacked.txt");
    if std::fs::read_to_string(&done).is_ok_and(|unpacked| unpacked == list) {
        return Ok(());
    }
    let started = std::time::Instant::now();
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    for file in list.lines().skip(1) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
        std::fs::write(path, asset(&format!("presets/{file}"))?)?;
    }
    // Last, so that it starts again if this was interrupted
    std::fs::write(done, list)?;
    println!("📦 Unpacked the factory presets in {:.1}s", started.elapsed().as_secs_f32());
    Ok(())
}

/// Tell egui what covers the edges of the screen, and note the keyboard's height and whether we're about to
/// leave the screen
pub fn read_insets(raw_input: &mut egui::RawInput) {
    thread_local! {
        static LAST: Cell<(Option<egui::SafeAreaInsets>, bool)> = const { Cell::new((None, true)) };
    }
    let scale = raw_input.viewport().native_pixels_per_point.unwrap_or(1.0);
    let mut edges = egui::epaint::MarginF32::ZERO;
    for kind in [InsetType::SystemBars, InsetType::DisplayCutout] {
        let Some(inset) = app().window_insets(kind) else { continue };
        edges.left = edges.left.max(inset.left as f32 / scale);
        edges.right = edges.right.max(inset.right as f32 / scale);
        edges.top = edges.top.max(inset.top as f32 / scale);
        edges.bottom = edges.bottom.max(inset.bottom as f32 / scale);
    }
    let keyboard = app().window_insets(InsetType::Ime).map_or(0.0, |inset| inset.bottom as f32 / scale);
    KEYBOARD_HEIGHT.store(keyboard.to_bits(), Relaxed);

    let insets = egui::SafeAreaInsets(edges);
    let (last_insets, was_focused) = LAST.get();
    if last_insets != Some(insets) {
        raw_input.safe_area_insets = Some(insets);
    }
    if was_focused && !raw_input.focused {
        SUSPENDING.store(true, Relaxed);
    }
    LAST.set((Some(insets), raw_input.focused));
}

thread_local! {
    static TYPING: RefCell<Typing> = RefCell::default();
}

#[derive(Default)]
struct Typing {
    /// The egui field being typed in
    id: Option<egui::Id>,
    /// What's in it, as far as both sides know
    field: Field,
    /// What Android last said
    heard: Field,
    /// What we've told Android since. It says each of these back some time later.
    told: VecDeque<Field>,
}

/// Choose what kind of keyboard to use. Call before one opens, as changing this moves its cursor.
pub fn set_up_keyboard() {
    use winit::platform::android::activity::input::{ImeOptions, InputType, TextInputAction};
    app().set_ime_editor_info(
        // With an enter key, which works for fields with one line too
        InputType::TYPE_CLASS_TEXT | InputType::TYPE_TEXT_FLAG_MULTI_LINE,
        TextInputAction::None,
        // Without a copy of the field over the whole screen when it's sideways
        ImeOptions::IME_FLAG_NO_FULLSCREEN | ImeOptions::IMG_FLAG_NO_EXTRACT_UI,
    );
}

/// winit doesn't notice typing, so MainActivity.java tells us
#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_typed(_env: jni::JNIEnv, _: jni::objects::JClass) {
    super::request_repaint();
}

/// Android counts in UTF-16
fn utf16_length(text: &str, chars: usize) -> usize {
    text.chars().take(chars).map(char::len_utf16).sum()
}

fn chars_before(text: &str, utf16: usize) -> usize {
    let mut seen = 0;
    text.chars()
        .take_while(|c| {
            seen += c.len_utf16();
            seen <= utf16
        })
        .count()
}

/// Give egui what was typed on the on-screen keyboard. Call at the start of a frame.
pub fn read_typing(ctx: &egui::Context, raw_input: &mut egui::RawInput) {
    TYPING.with_borrow_mut(|typing| {
        let state = app().text_input_state();
        let (a, b) = (state.selection.start.min(state.selection.end), state.selection.start.max(state.selection.end));
        let now = Field { selection: chars_before(&state.text, a)..chars_before(&state.text, b), text: state.text };
        if now == typing.heard {
            return;
        }
        typing.heard = now.clone();
        if let Some(index) = typing.told.iter().position(|told| *told == now) {
            typing.told.drain(..=index);
            return;
        }
        let Some(id) = typing.id.filter(|id| now != typing.field && ctx.memory(|m| m.has_focus(*id))) else { return };
        let Some(mut edit) = egui::TextEdit::load_state(ctx, id) else { return };
        let mut select = now.selection.clone();
        if now.text != typing.field.text {
            let (replaced, text) = difference(&typing.field.text, &now);
            select = replaced;
            raw_input.events.extend(replace_selection(&text));
        }
        let cursor = egui::text::CCursor::new;
        edit.cursor.set_char_range(Some(egui::text::CCursorRange::two(cursor(select.start), cursor(select.end))));
        edit.store(ctx, id);
        typing.field = now;
    });
}

/// egui doesn't always say when a field gets the focus, but the field's undo history starts with its text
fn text_when_focused(ctx: &egui::Context, id: egui::Id) -> Option<String> {
    let mut edit = egui::TextEdit::load_state(ctx, id)?;
    let mut history = edit.undoer();
    if history.is_in_flux() {
        // The newest text can't be read from it, but can from a new one
        edit.clear_undoer();
        edit.store(ctx, id);
        return None;
    }
    let nothing = (egui::text::CCursorRange::default(), "\0".to_owned());
    history.undo(&nothing).map(|(_, text)| text.clone())
}

/// Tell the on-screen keyboard about the field in use, if it isn't as the keyboard left it, and open it when
/// a field is tapped. Call at the end of a frame.
pub fn update_keyboard(ctx: &egui::Context) {
    use winit::platform::android::activity::input::{TextInputState, TextSpan};
    let Some(id) = ctx.memory(|m| m.focused()).filter(|_| ctx.output(|o| o.ime.is_some())) else {
        TYPING.with_borrow_mut(|typing| typing.id = None);
        return;
    };
    let is_new = TYPING.with_borrow(|typing| typing.id != Some(id));
    TYPING.with_borrow_mut(|typing| {
        let text = ctx.output(|o| {
            let fields = o.events.iter().rev().map(|e| e.widget_info()).filter(|i| i.typ == egui::WidgetType::TextEdit);
            fields.filter_map(|i| i.current_text_value.clone()).next()
        });
        let text = match text {
            Some(text) => text,
            None if is_new => match text_when_focused(ctx, id) {
                Some(text) => text,
                None => return ctx.request_repaint(), // it's known next frame
            },
            None => typing.field.text.clone(),
        };
        let range = egui::TextEdit::load_state(ctx, id).and_then(|s| s.cursor.char_range());
        let selection = range.map_or(typing.field.selection.clone(), |r| r.as_sorted_char_range());
        let field = Field { text, selection };
        if is_new || field != typing.field {
            let span = TextSpan {
                start: utf16_length(&field.text, field.selection.start),
                end: utf16_length(&field.text, field.selection.end),
            };
            typing.told.push_back(field.clone());
            if typing.told.len() > 16 {
                typing.told.pop_front();
            }
            app().set_text_input_state(TextInputState { text: field.text.clone(), selection: span, compose_region: None });
        }
        typing.id = Some(id);
        typing.field = field;
    });
    // winit only asks once per field, though it can be closed since, and in a way that's ignored when the
    // screen is sideways
    if !super::keyboard_open() && (is_new || ctx.input(|i| i.pointer.any_click())) {
        app().show_soft_input(false);
    }
}

pub fn microphone_access() -> MicrophoneAccess {
    match lightningbeam_core::android::access(Permission::Microphone) {
        Access::Allowed => MicrophoneAccess::Allowed,
        Access::NotAsked => MicrophoneAccess::NotAsked,
        Access::Denied => MicrophoneAccess::Denied,
    }
}

pub fn ask_for_microphone() {
    lightningbeam_core::android::ask(Permission::Microphone, super::request_repaint);
}

const TEXT: &str = "text/plain";

pub fn clipboard_text() -> Option<String> {
    let (_, text) = lightningbeam_core::clipboard_platform::get(&[TEXT])?;
    String::from_utf8(text).ok()
}

/// egui has a clipboard of its own on Android, and can't open links. Do both here instead. Call at the end of
/// a frame.
pub fn run_commands(ctx: &egui::Context) {
    ctx.output_mut(|o| {
        o.commands.retain(|command| {
            match command {
                egui::OutputCommand::CopyText(text) => {
                    lightningbeam_core::clipboard_platform::set(&[(TEXT, text.as_bytes())]);
                }
                egui::OutputCommand::OpenUrl(link) => open_link(&link.url),
                _ => return true,
            }
            false
        })
    });
}

fn open_link(url: &str) {
    let opened = with_activity(|env, activity| {
        let url = env.new_string(url)?;
        env.call_method(activity, "openLink", "(Ljava/lang/String;)V", &[(&url).into()])?;
        Ok(())
    });
    if let Err(e) = opened {
        eprintln!("Couldn't open {url}: {e}");
    }
}

/// Set if the page can't be shown. We don't know when the person closes it, so there's a Cancel button too.
static PAGE_CLOSED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Show a website over the app, in the person's own browser so that they're signed in to what they usually are
pub fn show_page(url: &str, closed: Arc<AtomicBool>) {
    *PAGE_CLOSED.lock().unwrap_or_else(|e| e.into_inner()) = Some(closed.clone());
    let shown = with_activity(|env, activity| {
        let url = env.new_string(url)?;
        env.call_method(activity, "showPage", "(Ljava/lang/String;)V", &[(&url).into()])?;
        Ok(())
    });
    if let Err(e) = shown {
        eprintln!("Couldn't show the page: {e}");
        closed.store(true, Relaxed);
    }
}

pub fn hide_page() {
    let hidden = with_activity(|env, activity| {
        env.call_method(activity, "hidePage", "()V", &[])?;
        Ok(())
    });
    if let Err(e) = hidden {
        eprintln!("Couldn't hide the page: {e}");
    }
}

#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_pageFailed(_env: jni::JNIEnv, _: jni::objects::JClass) {
    if let Some(closed) = PAGE_CLOSED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        closed.store(true, Relaxed);
    }
    super::request_repaint();
}

struct Sound {
    controller: Arc<Mutex<daw_backend::EngineController>>,
    output: Arc<daw_backend::OutputStream>,
}

static SOUND: OnceLock<Sound> = OnceLock::new();
static MICROPHONE: Mutex<Option<cpal::Stream>> = Mutex::new(None);

/// The open microphone stream. It lives here rather than in the app, so it can be closed when we leave the
/// screen: Android keeps showing that it's in use otherwise
pub fn microphone() -> std::sync::MutexGuard<'static, Option<cpal::Stream>> {
    MICROPHONE.lock().unwrap_or_else(|e| e.into_inner())
}
static ON_SCREEN: Mutex<bool> = Mutex::new(true);

fn on_screen() -> std::sync::MutexGuard<'static, bool> {
    ON_SCREEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Android lets apps play on after they've left the screen, though we can't be controlled there. So stop
/// playing and recording then.
pub fn stop_sound_off_screen(
    controller: Arc<Mutex<daw_backend::EngineController>>,
    output: Arc<daw_backend::OutputStream>,
) {
    let _ = SOUND.set(Sound { controller, output });
}

fn leave_screen(sound: &Sound) {
    {
        let mut controller = sound.controller.lock().unwrap_or_else(|e| e.into_inner());
        controller.stop_recording();
        controller.pause();
    }
    microphone().take();
    SUSPENDED.store(true, Relaxed);
    // Saving needs the audio engine, which only works while there's an output
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if *on_screen() || UNFINISHED_WORK.load(Relaxed) == 0 {
            return;
        }
    }
}

#[no_mangle]
extern "system" fn Java_com_lightningbeam_editor_MainActivity_onScreen(
    _env: jni::JNIEnv,
    _: jni::objects::JClass,
    shown: jni::sys::jboolean,
) {
    let shown = shown != 0;
    let was_shown = std::mem::replace(&mut *on_screen(), shown);
    let Some(sound) = SOUND.get().filter(|_| was_shown != shown) else { return };
    // Not on Android's UI thread, as this can wait for others
    std::thread::spawn(move || {
        if !shown {
            leave_screen(sound);
        }
        // Held until it's done, so that leaving and coming back quickly ends up right
        let now = on_screen();
        let changed = match (shown, *now) {
            (true, true) => sound.output.resume(),
            (false, false) => sound.output.pause(),
            _ => Ok(()),
        };
        if let Err(e) = changed {
            eprintln!("Couldn't pause or resume the sound: {e}");
        }
    });
}

pub fn haptic(kind: super::Haptic) {
    // As MainActivity.haptic numbers them
    let kind = match kind {
        super::Haptic::PickUp => 0,
        super::Haptic::Tick => 1,
        super::Haptic::Limit => 2,
    };
    if let Err(e) = with_activity(|env, activity| {
        env.call_method(activity, "haptic", "(I)V", &[kind.into()])?;
        Ok(())
    }) {
        eprintln!("Couldn't vibrate: {e}");
    }
}
