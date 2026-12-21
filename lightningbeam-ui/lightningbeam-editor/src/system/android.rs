use super::{KEYBOARD_HEIGHT, SUSPENDING};
use eframe::egui;
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::OnceLock;
use winit::platform::android::activity::{AndroidApp, InsetType};

static APP: OnceLock<AndroidApp> = OnceLock::new();

pub fn set_app(app: AndroidApp) {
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
