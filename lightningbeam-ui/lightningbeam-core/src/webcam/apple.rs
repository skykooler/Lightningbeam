//! Cameras on macOS and iOS, through AVFoundation.

use super::live::{run, RawFrame};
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
use std::time::Instant;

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
        (!bgra.is_empty()).then_some(RawFrame { pixels: bgra, format: ffmpeg::format::Pixel::BGRA, width: width as u32, height: height as u32, time })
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
    let Some(_camera) = live::wait_for_last_camera(&cmd_rx) else { return Ok(()) };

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
