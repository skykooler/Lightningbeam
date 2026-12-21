//! Cameras on macOS and iOS, through AVFoundation.

use super::*;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_av_foundation::*;
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::*;
use objc2_foundation::{NSDictionary, NSNumber, NSString};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// How long a camera may take to send its first picture
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Which way up the app is, as an `AVCaptureVideoOrientation`, or 0 to leave pictures as they are
static ORIENTATION: AtomicIsize = AtomicIsize::new(0);

#[cfg(target_os = "ios")]
pub fn set_orientation(orientation: isize) {
    ORIENTATION.store(orientation, Relaxed);
}

fn video() -> &'static AVMediaType {
    // SAFETY: a constant
    unsafe { AVMediaTypeVideo }.expect("AVMediaTypeVideo")
}

pub fn access() -> CameraAccess {
    // SAFETY: a plain query
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video()) } {
        AVAuthorizationStatus::Authorized => CameraAccess::Allowed,
        AVAuthorizationStatus::NotDetermined => CameraAccess::NotAsked,
        _ => CameraAccess::Denied,
    }
}

pub fn ask(answered: fn()) {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if !ASKED.swap(true, Relaxed) {
        let answered = RcBlock::new(move |_: Bool| answered());
        // SAFETY: the block may be called on any thread, and a plain function can be
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video(), &answered) };
    }
}

pub fn list() -> Vec<CameraDevice> {
    let camera = |device: &AVCaptureDevice, name: Option<&str>| CameraDevice {
        // SAFETY: plain property reads
        name: name.map_or_else(|| unsafe { device.localizedName() }.to_string(), str::to_string),
        format_name: "avfoundation".into(),
        // SAFETY: as above
        path: unsafe { device.uniqueID() }.to_string(),
    };
    // Phones have a camera per lens, so offer just the main one on each side
    #[cfg(target_os = "ios")]
    return [(AVCaptureDevicePosition::Front, "Front camera"), (AVCaptureDevicePosition::Back, "Back camera")]
        .into_iter()
        .filter_map(|(position, name)| {
            // SAFETY: a plain query
            let device = unsafe {
                AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(
                    AVCaptureDeviceTypeBuiltInWideAngleCamera, Some(video()), position,
                )
            }?;
            Some(camera(&device, Some(name)))
        })
        .collect();
    #[cfg(target_os = "macos")]
    {
        // Its replacement has to be told which kinds of camera to look for, and they vary by macOS version
        #[allow(deprecated)]
        // SAFETY: a plain query
        let devices = unsafe { AVCaptureDevice::devicesWithMediaType(video()) };
        devices.iter().map(|device| camera(&device, None)).collect()
    }
}

/// A picture as the camera sent it
struct RawFrame {
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    /// In seconds, by the camera's clock
    time: f64,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = mpsc::SyncSender<RawFrame>]
    struct FrameReceiver;

    unsafe impl NSObjectProtocol for FrameReceiver {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for FrameReceiver {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn received(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            if let Some(frame) = copy_frame(sample) {
                let _ = self.ivars().try_send(frame); // full if we can't keep up, so skip this one
            }
        }
    }
);

fn copy_frame(sample: &CMSampleBuffer) -> Option<RawFrame> {
    // SAFETY: the buffer's memory is only read while it's locked, and within its bounds
    unsafe {
        let time = sample.presentation_time_stamp().seconds();
        let buffer = sample.image_buffer()?;
        if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) != kCVReturnSuccess {
            return None;
        }
        let (width, height) = (CVPixelBufferGetWidth(&buffer), CVPixelBufferGetHeight(&buffer));
        let (start, stride) = (CVPixelBufferGetBaseAddress(&buffer) as *const u8, CVPixelBufferGetBytesPerRow(&buffer));
        let mut bgra = Vec::with_capacity(width * 4 * height);
        if !start.is_null() {
            for y in 0..height {
                bgra.extend_from_slice(std::slice::from_raw_parts(start.add(y * stride), width * 4));
            }
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly);
        (!bgra.is_empty()).then_some(RawFrame { bgra, width: width as u32, height: height as u32, time })
    }
}

/// A camera that's sending frames, until this is dropped
struct Session {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    /// The output doesn't keep it alive
    _receiver: Retained<FrameReceiver>,
    orientation: isize,
}

impl Session {
    fn new(id: &str, frames: mpsc::SyncSender<RawFrame>) -> Result<Self, String> {
        // SAFETY: the session is only used from this thread, and set up in the documented order
        unsafe {
            let device = AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)).ok_or("It isn't connected any more")?;
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
                .map_err(|e| e.localizedDescription().to_string())?;
            let session = AVCaptureSession::new();
            // It would otherwise change how the app plays sound
            #[cfg(target_os = "ios")]
            session.setAutomaticallyConfiguresApplicationAudioSession(false);

