//! Cameras on Android. `CameraFeed.java` runs them; this turns their pictures into ones we can use.

use super::live::{run, RawFrame};
use super::yuv::{to_rgba, Planes};
use super::*;
use crate::android::{ask as ask_permission, with_activity, Access, Permission};
use jni::objects::{JByteBuffer, JClass, JString};
use jni::sys::{jint, jlong};
use jni::JNIEnv;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;

/// Who gets what the camera sends
struct Receiver {
    frames: mpsc::SyncSender<RawFrame>,
    errors: mpsc::Sender<Result<(), String>>,
}

static RECEIVER: Mutex<Option<Receiver>> = Mutex::new(None);
/// How far the camera's pictures have to be turned clockwise to be upright, and how far we're turning them,
/// which stays the same during a recording
static UPRIGHT: AtomicU32 = AtomicU32::new(0);
static TURN: AtomicU32 = AtomicU32::new(0);

pub fn access() -> CameraAccess {
    match crate::android::access(Permission::Camera) {
        Access::Allowed => CameraAccess::Allowed,
        Access::NotAsked => CameraAccess::NotAsked,
        Access::Denied => CameraAccess::Denied,
    }
}

pub fn ask(answered: fn()) {
    ask_permission(Permission::Camera, answered);
}

pub fn list() -> Vec<CameraDevice> {
    let cameras = with_activity(|env, activity| {
        let list = env.call_method(activity, "cameras", "()Ljava/lang/String;", &[])?.l()?;
        Ok(String::from(env.get_string(&JString::from(list))?))
    });
    let cameras = cameras.unwrap_or_else(|e| {
        eprintln!("[webcam] couldn't list the cameras: {e}");
        String::new()
    });
    // Each line has an ID and a name
    let cameras = cameras.lines().filter_map(|line| line.split_once('\t'));
    cameras.map(|(id, name)| CameraDevice { name: name.into(), format_name: "camera2".into(), path: id.into() }).collect()
}

pub(super) fn capture_thread_main(
    device: &CameraDevice,
    frame_tx: mpsc::SyncSender<CaptureFrame>,
    cmd_rx: mpsc::Receiver<CaptureCommand>,
    info_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let Some(_camera) = live::wait_for_last_camera(&cmd_rx) else { return Ok(()) };
    let receiver = || RECEIVER.lock().unwrap_or_else(|e| e.into_inner());

    let (raw_tx, raw_rx) = mpsc::sync_channel(3);
    *receiver() = Some(Receiver { frames: raw_tx, errors: info_tx.clone() });
    let opened = with_activity(|env, activity| {
        let id = env.new_string(&device.path)?;
        env.call_method(activity, "openCamera", "(Ljava/lang/String;)V", &[(&id).into()])?;
        Ok(())
    });
    if let Err(e) = opened {
        *receiver() = None;
        let _ = info_tx.send(Err(e.clone()));
        return Err(e);
    }
    run(raw_rx, frame_tx, cmd_rx, || TURN.store(UPRIGHT.load(Relaxed), Relaxed));
    *receiver() = None;
    with_activity(|env, activity| {
        env.call_method(activity, "closeCamera", "()V", &[])?;
        Ok(())
    })
}

/// `upright` is how far to turn the picture clockwise, in degrees, and `time` is in nanoseconds
#[no_mangle]
pub extern "system" fn Java_com_lightningbeam_editor_CameraFeed_frame<'a>(
    env: JNIEnv<'a>,
    _: JClass<'a>,
    y: JByteBuffer<'a>,
    u: JByteBuffer<'a>,
    v: JByteBuffer<'a>,
    y_stride: jint,
    uv_stride: jint,
    uv_step: jint,
    width: jint,
    height: jint,
    upright: jint,
    time: jlong,
) {
    UPRIGHT.store(upright as u32, Relaxed);
    let Some(frames) = RECEIVER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.frames.clone()) else {
        return;
    };
    let bytes = |buffer: &JByteBuffer| -> Option<&[u8]> {
        let (start, length) = (env.get_direct_buffer_address(buffer).ok()?, env.get_direct_buffer_capacity(buffer).ok()?);
        // SAFETY: CameraFeed.java keeps the picture until this returns
        Some(unsafe { std::slice::from_raw_parts(start, length) })
    };
    let (Some(y), Some(u), Some(v)) = (bytes(&y), bytes(&u), bytes(&v)) else { return };
    let planes = Planes {
        y,
        u,
        v,
        y_stride: y_stride as usize,
        uv_stride: (uv_stride as usize, uv_step as usize),
        width: width as usize,
        height: height as usize,
    };
    let Some((pixels, width, height)) = to_rgba(&planes, TURN.load(Relaxed)) else { return };
    let (width, height, time) = (width as u32, height as u32, time as f64 / 1e9);
    // Full if we can't keep up, so skip this one
    let _ = frames.try_send(RawFrame { pixels, format: ffmpeg::format::Pixel::RGBA, width, height, time });
}

/// The camera didn't open, or stopped
#[no_mangle]
pub extern "system" fn Java_com_lightningbeam_editor_CameraFeed_failed<'a>(
    mut env: JNIEnv<'a>,
    _: JClass<'a>,
    error: JString<'a>,
) {
    let error = env.get_string(&error).map(String::from).unwrap_or_default();
    if let Some(receiver) = &*RECEIVER.lock().unwrap_or_else(|e| e.into_inner()) {
        let _ = receiver.errors.send(Err(error));
    }
}
