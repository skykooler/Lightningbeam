//! Platform-native clipboard integration for custom MIME types.
//!
//! > **Temporary shim** — this module exists because arboard does not yet support
//! > custom MIME types.  Once arboard gains that capability (tracked at
//! > <https://github.com/1Password/arboard/issues/14>) this module and all
//! > platform-conditional deps (`objc2*`, `windows-sys`, `wl-clipboard-rs`,
//! > `x11-clipboard`) should be removed and replaced with a single arboard call.
//!
//! Provides [`set`] and [`get`] functions for reading and writing non-text
//! clipboard formats directly via each platform's native clipboard API.
//!
//! # Platform notes
//! - **macOS**: NSPasteboard via objc2.
//! - **iOS**: UIPasteboard via objc2. Well-known MIME types are stored under their UTIs so other
//!   apps can read them.
//! - **Android**: a content provider in `ClipboardProvider.java`, as the clipboard itself only holds text.
//! - **Windows**: `RegisterClipboardFormat` + `SetClipboardData`.
//! - **Linux/Wayland**: `wl-clipboard-rs` — creates its own Wayland connection
//!   and spawns a background thread to serve clipboard requests; no external
//!   tools required.
//! - **Linux/X11**: `x11-clipboard` — serves custom-atom requests via its
//!   background thread; only the first entry is set (X11 single-target
//!   limitation per selection).

/// Set one or more `(mime_type, data)` pairs on the platform clipboard.
///
/// Replaces whatever was on the clipboard.
///
/// On Linux/X11 only the first entry is used.
pub fn set(entries: &[(&str, &[u8])]) {
    platform_impl::set(entries);
}

/// An image on the clipboard, as PNG, converted from whatever form it was copied in. When another app
/// copied it, iOS asks the person to allow this and waits for the answer, so don't call it from the UI
/// thread.
#[cfg(target_os = "ios")]
pub fn get_image_as_png() -> Option<Vec<u8>> {
    platform_impl::get_image_as_png()
}

/// An image another app copied: its premultiplied sRGB pixels, width and height. It can take a while, as that
/// app may have to fetch it first.
#[cfg(target_os = "android")]
pub fn get_image() -> Option<(Vec<u8>, u32, u32)> {
    platform_impl::get_image()
}

/// Whether there's text on the clipboard. Unlike reading it, this doesn't make Android tell the person.
#[cfg(target_os = "android")]
pub fn has_text() -> bool {
    platform_impl::has_text()
}

/// Return the first available `(mime_type, data)` pair from the platform clipboard.
///
/// `preferred` is tried in order; the first MIME type with data wins.
/// Returns `None` when none of the requested types are present.
pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
    platform_impl::get(preferred)
}

// ─────────────────────────────────── macOS ──────────────────────────────────

#[cfg(target_os = "macos")]
mod platform_impl {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::{NSData, NSString};

    pub fn set(entries: &[(&str, &[u8])]) {
        set_on(&NSPasteboard::generalPasteboard(), entries);
    }

    fn set_on(pb: &NSPasteboard, entries: &[(&str, &[u8])]) {
        // Takes ownership: without it, setData:forType: fails once another app has copied
        pb.clearContents();
        for &(mime, data) in entries {
            let ns_type = NSString::from_str(mime);
            let ns_data = NSData::with_bytes(data);
            if !pb.setData_forType(Some(&ns_data), &ns_type) {
                eprintln!("[clipboard_platform] couldn't set {mime}");
            }
        }
    }

    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        let pb = NSPasteboard::generalPasteboard();
        for &mime in preferred {
            let ns_type = NSString::from_str(mime);
            if let Some(ns_data) = pb.dataForType(&ns_type) {
                // NSData: Deref<Target=[u8]> — auto-deref resolves to [u8]::to_vec().
                let bytes = ns_data.to_vec();
                return Some((mime.to_string(), bytes));
            }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Copying must work when the pasteboard was last written by something else.
        #[test]
        fn copying_takes_over_the_pasteboard() {
            // Not the general pasteboard, which belongs to whoever runs the tests
            let pb = NSPasteboard::pasteboardWithUniqueName();
            let (ours, text) = (NSString::from_str("application/x-test"), NSString::from_str("public.utf8-plain-text"));
            let read = |kind: &NSString| pb.dataForType(kind).map(|d| d.to_vec());
            for data in [&b"one"[..], b"two"] {
                set_on(&pb, &[("application/x-test", data)]);
                assert_eq!(read(&ours).as_deref(), Some(data));
                assert_eq!(read(&text), None, "what was there before is gone");

                pb.clearContents();
                pb.setData_forType(Some(&NSData::with_bytes(b"other app")), &text);
                assert_eq!(read(&ours), None);
            }
        }
    }
}

