//! On-screen keyboard on Sailfish OS through Maliit, which Qt apps reach over D-Bus.
//!
//! Maliit's server listens on a peer-to-peer D-Bus socket whose address it publishes on the session
//! bus. An app calls the server's `com.meego.inputmethod.uiserver1` methods to say which field has
//! focus and to show or hide the keyboard, and serves `com.meego.inputmethod.inputcontext1` for the
//! keyboard to send typed text and keys back.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use eframe::egui;
use zbus::zvariant::{OwnedValue, Value};

const SERVER_PATH: &str = "/com/meego/inputmethod/uiserver1";
const SERVER_INTERFACE: &str = "com.meego.inputmethod.uiserver1";
const CONTEXT_PATH: &str = "/com/meego/inputmethod/inputcontext";

// Qt key codes Maliit sends in keyEvent
const QT_KEY_TAB: i32 = 0x0100_0001;
const QT_KEY_BACKSPACE: i32 = 0x0100_0003;
const QT_KEY_RETURN: i32 = 0x0100_0004;
const QT_KEY_ENTER: i32 = 0x0100_0005;
const QT_KEY_DELETE: i32 = 0x0100_0007;
const QT_KEY_LEFT: i32 = 0x0100_0012;
const QT_KEY_UP: i32 = 0x0100_0013;
const QT_KEY_RIGHT: i32 = 0x0100_0014;
const QT_KEY_DOWN: i32 = 0x0100_0015;
const QEVENT_KEY_PRESS: i32 = 6;

#[derive(Default)]
struct Shared {
    events: Vec<egui::Event>,
    /// The keyboard's area in screen pixels, or `None` while it's hidden.
    area: Option<egui::Rect>,
    hidden_by_keyboard: bool,
}

struct InputContext {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
}

impl InputContext {
    fn push(&self, event: egui::Event) {
        self.shared.lock().unwrap().events.push(event);
        self.ctx.request_repaint();
    }
}

fn qt_key(key: i32) -> Option<egui::Key> {
    Some(match key {
        QT_KEY_TAB => egui::Key::Tab,
        QT_KEY_BACKSPACE => egui::Key::Backspace,
        QT_KEY_RETURN | QT_KEY_ENTER => egui::Key::Enter,
        QT_KEY_DELETE => egui::Key::Delete,
        QT_KEY_LEFT => egui::Key::ArrowLeft,
        QT_KEY_UP => egui::Key::ArrowUp,
        QT_KEY_RIGHT => egui::Key::ArrowRight,
        QT_KEY_DOWN => egui::Key::ArrowDown,
        _ => return None,
    })
}

type PluginSettings = Vec<(
    String,
    String,
    String,
    i32,
    Vec<(String, String, i32, bool, OwnedValue, HashMap<String, OwnedValue>)>,
)>;

#[zbus::interface(name = "com.meego.inputmethod.inputcontext1")]
impl InputContext {
    #[zbus(name = "activationLostEvent")]
    fn activation_lost_event(&self) {}

    #[zbus(name = "imInitiatedHide")]
    fn im_initiated_hide(&self) {
        let mut shared = self.shared.lock().unwrap();
        shared.hidden_by_keyboard = true;
        shared.area = None;
        self.ctx.request_repaint();
    }

