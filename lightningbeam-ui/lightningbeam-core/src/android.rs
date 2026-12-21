//! Calling the methods of `MainActivity.java`, and asking for permission to use the microphone and camera.

use jni::objects::{JClass, JObject, JValue};
use jni::sys::{jboolean, jint};
use jni::{JNIEnv, JavaVM};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

struct Activity {
    vm: JavaVM,
    object: *mut c_void,
}

// SAFETY: it's a global reference, which any thread can use
unsafe impl Send for Activity {}
unsafe impl Sync for Activity {}

static ACTIVITY: OnceLock<Activity> = OnceLock::new();

/// # Safety
/// `vm` must be the `JavaVM`, and `activity` a global reference to our `MainActivity`, for as long as the
/// app runs.
pub unsafe fn set_activity(vm: *mut c_void, activity: *mut c_void) {
    if let Ok(vm) = JavaVM::from_raw(vm.cast()) {
        let _ = ACTIVITY.set(Activity { vm, object: activity });
    }
}

/// Call something on our `MainActivity`, from any thread
pub fn with_activity<T>(work: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<T>) -> Result<T, String> {
    let activity = ACTIVITY.get().ok_or("The app isn't ready.")?;
    let mut env = activity.vm.attach_current_thread().map_err(|e| e.to_string())?;
    // SAFETY: see `set_activity`
    let object = unsafe { JObject::from_raw(activity.object.cast()) };
    // The frame frees what Java returned, which otherwise lasts as long as the thread does
    let result = env.with_local_frame(16, |env| work(env, &object));
    result.map_err(|e: jni::errors::Error| {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        e.to_string()
    })
}

/// Something the person has to allow. The numbers are also in MainActivity.java.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Microphone = 0,
    Camera = 1,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Allowed,
    /// The person hasn't been asked since the app started
    NotAsked,
    Denied,
}

/// Which permissions were refused since the app started, as bits. Android doesn't tell apart those that were
/// refused for good and those that were never asked for, but asking for the former again does no harm.
static REFUSED: AtomicU8 = AtomicU8::new(0);
/// What to call when the question that's on the screen is answered. Android only asks one at a time.
static ASKING: Mutex<Option<fn()>> = Mutex::new(None);

pub fn access(permission: Permission) -> Access {
    let allowed = with_activity(|env, activity| {
        env.call_method(activity, "allowed", "(I)Z", &[JValue::Int(permission as i32)])?.z()
    });
    match allowed {
        Ok(true) => Access::Allowed,
        _ if REFUSED.load(Relaxed) & (1 << permission as u8) != 0 => Access::Denied,
        _ => Access::NotAsked,
    }
}

/// Ask the person, unless something is being asked already. Calls `answered` on another thread once they have.
pub fn ask(permission: Permission, answered: fn()) {
    {
        let mut asking = ASKING.lock().unwrap_or_else(|e| e.into_inner());
        if asking.is_some() {
            return;
        }
        *asking = Some(answered);
    }
    let asked = with_activity(|env, activity| {
        env.call_method(activity, "ask", "(I)V", &[JValue::Int(permission as i32)])?;
        Ok(())
    });
    if let Err(e) = asked {
        eprintln!("Couldn't ask for permission: {e}");
        finish_asking(permission as i32, true);
    }
}

fn finish_asking(permission: i32, refused: bool) {
    if refused {
        REFUSED.fetch_or(1 << permission, Relaxed);
    }
    let answered = ASKING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(answered) = answered {
        answered();
    }
}

/// `refused` is false if they allowed it, and if the question went away without an answer
#[no_mangle]
pub extern "system" fn Java_com_lightningbeam_editor_MainActivity_answered(
    _env: JNIEnv,
    _: JClass,
    permission: jint,
    refused: jboolean,
) {
    finish_asking(permission, refused != 0);
}
