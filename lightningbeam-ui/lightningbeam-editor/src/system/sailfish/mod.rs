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

/// The ambience: its colours, whether its text is light on dark, and its picture for apps
#[derive(Debug, Clone, PartialEq)]
pub struct Ambience {
    pub dark: bool,
    /// Theme variables that take the ambience's colours
    pub variables: Vec<(&'static str, String)>,
    /// The blurred, darkened copy of the wallpaper that Silica apps show behind their pages
    pub app_picture: Option<std::path::PathBuf>,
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
    // Separators: the highlight colour, faint, as Silica tints its separators
    let separator = format!("{}55", &highlight[..7]);
    // Fainter text, such as placeholders: the secondary colour, fainter still
    let faint = |alpha: &str| format!("{}{alpha}", &secondary[..7]);
    let faint_line = |alpha: &str| format!("{}{alpha}", &highlight[..7]);
    let variables = vec![
        ("border-default", separator),
        // Empty panes, headers inside panes, the node graph and the asset tabs show the ambience
        // behind them; what sits on it is tinted with the highlight colour, as Silica's is
        ("piano-roll-empty-bg", "#00000000".to_owned()),
        ("bg-header", "#00000000".to_owned()),
        ("node-graph-bg", "#00000000".to_owned()),
        ("node-graph-grid", faint_line("22")),
        ("asset-tabs-bg", "#00000000".to_owned()),
        ("asset-tab-selected", faint_line("33")),
        ("control-bg", faint_line("22")),
        ("control-bg-hover", faint_line("44")),
        ("border-subtle", faint_line("33")),
        ("border-light", faint_line("33")),
        ("border-medium", faint_line("55")),
        ("border-strong", faint_line("88")),
        ("border-dark", faint_line("88")),
        ("text-tertiary", faint("99")),
        ("text-faint", faint("77")),
        ("text-disabled", faint("66")),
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
    let app_picture = dconf("/desktop/jolla/background/portrait/app_picture_filename").map(Into::into);
    Some(Ambience { dark, variables, app_picture })
}

/// The ambience's app picture made ready to stretch across the screen, darkened as Silica apps'
/// backgrounds are. It's a small JPEG whose compression blocks would show, and this GPU stretches
/// textures without smoothing, so it's shrunk to remove the blocks, then enlarged here with smooth
/// interpolation. The darkening, 0.38 of the picture in each channel, was measured from Settings
/// (within one colour step); [`BACKGROUND_PATTERN`] goes over it.
pub fn smooth_app_picture(picture: &image::RgbaImage) -> image::RgbaImage {
    const SMALL: u32 = 32;
    const SIZE: u32 = 1024;
    let small = image::imageops::resize(picture, SMALL, SMALL, image::imageops::FilterType::Triangle);
    let at = |x: i32, y: i32| small.get_pixel(x.clamp(0, SMALL as i32 - 1) as u32, y.clamp(0, SMALL as i32 - 1) as u32).0;
    image::RgbaImage::from_fn(SIZE, SIZE, |x, y| {
        let fx = (x as f32 + 0.5) * SMALL as f32 / SIZE as f32 - 0.5;
        let fy = (y as f32 + 0.5) * SMALL as f32 / SIZE as f32 - 0.5;
        let (x0, y0) = (fx.floor() as i32, fy.floor() as i32);
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let corners = [at(x0, y0), at(x0 + 1, y0), at(x0, y0 + 1), at(x0 + 1, y0 + 1)];
        let mut out = [0u8, 0, 0, 255];
        for c in 0..3 {
            let top = corners[0][c] as f32 * (1.0 - tx) + corners[1][c] as f32 * tx;
            let bottom = corners[2][c] as f32 * (1.0 - tx) + corners[3][c] as f32 * tx;
            out[c] = ((top * (1.0 - ty) + bottom * ty) * 0.38).round().clamp(0.0, 255.0) as u8;
        }
        image::Rgba(out)
    })
}

/// The fine pattern over Silica apps' backgrounds, which also hides the steps in their gradients:
/// white at these opacities (in 255ths), one tile pixel per screen pixel, read off a screenshot
/// of Settings
pub const BACKGROUND_PATTERN: [[u8; 8]; 8] = {
    const A: u8 = 24; // 9.5%
    const B: u8 = 15; // 6%
    const C: u8 = 8; // 3%
    const D: u8 = 4; // 1.5%
    [
        [0, 0, 0, 0, A, 0, 0, 0],
        [0, 0, 0, B, B, B, 0, 0],
        [0, 0, C, C, C, C, C, 0],
        [0, D, D, D, D, D, D, D],
        [A, 0, 0, 0, 0, 0, 0, 0],
        [B, B, 0, 0, 0, 0, 0, B],
        [C, C, C, 0, 0, 0, C, C],
        [D, D, D, D, 0, D, D, D],
    ]
};

static AMBIENCE: Mutex<Option<Ambience>> = Mutex::new(None);
static AMBIENCE_CHANGED: AtomicBool = AtomicBool::new(true);

/// Reads the ambience now and again whenever it changes
fn watch_ambience(ctx: &egui::Context) {
    *AMBIENCE.lock().unwrap() = read_ambience();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let Ok(mut child) = std::process::Command::new("dconf")
            .args(["watch", "/desktop/jolla/"])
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