            let output = AVCaptureVideoDataOutput::new();
            let key = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
            let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
            let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[&*format as &AnyObject]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let receiver: Retained<FrameReceiver> = msg_send![super(FrameReceiver::alloc().set_ivars(frames)), init];
            let queue = DispatchQueue::new("lightningbeam.camera", None);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*receiver)), Some(&queue));

            session.beginConfiguration();
            let usable = session.canAddInput(&input) && session.canAddOutput(&output);
            if usable {
                session.addInput(&input);
                session.addOutput(&output);
                if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
                    session.setSessionPreset(AVCaptureSessionPreset1280x720);
                }
            }
            session.commitConfiguration();
            if !usable {
                return Err("It can't send pictures to the app".into());
            }
            Ok(Self { session, output, _receiver: receiver, orientation: 0 })
        }
    }

    /// Keep pictures the same way up as the app
    #[allow(deprecated)] // its replacement needs iOS 17, and we support 16
    fn turn(&mut self) {
        let orientation = ORIENTATION.load(Relaxed);
        if orientation == self.orientation {
            return;
        }
        self.orientation = orientation;
        // SAFETY: only set where it's supported, to one of the values it has
        unsafe {
            if let Some(connection) = self.output.connectionWithMediaType(video()) {
                if (1..=4).contains(&orientation) && connection.isVideoOrientationSupported() {
                    connection.setVideoOrientation(AVCaptureVideoOrientation(orientation));
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: a session can be stopped whether or not it's running
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
    }
}

pub(super) fn capture_thread_main(
    device: &CameraDevice,
    frame_tx: mpsc::SyncSender<CaptureFrame>,
    cmd_rx: mpsc::Receiver<CaptureCommand>,
    info_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    // The last camera may still be stopping, and this may no longer be wanted once it has
    static CAMERA: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _camera = CAMERA.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(cmd_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
        return Ok(());
    }

    let (raw_tx, raw_rx) = mpsc::sync_channel(3);
    let started = Instant::now();
    let mut session = match Session::new(&device.path, raw_tx) {
        Ok(session) => session,
        Err(e) => {
            let _ = info_tx.send(Err(e.clone()));
            return Err(e);
        }
    };
    let _ = info_tx.send(Ok(()));
    session.turn();
    // SAFETY: it's set up. This takes a while, but the UI isn't waiting for it.
    unsafe { session.session.startRunning() };
    eprintln!("[webcam] {} started in {:.1?}", device.name, started.elapsed());
    run(raw_rx, frame_tx, cmd_rx, || session.turn());
    let stopping = Instant::now();
    drop(session);
    eprintln!("[webcam] {} stopped in {:.1?}", device.name, stopping.elapsed());
    Ok(())
}

/// Pass frames on for preview and to the recording, until told to shut down. Calls `idle` whenever
/// the frames may change shape, which they mustn't during a recording.
fn run(
    raw_rx: mpsc::Receiver<RawFrame>,
    frame_tx: mpsc::SyncSender<CaptureFrame>,
    cmd_rx: mpsc::Receiver<CaptureCommand>,
    mut idle: impl FnMut(),
) {
    let mut converter = None;
    let mut recorder: Option<(FrameRecorder, u32, u32)> = None;
    // A recording that starts with the next frame, whose size it needs
    let mut starting = None;
    let mut first_time = None;
    loop {
        let raw = raw_rx.recv_timeout(Duration::from_millis(20)).ok();
        let mut stopping = None;
        while let Some(command) = cmd_rx.try_recv().map_or_else(
            |e| (e == mpsc::TryRecvError::Disconnected).then_some(CaptureCommand::Shutdown),
            Some,
        ) {
            match command {
                CaptureCommand::StartRecording { path, codec, result_tx } => {
                    starting = Some((path, codec, result_tx, Instant::now()));
                }
                CaptureCommand::StopRecording { result_tx } => stopping = Some(result_tx),
                CaptureCommand::Shutdown => {
                    if let Some((recorder, ..)) = recorder {
                        let _ = recorder.finish();
                    }
                    return;
                }
            }
        }

        if let Some(raw) = raw {
            let (width, height) = (raw.width, raw.height);
            if let Some((path, codec, result_tx, _)) = starting.take() {
                let result = FrameRecorder::new(&path, codec, width, height, 30.0);
                let _ = result_tx.send(result.map(|new| recorder = Some((new, width, height))));
            }
            let timestamp = raw.time - *first_time.get_or_insert(raw.time);
            match to_rgba(&raw, &mut converter) {
                Ok(rgba) => {
                    let rgba_data = Arc::new(rgba);
                    let _ = frame_tx.try_send(CaptureFrame { rgba_data: rgba_data.clone(), width, height, timestamp });
                    if let Some((recorder, w, h)) = &mut recorder {
                        if (*w, *h) == (width, height) {
                            if let Err(e) = recorder.encode_rgba(&rgba_data, width, height, timestamp) {
                                eprintln!("[webcam] recording encode error: {e}");
                            }
                        }
                    }
                }
                Err(e) => eprintln!("[webcam] {e}"),
            }
        } else if starting.as_ref().is_some_and(|(.., asked)| asked.elapsed() > START_TIMEOUT) {
            if let Some((_, _, result_tx, _)) = starting.take() {
                let _ = result_tx.send(Err("The camera isn't sending any pictures".into()));
            }
        }

        if let Some(result_tx) = stopping {
            let result = recorder.take().ok_or_else(|| "Not recording".to_string());
            let _ = result_tx.send(result.and_then(|(recorder, ..)| recorder.finish()));
        }
        if recorder.is_none() {
            idle();
        }
    }
}

type Converter = (ffmpeg::software::scaling::Context, u32, u32);

fn to_rgba(raw: &RawFrame, converter: &mut Option<Converter>) -> Result<Vec<u8>, String> {
    use ffmpeg::format::Pixel;
    let (width, height, row) = (raw.width, raw.height, raw.width as usize * 4);
    if !converter.as_ref().is_some_and(|(_, w, h)| (*w, *h) == (width, height)) {
        let flags = ffmpeg::software::scaling::Flags::POINT;
        let context = ffmpeg::software::scaling::Context::get(Pixel::BGRA, width, height, Pixel::RGBA, width, height, flags)
            .map_err(|e| format!("Scaler init: {e}"))?;
        *converter = Some((context, width, height));
    }
    let (context, ..) = converter.as_mut().ok_or("no scaler")?;

    let mut source = ffmpeg::frame::Video::new(Pixel::BGRA, width, height);
    let stride = source.stride(0);
    for (to, from) in source.data_mut(0).chunks_mut(stride).zip(raw.bgra.chunks_exact(row)) {
        to[..row].copy_from_slice(from);
    }
    let mut converted = ffmpeg::frame::Video::empty();
    context.run(&source, &mut converted).map_err(|e| format!("Scale: {e}"))?;
    let stride = converted.stride(0);
    let mut rgba = Vec::with_capacity(row * height as usize);
    for from in converted.data(0).chunks(stride).take(height as usize) {
        rgba.extend_from_slice(&from[..row]);
    }
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything but the camera itself: preview colours, and a recording that starts and stops
    #[test]
    fn frames_are_previewed_and_recorded() {
        ffmpeg::init().unwrap();
        let (raw_tx, raw_rx) = mpsc::sync_channel(3);
        let (frame_tx, frame_rx) = mpsc::sync_channel(100);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let thread = thread::spawn(move || run(raw_rx, frame_tx, cmd_rx, || {}));
        // Portrait, with a width that rows have to be padded for
        let (width, height) = (270, 480);
        let send = |i: usize| {
            let bgra = [40u8, 80, 200, 255].repeat((width * height) as usize);
            raw_tx.send(RawFrame { bgra, width, height, time: 100.0 + i as f64 / 30.0 }).unwrap();
        };
        send(0);
        let frame = frame_rx.recv().unwrap();
        assert_eq!((frame.width, frame.height, &frame.rgba_data[..4]), (width, height, &[200u8, 80, 40, 255][..]));

        let path = std::env::temp_dir().join(format!("lb_camera_{}.mp4", std::process::id()));
        let (started_tx, started) = mpsc::channel();
        cmd_tx.send(CaptureCommand::StartRecording { path: path.clone(), codec: RecordingCodec::H264, result_tx: started_tx }).unwrap();
        for i in 1..=15 {
            send(i);
        }
        started.recv().unwrap().unwrap();
        for _ in 0..15 {
            frame_rx.recv().unwrap();
        }
        let (stopped_tx, stopped) = mpsc::channel();
        cmd_tx.send(CaptureCommand::StopRecording { result_tx: stopped_tx }).unwrap();
        let result = stopped.recv().unwrap().unwrap();
        assert!((0.3..0.6).contains(&result.duration), "{}", result.duration);
        drop(cmd_tx);
        thread.join().unwrap();

        let input = ffmpeg::format::input(&path).unwrap();
        assert!(input.streams().best(ffmpeg::media::Type::Video).is_some());
        let _ = std::fs::remove_file(&path);
    }
}