// ─────────────────────────────────── Windows ────────────────────────────────

#[cfg(target_os = "windows")]
mod platform_impl {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };

    static FORMAT_IDS: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();

    /// Register (or look up) the clipboard format ID for a MIME-type string.
    fn registered_format(mime: &str) -> u32 {
        let ids = FORMAT_IDS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = ids.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = guard.get(mime) {
            return id;
        }
        // RegisterClipboardFormatW requires a null-terminated UTF-16 string.
        let wide: Vec<u16> = mime.encode_utf16().chain(std::iter::once(0)).collect();
        let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
        guard.insert(mime.to_string(), id);
        id
    }

    pub fn set(entries: &[(&str, &[u8])]) {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return;
            }
            // Otherwise what another app copied stays next to our formats
            EmptyClipboard();
            for &(mime, data) in entries {
                let fmt = registered_format(mime);
                let h = GlobalAlloc(GMEM_MOVEABLE, data.len());
                if h.is_null() {
                    continue;
                }
                let ptr = GlobalLock(h);
                if ptr.is_null() {
                    // Cannot free `h` here: GlobalFree was removed from windows-sys 0.60
                    // (it still exists in Kernel32.dll, so a manual extern declaration
                    // would work if this ever becomes an issue).  The leak is bounded to
                    // one clipboard-payload-sized allocation and only occurs if GlobalLock
                    // fails on a handle we just allocated — essentially impossible in
                    // practice.
                    continue;
                }
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
                GlobalUnlock(h);
                SetClipboardData(fmt, h as HANDLE);
            }
            CloseClipboard();
        }
    }

    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let mut result = None;
            for &mime in preferred {
                let fmt = registered_format(mime);
                let h = GetClipboardData(fmt);
                if h.is_null() {
                    continue;
                }
                let ptr = GlobalLock(h as _);
                if ptr.is_null() {
                    continue;
                }
                let size = GlobalSize(h as _);
                let data = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                GlobalUnlock(h as _);
                result = Some((mime.to_string(), data));
                break;
            }
            CloseClipboard();
            result
        }
    }
}

// ─────────────────────────────────── Linux ──────────────────────────────────

