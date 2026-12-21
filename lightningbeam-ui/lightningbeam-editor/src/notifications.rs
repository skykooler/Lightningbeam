//! Desktop notifications for export completion

#[cfg(not(target_os = "ios"))]
use notify_rust::Notification;
#[cfg(target_os = "ios")]
use log_only::Notification;
use std::path::Path;
use std::sync::Mutex;

/// A message for the app to show itself, on phones, where the system won't while the app is open
pub struct InAppMessage {
    pub title: String,
    pub body: String,
}

static IN_APP: Mutex<Vec<InAppMessage>> = Mutex::new(Vec::new());

/// Show a message inside the app. Any thread can call this.
pub fn show_in_app(title: &str, body: &str) {
    IN_APP.lock().unwrap_or_else(|e| e.into_inner()).push(InAppMessage { title: title.to_owned(), body: body.to_owned() });
    crate::system::request_repaint();
}

/// Show a message in the app on phones, and as a notification elsewhere
pub fn show(title: &'static str, body: &str) {
    if cfg!(target_os = "ios") {
        show_in_app(title, body);
    } else {
        notify_error(title, body);
    }
}

/// The messages to show since the last call
pub fn take_in_app() -> Vec<InAppMessage> {
    std::mem::take(&mut *IN_APP.lock().unwrap_or_else(|e| e.into_inner()))
}

// `notify_rust`'s `Notification::show()` is a SYNCHRONOUS D-Bus call. When no
// notification daemon is running it can block for the service-activation timeout
// (~25s) before failing, so these are fire-and-forget on a detached thread — the
// UI must never wait on them (e.g. they're triggered from the export-complete
// handler on the UI thread).

/// Show a desktop notification for a successful export (fire-and-forget).
pub fn notify_export_complete(output_path: &Path) {
    let filename = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();

    std::thread::spawn(move || {
        if let Err(e) = Notification::new()
            .summary("Export Complete")
            .body(&format!("Successfully exported: {}", filename))
            .icon("dialog-information")  // Standard icon name (freedesktop.org)
            .timeout(5000)  // 5 seconds
            .show()
        {
            eprintln!("⚠️  Could not send desktop notification: {}", e);
        }
    });
}

/// Show a desktop notification that a copy of the project was saved (fire-and-forget).
pub fn notify_copy_saved(path: &Path) {
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown").to_string();
    std::thread::spawn(move || {
        if let Err(e) = Notification::new()
            .summary("Copy Saved")
            .body(&format!("Saved a copy without TONE3000 models: {}", filename))
            .icon("dialog-information")
            .timeout(5000)
            .show()
        {
            eprintln!("⚠️  Could not send desktop notification: {}", e);
        }
    });
}

/// Show a desktop notification for an export error (fire-and-forget).
pub fn notify_export_error(error_message: &str) {
    notify_error("Export Failed", error_message);
}

/// Show a desktop error notification with a custom title (fire-and-forget).
pub fn notify_error(title: &'static str, error_message: &str) {
    // Truncate very long error messages (on a char boundary).
    let truncated = if error_message.chars().count() > 100 {
        let prefix: String = error_message.chars().take(97).collect();
        format!("{}...", prefix)
    } else {
        error_message.to_string()
    };

    std::thread::spawn(move || {
        if let Err(e) = Notification::new()
            .summary(title)
            .body(&truncated)
            .icon("dialog-error")  // Standard error icon
            .timeout(10000)  // 10 seconds for errors (longer to read)
            .show()
        {
            eprintln!("⚠️  Could not send desktop notification: {}", e);
        }
    });
}

/// Shows the message in the app instead, with the parts of `notify_rust`'s interface used above. iOS
/// doesn't show an app's notifications while it's open anyway, unless it asks to.
#[cfg(target_os = "ios")]
mod log_only {
    #[derive(Default)]
    pub struct Notification {
        summary: String,
        body: String,
    }

    impl Notification {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn summary(&mut self, summary: &str) -> &mut Self {
            self.summary = summary.to_owned();
            self
        }
        pub fn body(&mut self, body: &str) -> &mut Self {
            self.body = body.to_owned();
            self
        }
        pub fn icon(&mut self, _icon: &str) -> &mut Self {
            self
        }
        pub fn timeout(&mut self, _milliseconds: i32) -> &mut Self {
            self
        }
        pub fn show(&self) -> Result<(), std::convert::Infallible> {
            eprintln!("{}: {}", self.summary, self.body);
            super::show_in_app(&self.summary, &self.body);
            Ok(())
        }
    }
}