    #[zbus(name = "commitString")]
    fn commit_string(&self, text: String, replace_start: i32, replace_length: i32, cursor: i32) {
        // The replaced range is relative to the cursor: delete it with Backspace and Delete
        if replace_length > 0 {
            let before = (-replace_start).clamp(0, replace_length);
            let after = replace_length - before;
            // Commit an empty preedit first, so the keys act on committed text
            self.push(egui::Event::Ime(egui::ImeEvent::Commit(String::new())));
            for (key, count) in [(egui::Key::Backspace, before), (egui::Key::Delete, after)] {
                for _ in 0..count {
                    for pressed in [true, false] {
                        self.push(egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                }
            }
        }
        // egui inserts a commit only where composing started, so start it here if needed
        self.push(egui::Event::Ime(egui::ImeEvent::Enabled));
        self.push(egui::Event::Ime(egui::ImeEvent::Commit(text)));
    }

    #[zbus(name = "updatePreedit")]
    fn update_preedit(
        &self,
        text: String,
        _formats: Vec<(i32, i32, i32)>,
        _replace_start: i32,
        _replace_length: i32,
        _cursor: i32,
    ) {
        // egui drops Backspace and arrow keys while composing, so compose only while there's a
        // highlighted word: the keyboard edits that itself and sends it again
        if text.is_empty() {
            self.push(egui::Event::Ime(egui::ImeEvent::Preedit(text)));
            self.push(egui::Event::Ime(egui::ImeEvent::Disabled));
        } else {
            self.push(egui::Event::Ime(egui::ImeEvent::Enabled));
            self.push(egui::Event::Ime(egui::ImeEvent::Preedit(text)));
        }
    }

    #[zbus(name = "keyEvent")]
    #[allow(clippy::too_many_arguments)]
    fn key_event(
        &self,
        kind: i32,
        key: i32,
        _modifiers: i32,
        text: String,
        _auto_repeat: bool,
        _count: i32,
        _request_type: u8,
    ) {
        let pressed = kind == QEVENT_KEY_PRESS;
        if let Some(key) = qt_key(key) {
            self.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        } else if pressed && !text.is_empty() {
            self.push(egui::Event::Text(text));
        }
    }

    #[zbus(name = "updateInputMethodArea")]
    fn update_input_method_area(&self, x: i32, y: i32, width: i32, height: i32) {
        let area = (width > 0 && height > 0).then(|| {
            egui::Rect::from_min_size(
                egui::pos2(x as f32, y as f32),
                egui::vec2(width as f32, height as f32),
            )
        });
        self.shared.lock().unwrap().area = area;
        self.ctx.request_repaint();
    }

    #[zbus(name = "setGlobalCorrectionEnabled")]
    fn set_global_correction_enabled(&self, _enabled: bool) {}

    #[zbus(name = "preeditRectangle", out_args("valid", "x", "y", "width", "height"))]
    fn preedit_rectangle(&self) -> (bool, i32, i32, i32, i32) {
        (false, 0, 0, 0, 0)
    }

    #[zbus(name = "setRedirectKeys")]
    fn set_redirect_keys(&self, _enabled: bool) {}

    #[zbus(name = "setDetectableAutoRepeat")]
    fn set_detectable_auto_repeat(&self, _enabled: bool) {}

    #[zbus(name = "setSelection")]
    fn set_selection(&self, _start: i32, _length: i32) {}

    #[zbus(name = "selection", out_args("valid", "selection"))]
    fn selection(&self) -> (bool, String) {
        (false, String::new())
    }

    #[zbus(name = "setLanguage")]
    fn set_language(&self, _language: String) {}

    #[zbus(name = "notifyExtendedAttributeChanged")]
    fn notify_extended_attribute_changed(
        &self,
        _id: i32,
        _target: String,
        _target_item: String,
        _attribute: String,
        _value: OwnedValue,
    ) {
    }

    #[zbus(name = "pluginSettingsLoaded")]
    fn plugin_settings_loaded(&self, _settings: PluginSettings) {}
}

enum Request {
    Focus(bool),
}

/// The connection to Maliit, serving it from a thread of its own.
pub struct Keyboard {
    shared: Arc<Mutex<Shared>>,
    requests: mpsc::Sender<Request>,
    focused: bool,
    /// When a text field last wanted the keyboard
    last_wanted: Option<std::time::Instant>,
}

/// How long the keyboard stays after its text field goes, in case it's back
const HIDE_AFTER: std::time::Duration = std::time::Duration::from_millis(250);

fn server_address() -> Option<String> {
    let session = zbus::blocking::Connection::session().ok();
    let published = session.and_then(|session| {
        let reply = session
            .call_method(
                Some("org.maliit.server"),
                "/org/maliit/server/address",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.maliit.Server.Address", "address"),
            )
            .ok()?;
        let value: OwnedValue = reply.body().deserialize().ok()?;
        String::try_from(value).ok()
    });
    published.or_else(|| {
        let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
        Some(format!("unix:path={runtime}/maliit-server/dbus-socket"))
    })
}

impl Keyboard {
    pub fn connect(ctx: &egui::Context) -> Option<Self> {
        let address = server_address()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let context = InputContext {
            shared: shared.clone(),
            ctx: ctx.clone(),
        };
        let connection = zbus::blocking::connection::Builder::address(address.as_str())
            .and_then(|builder| builder.p2p().serve_at(CONTEXT_PATH, context))
            .and_then(|builder| builder.build())
            .inspect_err(|err| eprintln!("⚠️  Can't connect to Maliit at {address}: {err}"))
            .ok()?;
        println!("⌨️  Connected to Maliit at {address}");

        let (requests, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("maliit".into())
            .spawn(move || {
                let call = |method: &str, body: &dyn erased::Body| {
                    if let Err(err) = body.call(&connection, method) {
                        eprintln!("⚠️  Maliit {method}: {err}");
                    }
                };
                // Qt's input context registers one attribute extension, which "toolbarId" names
                call("registerAttributeExtension", &(0i32, ""));
                for request in receiver {
                    match request {
                        Request::Focus(true) => {
                            call("activateContext", &());
                            call("appOrientationChanged", &(0i32,));
                            call("updateWidgetInformation", &(widget_information(true), true));
                            call("showInputMethod", &());
                        },
                        Request::Focus(false) => {
                            call("updateWidgetInformation", &(widget_information(false), true));
                            call("hideInputMethod", &());
                        },
                    }
                }
            })
            .ok()?;

        Some(Self {
            shared,
            requests,
            focused: false,
            last_wanted: None,
        })
    }

    /// Show or hide the keyboard to match whether a text field has focus. Call at the end of a frame.
    pub fn update(&mut self, ctx: &egui::Context) {
        // As on the other phones, only a focused text field drawn this frame wants it, not any focused
        // widget
        let wants = ctx.memory(|m| m.focused().is_some()) && ctx.output(|o| o.ime.is_some());
        let now = std::time::Instant::now();
        if wants {
            self.last_wanted = Some(now);
        }
        // A field can be missing for a frame or two while the layout makes room for the keyboard, so
        // only hide it once nothing has wanted it for a moment
        let hide = !wants && self.last_wanted.is_none_or(|at| now - at > HIDE_AFTER);
        if wants && !self.focused || hide && self.focused {
            self.focused = wants;
            self.shared.lock().unwrap().hidden_by_keyboard = false;
            let _ = self.requests.send(Request::Focus(wants));
        } else if !wants && self.focused {
            ctx.request_repaint_after(HIDE_AFTER);
        }
    }

    /// Move what the keyboard typed into the frame's input.
    pub fn take_events(&mut self, raw_input: &mut egui::RawInput) {
        let mut shared = self.shared.lock().unwrap();
        raw_input.events.append(&mut shared.events);
    }

    /// The keyboard's area in screen pixels, while it's showing.
    pub fn area(&self) -> Option<egui::Rect> {
        self.shared.lock().unwrap().area
    }
}

fn widget_information(focus: bool) -> HashMap<&'static str, Value<'static>> {
    let mut info = HashMap::new();
    info.insert("focusState", Value::from(focus));
    if focus {
        info.insert("contentType", Value::from(0i32)); // free text
        info.insert("autocapitalizationEnabled", Value::from(true));
        info.insert("hiddenText", Value::from(false));
        info.insert("predictionEnabled", Value::from(true));
        info.insert("enterKeyType", Value::from(0i32));
        info.insert("hasSelection", Value::from(false));
        info.insert("toolbarId", Value::from(0i32));
    }
    info
}

/// Method bodies of different types, sent from the Maliit thread.
mod erased {
    pub trait Body {
        fn call(&self, connection: &zbus::blocking::Connection, method: &str) -> zbus::Result<()>;
    }

    impl<T: serde::Serialize + zbus::zvariant::DynamicType> Body for T {
        fn call(&self, connection: &zbus::blocking::Connection, method: &str) -> zbus::Result<()> {
            connection
                .call_method(
                    None::<&str>,
                    super::SERVER_PATH,
                    Some(super::SERVER_INTERFACE),
                    method,
                    self,
                )
                .map(|_| ())
        }
    }
}