#[cfg(target_os = "linux")]
mod platform_impl {
    pub fn set(entries: &[(&str, &[u8])]) {
        if std::env::var("WAYLAND_DISPLAY").is_ok() {
            set_wayland(entries);
        } else {
            set_x11(entries);
        }
    }

    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        if std::env::var("WAYLAND_DISPLAY").is_ok() {
            get_wayland(preferred)
        } else {
            get_x11(preferred)
        }
    }

    // ── Wayland ──────────────────────────────────────────────────────────────

    fn set_wayland(entries: &[(&str, &[u8])]) {
        use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

        let sources: Vec<MimeSource> = entries
            .iter()
            .map(|&(mime, data)| MimeSource {
                source: Source::Bytes(data.to_vec().into_boxed_slice()),
                mime_type: MimeType::Specific(mime.to_string()),
            })
            .collect();

        // copy_multi spawns a background thread that serves clipboard requests
        // until another client takes ownership — no blocking, no subprocess needed.
        if let Err(e) = Options::new().copy_multi(sources) {
            eprintln!("[clipboard_platform] wl-clipboard-rs set error: {e}");
        }
    }

    fn get_wayland(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        use std::io::Read;
        use wl_clipboard_rs::paste::{self, ClipboardType, Error, MimeType, Seat};

        for &mime in preferred {
            match paste::get_contents(
                ClipboardType::Regular,
                Seat::Unspecified,
                MimeType::Specific(mime),
            ) {
                Ok((mut pipe, _)) => {
                    let mut buf = Vec::new();
                    if pipe.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                        return Some((mime.to_string(), buf));
                    }
                }
                // These are non-error "not present" conditions — try the next type.
                Err(Error::ClipboardEmpty) | Err(Error::NoMimeType) => continue,
                Err(e) => {
                    eprintln!("[clipboard_platform] wl-clipboard-rs get error for {mime}: {e}");
                    continue;
                }
            }
        }
        None
    }

    // ── X11 ──────────────────────────────────────────────────────────────────

    use std::sync::Mutex;
    use std::time::Duration;

    /// Keeps the x11-clipboard instance alive so its background thread can
    /// continue serving SelectionRequest events.  Replaced on each `set_x11` call.
    static X11_CB: Mutex<Option<x11_clipboard::Clipboard>> = Mutex::new(None);

    fn set_x11(entries: &[(&str, &[u8])]) {
        // X11 clipboard can only serve one target atom per selection owner.
        // Use the first entry (the custom LB MIME type).
        let Some(&(mime, data)) = entries.first() else { return };

        let cb = match x11_clipboard::Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[clipboard_platform] x11-clipboard init error: {e}");
                return;
            }
        };

        let atom = match cb.setter.get_atom(mime) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[clipboard_platform] x11-clipboard intern atom error for {mime}: {e}");
                return;
            }
        };

        if let Err(e) = cb.store(cb.setter.atoms.clipboard, atom, data.to_vec()) {
            eprintln!("[clipboard_platform] x11-clipboard store error: {e}");
            return;
        }

        // Keep alive to serve requests; replacing drops the previous instance.
        *X11_CB.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    fn get_x11(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        let cb = match x11_clipboard::Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[clipboard_platform] x11-clipboard init error: {e}");
                return None;
            }
        };

        for &mime in preferred {
            let atom = match cb.getter.get_atom(mime) {
                Ok(a) => a,
                Err(_) => continue,
            };

            match cb.load(
                cb.getter.atoms.clipboard,
                atom,
                cb.getter.atoms.property,
                Duration::from_secs(1),
            ) {
                Ok(data) if !data.is_empty() => return Some((mime.to_string(), data)),
                _ => continue,
            }
        }
        None
    }
}

// ──────────────────────────────────── iOS ───────────────────────────────────

#[cfg(target_os = "ios")]
mod platform_impl {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
    use objc2_ui_kit::UIPasteboard;

    /// The pasteboard type for a MIME type: a UTI for the ones other apps know, the MIME type
    /// itself for our own.
    fn pasteboard_type(mime: &str) -> &str {
        match mime {
            "image/png" => "public.png",
            "image/jpeg" => "public.jpeg",
            "image/tiff" => "public.tiff",
            "image/bmp" => "com.microsoft.bmp",
            "image/svg+xml" => "public.svg-image",
            "text/plain" => "public.utf8-plain-text",
            other => other,
        }
    }

