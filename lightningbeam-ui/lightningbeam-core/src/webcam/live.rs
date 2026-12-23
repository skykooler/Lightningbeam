//! Preview and recording of cameras that the system sends pictures from, as opposed to FFmpeg.

use super::*;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a camera may take to send its first picture
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// A picture as the camera sent it
pub struct RawFrame {
    /// Without padding between rows
    pub pixels: Vec<u8>,
    /// One with four bytes per pixel
    pub format: ffmpeg::format::Pixel,
    pub width: u32,
    pub height: u32,
    /// In seconds, by the camera's clock
    pub time: f64,
}

/// The last camera may still be stopping, so wait for it. `None` if this one is no longer wanted once it has.
pub fn wait_for_last_camera(cmd_rx: &mpsc::Receiver<CaptureCommand>) -> Option<MutexGuard<'static, ()>> {
    static CAMERA: Mutex<()> = Mutex::new(());
    let camera = CAMERA.lock().unwrap_or_else(|e| e.into_inner());
    matches!(cmd_rx.try_recv(), Err(mpsc::TryRecvError::Empty)).then_some(camera)
}

/// Pass frames on for preview and to the recording, until told to shut down. Calls `idle` whenever
/// the frames may change shape, which they mustn't during a recording.
pub fn run(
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
            match to_rgba(raw, &mut converter) {
                Ok(rgba) => {
                    let rgba_data = Arc::new(rgba);
                    let _ = frame_tx.try_send(CaptureFrame { rgba_data: rgba_data.clone(), width, height, timestamp });
                    if let Some((recorder, w, h)) = &mut recorder {
                        // Android takes the camera away while the app is off the screen, which ends the recording
                        let ended = cfg!(target_os = "android")
                            && recorder.first_timestamp.is_some()
                            && timestamp - recorder.last_timestamp > 1.0;
                        if (*w, *h) == (width, height) && !ended {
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

fn to_rgba(raw: RawFrame, converter: &mut Option<Converter>) -> Result<Vec<u8>, String> {
    use ffmpeg::format::Pixel;
    if raw.format == Pixel::RGBA {
        return Ok(raw.pixels);
    }
    let (width, height, row) = (raw.width, raw.height, raw.width as usize * 4);
    if !converter.as_ref().is_some_and(|(_, w, h)| (*w, *h) == (width, height)) {
        let flags = ffmpeg::software::scaling::Flags::POINT;
        let context = ffmpeg::software::scaling::Context::get(raw.format, width, height, Pixel::RGBA, width, height, flags)
            .map_err(|e| format!("Scaler init: {e}"))?;
        *converter = Some((context, width, height));
    }
    let (context, ..) = converter.as_mut().ok_or("no scaler")?;

    let mut source = ffmpeg::frame::Video::new(raw.format, width, height);
    let stride = source.stride(0);
    for (to, from) in source.data_mut(0).chunks_mut(stride).zip(raw.pixels.chunks_exact(row)) {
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
            let pixels = [40u8, 80, 200, 255].repeat((width * height) as usize);
            raw_tx.send(RawFrame { pixels, format: ffmpeg::format::Pixel::BGRA, width, height, time: 100.0 + i as f64 / 30.0 }).unwrap();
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
