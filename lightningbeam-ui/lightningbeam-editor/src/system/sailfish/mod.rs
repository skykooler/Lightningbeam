//! Sailfish OS: the on-screen keyboard (Maliit), vibration (ngfd), and the ambience's colours and
//! size settings (Silica's, in dconf).

mod maliit;

use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// Before winit and wgpu start
pub fn before_launch() {
    // SAFETY: nothing else runs yet
    unsafe {
        // Lipstick tells only one keyboard per app about focus, and smithay-clipboard binds one of its
        // own, so winit's would never learn the window has focus
        std::env::set_var("EGUI_WINIT_NO_SMITHAY_CLIPBOARD", "1");
        // libhybris's EGL picks the Wayland platform from this
        if std::env::var_os("EGL_PLATFORM").is_none() {
            std::env::set_var("EGL_PLATFORM", "wayland");
        }
    }
}

/// The GL backend through libhybris (Sailfish has no Vulkan), without debug names, which crash it
pub fn instance_descriptor() -> wgpu::InstanceDescriptor {
    wgpu::InstanceDescriptor {
        backends: wgpu::Backends::GL,
        flags: wgpu::InstanceFlags::empty(),
        ..Default::default()
    }
}

static KEYBOARD: Mutex<Option<maliit::Keyboard>> = Mutex::new(None);

pub fn init(cc: &eframe::CreationContext) {
    // Silica's size: its pixel ratio is the size of a Jolla 1 point, which looks about 1.7 times
    // smaller than an iPhone's point at the same distance
    let ratio = dconf("/desktop/sailfish/silica/theme_pixel_ratio")
        .and_then(|value| value.parse::<f32>().ok())
        .unwrap_or(1.0);
    cc.egui_ctx.set_zoom_factor(ratio * 1.7);
    *KEYBOARD.lock().unwrap() = maliit::Keyboard::connect(&cc.egui_ctx);
    watch_ambience(&cc.egui_ctx);
}

/// What the keyboard typed, and how much of the window it covers. Call before each frame.
pub fn read_typing(ctx: &egui::Context, raw_input: &mut egui::RawInput) {
    let mut keyboard = KEYBOARD.lock().unwrap();
    let Some(keyboard) = keyboard.as_mut() else { return };
    keyboard.take_events(raw_input);
    // Maliit gives the keyboard's area in screen pixels, from the top left
    let covered = keyboard.area().map_or(0.0, |area| {
        let screen = raw_input.screen_rect.map_or(f32::MAX, |rect| rect.height()) * ctx.pixels_per_point();
        (screen.min(area.bottom()) - area.top()).max(0.0) / ctx.pixels_per_point()
    });
    super::KEYBOARD_HEIGHT.store(covered.to_bits(), Relaxed);
}

/// Show or hide the keyboard to match whether a text field has focus. Call at the end of a frame.
pub fn update_keyboard(ctx: &egui::Context) {
    if let Some(keyboard) = KEYBOARD.lock().unwrap().as_mut() {
        keyboard.update(ctx);
    }
}

// --- Vibration -------------------------------------------------------------------------------------

pub fn haptic(kind: super::Haptic) {
    // The phone's own feedback events, as Silica plays them; the weak ones are hard to feel
    let event = match kind {
        super::Haptic::PickUp => "feedback_press_strong",
        super::Haptic::Tick => "feedback_press",
        super::Haptic::Limit => "feedback_alert",
    };
    std::thread::spawn(move || {
        // ngfd stops an event when its client leaves the bus, so keep one connection open
        static BUS: OnceLock<Option<zbus::blocking::Connection>> = OnceLock::new();
        let Some(bus) = BUS.get_or_init(|| zbus::blocking::Connection::system().ok()) else { return };
        let properties = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
        if let Err(err) = bus.call_method(
            Some("com.nokia.NonGraphicFeedback1.Backend"),
            "/com/nokia/NonGraphicFeedback1",
            Some("com.nokia.NonGraphicFeedback1"),
            "Play",
            &(event, properties),
        ) {
            eprintln!("⚠️  Vibration {event}: {err}");
        }
    });
}

// --- Ambience --------------------------------------------------------------------------------------

fn dconf(key: &str) -> Option<String> {
    let output = std::process::Command::new("dconf").args(["read", key]).output().ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().trim_matches('\'').to_owned();
    (!value.is_empty()).then_some(value)
}

/// Silica's "#AARRGGBB", as CSS's "#RRGGBBAA"
fn colour(key: &str) -> Option<String> {
    let hex = dconf(&format!("/desktop/jolla/theme/color/{key}"))?;
    let hex = hex.strip_prefix('#')?;
    (hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("#{}{}", &hex[2..], &hex[..2]))
}

/// The ambience: its colours and whether its text is light on dark
#[derive(Debug, Clone, PartialEq)]
pub struct Ambience {
    pub dark: bool,
    /// Theme variables that take the ambience's colours
    pub variables: Vec<(&'static str, String)>,
}

fn read_ambience() -> Option<Ambience> {
    let highlight = colour("highlight")?;
    let secondary_highlight = colour("secondaryHighlight").unwrap_or_else(|| highlight.clone());
    let primary = colour("primary")?;
    let secondary = colour("secondary").unwrap_or_else(|| primary.clone());
    // 0 is light text on a dark background
    let dark = dconf("/desktop/jolla/theme/color_scheme").is_none_or(|scheme| scheme == "0");
    // Text on the highlight colour: Silica's highlights are light on dark ambiences, dark on light ones
    let on_accent = if dark { "#000000" } else { "#ffffff" };
    let variables = vec![
        ("accent", highlight.clone()),
        ("accent-hover", highlight.clone()),
        ("accent-active", secondary_highlight.clone()),
        ("text-on-accent", on_accent.to_owned()),
        ("text-primary", primary),
        ("text-secondary", secondary),
        ("tool-selected-border", highlight),
        ("piano-white-key-pressed", secondary_highlight.clone()),
        ("piano-black-key-pressed", secondary_highlight),
    ];
    Some(Ambience { dark, variables })
}

static AMBIENCE: Mutex<Option<Ambience>> = Mutex::new(None);
static AMBIENCE_CHANGED: AtomicBool = AtomicBool::new(true);

/// Reads the ambience now and again whenever it changes
fn watch_ambience(ctx: &egui::Context) {
    *AMBIENCE.lock().unwrap() = read_ambience();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let Ok(mut child) = std::process::Command::new("dconf")
            .args(["watch", "/desktop/jolla/theme/"])
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        let Some(stdout) = child.stdout.take() else { return };
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            // A change is a key line, then its value and a blank line
            if line.starts_with('/') {
                // Several keys change together; let them all arrive
                std::thread::sleep(std::time::Duration::from_millis(100));
                *AMBIENCE.lock().unwrap() = read_ambience();
                AMBIENCE_CHANGED.store(true, Relaxed);
                ctx.request_repaint();
            }
        }
    });
}

/// The ambience, if it changed since the last call
pub fn take_ambience() -> Option<Ambience> {
    AMBIENCE_CHANGED.swap(false, Relaxed).then(|| AMBIENCE.lock().unwrap().clone()).flatten()
}