    pub fn set(entries: &[(&str, &[u8])]) {
        // One item carrying every representation, replacing what was there
        let types: Vec<Retained<NSString>> = entries.iter().map(|(m, _)| NSString::from_str(pasteboard_type(m))).collect();
        let datas: Vec<Retained<AnyObject>> = entries.iter().map(|(_, d)| Retained::into_super(Retained::into_super(NSData::with_bytes(d)))).collect();
        let item = NSDictionary::from_retained_objects(&types.iter().map(|t| &**t).collect::<Vec<_>>(), &datas);
        // SAFETY: the dictionary maps pasteboard types to NSData, which is what setItems takes
        unsafe { UIPasteboard::generalPasteboard().setItems(&NSArray::from_retained_slice(&[item])) };
    }

    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        let pasteboard = UIPasteboard::generalPasteboard();
        for &mime in preferred {
            let kind = NSString::from_str(pasteboard_type(mime));
            // Checking types first means only content we'll use is read, so iOS doesn't ask the
            // person to allow pasting from another app just because we looked
            if pasteboard.containsPasteboardTypes(&NSArray::from_retained_slice(&[kind.clone()])) {
                if let Some(data) = pasteboard.dataForPasteboardType(&kind) {
                    return Some((mime.to_string(), data.to_vec()));
                }
            }
        }
        None
    }

    /// An image another app copied, as PNG, whatever form it was copied in (such as HEIC).
    pub fn get_image_as_png() -> Option<Vec<u8>> {
        // SAFETY: a plain property read on the general pasteboard
        if !unsafe { UIPasteboard::generalPasteboard().hasImages() } {
            return None;
        }
        // SAFETY: as above
        Some(unsafe { UIPasteboard::generalPasteboard().image() }?.png_representation()?.to_vec())
    }
}

// ─────────────────────────────────── Android ────────────────────────────────

/// `ClipboardProvider.java` does the work
#[cfg(target_os = "android")]
mod platform_impl {
    use crate::android::with_activity;
    use jni::objects::{JByteArray, JIntArray, JObject};

    pub fn set(entries: &[(&str, &[u8])]) {
        let copied = with_activity(|env, activity| {
            let types = env.new_string(entries.iter().map(|(mime, _)| *mime).collect::<Vec<_>>().join(" "))?;
            let datas = env.new_object_array(entries.len() as i32, "[B", JObject::null())?;
            for (i, (_, data)) in entries.iter().enumerate() {
                env.set_object_array_element(&datas, i as i32, env.byte_array_from_slice(data)?)?;
            }
            env.call_method(activity, "copy", "(Ljava/lang/String;[[B)V", &[(&types).into(), (&datas).into()])?;
            Ok(())
        });
        if let Err(e) = copied {
            eprintln!("[clipboard_platform] couldn't copy: {e}");
        }
    }

    /// Only what this app copied, or text
    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        preferred.iter().find_map(|&mime| {
            let data = with_activity(|env, activity| {
                let mime = env.new_string(mime)?;
                let data = env.call_method(activity, "copied", "(Ljava/lang/String;)[B", &[(&mime).into()])?.l()?;
                if data.is_null() { Ok(None) } else { env.convert_byte_array(JByteArray::from(data)).map(Some) }
            });
            Some((mime.to_string(), data.ok()??))
        })
    }

    pub fn has_text() -> bool {
        with_activity(|env, activity| env.call_method(activity, "canPasteText", "()Z", &[])?.z()).unwrap_or(false)
    }

    pub fn get_image() -> Option<(Vec<u8>, u32, u32)> {
        let image = with_activity(|env, activity| {
            let size = env.new_int_array(2)?;
            let pixels = env.call_method(activity, "copiedImage", "([I)[B", &[(&size).into()])?.l()?;
            if pixels.is_null() {
                return Ok(None);
            }
            let mut sides = [0; 2];
            env.get_int_array_region(JIntArray::from(size), 0, &mut sides)?;
            Ok(Some((env.convert_byte_array(JByteArray::from(pixels))?, sides[0] as u32, sides[1] as u32)))
        });
        image.ok()?
    }
}

// ──────────────────────────── Fallback (other OS) ───────────────────────────

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux", target_os = "ios", target_os = "android")))]
mod platform_impl {
    use std::sync::Mutex;

    /// Only for this app, so that copying and pasting works inside it
    static COPIED: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());

    pub fn set(entries: &[(&str, &[u8])]) {
        let entries = entries.iter().map(|(mime, data)| (mime.to_string(), data.to_vec())).collect();
        *COPIED.lock().unwrap_or_else(|e| e.into_inner()) = entries;
    }

    pub fn get(preferred: &[&str]) -> Option<(String, Vec<u8>)> {
        let copied = COPIED.lock().unwrap_or_else(|e| e.into_inner());
        preferred.iter().find_map(|mime| copied.iter().find(|(m, _)| m == mime).cloned())
    }
}
