//! Video decoding and management for Lightningbeam
//!
//! This module provides FFmpeg-based video decoding with LRU frame caching
//! for efficient video playback and preview.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;

use std::sync::{Arc, Mutex};
use std::collections::HashMap;
use std::path::PathBuf;
use ffmpeg_next as ffmpeg;
use ffmpeg_blob_io::BlobInput;
use lru::LruCache;
use uuid::Uuid;

use crate::beam_archive::BeamArchive;

/// Where a video clip's bytes live.
///
/// `Path` is an external file (referenced video, webcam capture, fresh import).
/// `Packed` streams from a `MediaKind::Video` blob inside the `.beam` container.
#[derive(Clone, Debug)]
pub enum VideoSource {
    /// External file path.
    Path(String),
    /// Packed in the container: open a fresh `BlobReader` over `media_id` in `db_path`.
    Packed { db_path: PathBuf, media_id: Uuid },
}

impl VideoSource {
    /// Open a fresh demuxer input for this source. A new `BlobReader` (own SQLite
    /// connection) is created per call, so this is safe to call on any thread and
    /// on every seek-reopen.
    fn open(&self) -> Result<OwnedInput, String> {
        match self {
            VideoSource::Path(p) => ffmpeg::format::input(p)
                .map(OwnedInput::Path)
                .map_err(|e| format!("Failed to open video: {}", e)),
            VideoSource::Packed { db_path, media_id } => {
                let archive = BeamArchive::open(db_path)?;
                let hint = archive.media_info(*media_id)?.map(|i| i.codec);
                let reader = archive.open_blob_reader(db_path, *media_id)?;
                BlobInput::open(Box::new(reader), hint.as_deref())
                    .map(OwnedInput::Blob)
                    .map_err(|e| format!("Failed to open packed video: {}", e))
            }
        }
    }

    /// Short label for logging.
    fn label(&self) -> String {
        match self {
            VideoSource::Path(p) => p.clone(),
            VideoSource::Packed { media_id, .. } => format!("packed:{}", media_id),
        }
    }
}

/// An open demuxer input, either file-backed or streaming from a container blob.
/// Both expose the same `ffmpeg` `Input` for decoding.
enum OwnedInput {
    Path(ffmpeg::format::context::Input),
    Blob(BlobInput),
}

impl OwnedInput {
    fn get(&mut self) -> &mut ffmpeg::format::context::Input {
        match self {
            OwnedInput::Path(i) => i,
            OwnedInput::Blob(b) => b.input_mut(),
        }
    }
}

/// Metadata about a video file
#[derive(Debug, Clone)]
pub struct VideoMetadata {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub has_audio: bool,
}

/// Video decoder with LRU frame caching
pub struct VideoDecoder {
    source: VideoSource,
    native_width: u32,    // Original video width, once turned
    native_height: u32,   // Original video height, once turned
    /// Quarter turns clockwise that frames need after decoding
    turns: u32,
    fps: f64,
    _duration: f64,
    time_base: f64,
    stream_index: usize,
    // Decoded RGBA keyed by (frame timestamp, output width, output height): the same source
    // frame may be requested at different sizes (preview res vs export res).
    /// Whether the last request got its frame
    last_ok: bool,
    input: Option<OwnedInput>,
    decoder: Option<ffmpeg::decoder::Video>,
    last_decoded_ts: i64, // Track the last decoded frame timestamp
    /// The `frame_ts` requested by the previous `get_frame` call. Used to detect a genuine backward
    /// jump (scrub/loop) from the request stream, which — unlike the decoded PTS — is strictly
    /// monotonic during forward playback, so it never falses on the request-vs-PTS grid mismatch.
    last_requested_ts: i64,
    keyframe_positions: Vec<i64>, // Index of keyframe timestamps for fast seeking
    /// Reused RGBA scaler, keyed by `(input format, input w, input h, output w, output h)`.
    /// Building an swscale context isn't free; a stream's frames share one input format/size and a
    /// consumer keeps one output size, so it's built once and rebuilt only when either changes.
    scaler: Option<(ffmpeg::format::Pixel, u32, u32, u32, u32, SendScaler)>,
    /// When set (and `hw_failed` is false), decode on the GPU: attach `hw_device` as the decoder's
    /// `hw_device_ctx`, decode into VAAPI surfaces, and hand each surface to `importer` to import as
    /// wgpu NV12 textures (no CPU copy). `None`/failure → the software swscale path.
    hw_device: Option<HwDeviceHandle>,
    importer: Option<Arc<dyn HwVideoImporter>>,
    /// Set if hardware decode init failed for this clip — fall back to software permanently.
    hw_failed: bool,
    /// Times in a row that Apple's hardware has failed
    apple_errors: u32,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    converter: Option<apple::Converter>,
}

/// How many quarter turns clockwise a video's frames need. Phones film sideways and note it in the file.
fn quarter_turns(stream: &ffmpeg::format::stream::Stream) -> u32 {
    use ffmpeg::ffi::*;
    let parameters = stream.parameters();
    // SAFETY: the parameters outlive the use of their side data, whose size is checked. A display
    // matrix is 9 ints.
    let angle = unsafe {
        let p = parameters.as_ptr();
        let data = av_packet_side_data_get(
            (*p).coded_side_data, (*p).nb_coded_side_data, AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if data.is_null() || (*data).size < 36 {
            return 0;
        }
        av_display_rotation_get((*data).data as *const i32) // counterclockwise, or NaN
    };
    if angle.is_finite() { (-angle / 90.0).round().rem_euclid(4.0) as u32 } else { 0 }
}

/// Turn a tightly packed RGBA image clockwise. `width` and `height` are from before.
fn turn_rgba(data: Vec<u8>, width: usize, height: usize, turns: u32) -> Vec<u8> {
    if turns == 0 {
        return data;
    }
    // Start at the source pixel that ends up first, then step along what become rows and columns
    let (w, h) = (width as isize, height as isize);
    let (first, step, next_row, columns, rows) = match turns {
        1 => ((h - 1) * w, -w, 1, height, width),
        2 => (w * h - 1, -1, -w, width, height),
        _ => (w - 1, w, -1, height, width),
    };
    let mut turned = Vec::with_capacity(data.len());
    for row in 0..rows as isize {
        let mut at = first + row * next_row;
        for _ in 0..columns {
            let i = at as usize * 4;
            turned.extend_from_slice(&data[i..i + 4]);
            at += step;
        }
    }
    turned
}

/// A decoded frame: CPU RGBA (software) or GPU NV12 textures (hardware).
enum DecodedFrame {
    Cpu { rgba: Vec<u8>, width: u32, height: u32 },
    Gpu(GpuVideoFrame),
}

/// Result of processing one decoded frame against the requested target timestamp.
enum FrameOutcome {
    /// Frame consumed; keep decoding.
    Continue,
    /// `current_frame_ts >= frame_ts` — caller should return the best frame found.
    ReachedTarget,
    /// Hardware surface import failed; caller should fall back to software.
    HwImportFailed,
}

/// Scale a decoded frame, turn it upright, and convert it to RGBA
fn convert_frame(
    frame: &ffmpeg::util::frame::Video,
    hw: bool,
    out_w: u32,
    out_h: u32,
    turns: u32,
    scaler: &mut Option<(ffmpeg::format::Pixel, u32, u32, u32, u32, SendScaler)>,
    #[cfg(any(target_os = "macos", target_os = "ios"))] converter: &mut Option<apple::Converter>,
) -> Result<Vec<u8>, String> {
    // Scale first, as there's less to turn afterwards
    let (out_w, out_h) = if turns % 2 == 1 { (out_h, out_w) } else { (out_w, out_h) };

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    if frame.format() == ffmpeg::format::Pixel::VIDEOTOOLBOX {
        if !converter.as_ref().is_some_and(|c| c.is_for(out_w, out_h)) {
            *converter = Some(apple::Converter::new(out_w, out_h)?);
        }
        // SAFETY: frames of this format have their CVPixelBuffer here
        let rgba = unsafe {
            let pixels = (*frame.as_ptr()).data[3] as *mut std::ffi::c_void;
            converter.as_mut().unwrap().convert(pixels, turns)?
        };
        return Ok(rgba);
    }

    // A hardware decoder produces VAAPI surfaces; a CPU consumer (export) downloads to
    // system memory first, then swscales like the software path.
    let downloaded;
    // Apple's can turn out not to support a video, and then the frame is already there
    // SAFETY: the frame is valid
    let in_hardware = hw && unsafe { !(*frame.as_ptr()).hw_frames_ctx.is_null() };
    let src: &ffmpeg::util::frame::Video = if in_hardware {
        let mut dl = ffmpeg::util::frame::Video::empty();
        let r = unsafe {
            ffmpeg::ffi::av_hwframe_transfer_data(dl.as_mut_ptr(), frame.as_ptr(), 0)
        };
        if r < 0 {
            return Err(format!("av_hwframe_transfer_data failed: {r}"));
        }
        downloaded = dl;
        &downloaded
    } else {
        frame
    };


    // Reuse the RGBA scaler across frames; rebuild only if the input format/size or the
    // requested output size changes.
    let need_new = match scaler {
        Some((fmt, w, h, ow, oh, _)) => {
            *fmt != src.format() || *w != src.width() || *h != src.height()
                || *ow != out_w || *oh != out_h
        }
        None => true,
    };
    if need_new {
        let ctx = ffmpeg::software::scaling::context::Context::get(
            src.format(),
            src.width(),
            src.height(),
            ffmpeg::format::Pixel::RGBA,
            out_w,
            out_h,
            ffmpeg::software::scaling::flag::Flags::BILINEAR,
        ).map_err(|e| e.to_string())?;
        *scaler = Some((src.format(), src.width(), src.height(), out_w, out_h, SendScaler(ctx)));
    }
    let scaler = &mut scaler.as_mut().unwrap().5.0;

    let mut rgb_frame = ffmpeg::util::frame::Video::empty();
    scaler.run(src, &mut rgb_frame)
        .map_err(|e| e.to_string())?;

    // Remove stride padding to create tightly packed RGBA data
    let width = out_w as usize;
    let height = out_h as usize;
    let stride = rgb_frame.stride(0);
    let row_size = width * 4; // RGBA = 4 bytes per pixel
    let source_data = rgb_frame.data(0);

    let mut packed_data = Vec::with_capacity(row_size * height);
    for y in 0..height {
        let row_start = y * stride;
        let row_end = row_start + row_size;
        packed_data.extend_from_slice(&source_data[row_start..row_end]);
    }

    Ok(turn_rgba(packed_data, width, height, turns))
}

/// Process one decoded `frame`: update the best-so-far (`best_*`) toward `frame_ts`, importing a
/// GPU surface (`gpu_out`) or keeping the frame for [`convert_frame`] otherwise. Pulled out of the decode loop so the
/// same logic runs both for packet-fed frames and for frames flushed out of the codec at EOF.
#[allow(clippy::too_many_arguments)]
fn process_decoded_video_frame(
    frame: &mut ffmpeg::util::frame::Video,
    decoder: &ffmpeg::decoder::Video,
    gpu_out: bool,
    frame_ts: i64,
    importer: Option<&Arc<dyn HwVideoImporter>>,
    best_frame: &mut Option<ffmpeg::util::frame::Video>,
    best_gpu: &mut Option<GpuVideoFrame>,
    best_frame_ts: &mut Option<i64>,
    last_decoded_ts: &mut i64,
) -> Result<FrameOutcome, String> {
    // A frame with no PTS continues monotonically from the last decoded position rather than
    // snapping to 0 — treating "no timestamp" as ts=0 would look like a huge backward jump and
    // corrupt the best-frame / seek logic on streams with missing PTS.
    let current_frame_ts = frame.timestamp().unwrap_or(*last_decoded_ts + 1);
    *last_decoded_ts = current_frame_ts;

    let is_better = match *best_frame_ts {
        None => true,
        Some(best_ts) => (current_frame_ts - frame_ts).abs() < (best_ts - frame_ts).abs(),
    };

    if is_better {
        if gpu_out {
            // VAAPI hw frames often don't carry the stream's colour tags, so the importer would
            // mis-detect transfer/gamut. Copy the authoritative values from the codec context
            // (parsed from the bitstream) onto the frame when it left them unspecified.
            unsafe {
                use ffmpeg::ffi::*;
                let fp = frame.as_mut_ptr();
                let cp = decoder.as_ptr();
                if (*fp).color_trc == AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED {
                    (*fp).color_trc = (*cp).color_trc;
                }
                if (*fp).color_primaries == AVColorPrimaries::AVCOL_PRI_UNSPECIFIED {
                    (*fp).color_primaries = (*cp).color_primaries;
                }
                if (*fp).colorspace == AVColorSpace::AVCOL_SPC_UNSPECIFIED {
                    (*fp).colorspace = (*cp).colorspace;
                }
                if (*fp).color_range == AVColorRange::AVCOL_RANGE_UNSPECIFIED {
                    (*fp).color_range = (*cp).color_range;
                }
            }
            let importer = importer.unwrap();
            match unsafe { importer.import(frame.as_mut_ptr() as *mut std::ffi::c_void) } {
                Some(gpu) => {
                    *best_gpu = Some(gpu);
                    *best_frame_ts = Some(current_frame_ts);
                }
                None => return Ok(FrameOutcome::HwImportFailed),
            }
        } else {
            // Converted once it's certain that this is the one
            *best_frame = Some(std::mem::replace(frame, ffmpeg::util::frame::Video::empty()));
            *best_frame_ts = Some(current_frame_ts);
        }
    }

    if current_frame_ts >= frame_ts {
        Ok(FrameOutcome::ReachedTarget)
    } else {
        Ok(FrameOutcome::Continue)
    }
}

/// `get_format` callback for hardware decode: select VAAPI surfaces. With `hw_device_ctx` set,
/// FFmpeg auto-allocates the frames context.
unsafe extern "C" fn get_vaapi_format(
    _ctx: *mut ffmpeg::ffi::AVCodecContext,
    mut fmts: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    while *fmts != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if *fmts == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        }
        fmts = fmts.add(1);
    }
    ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE
}

/// Apple's video hardware, if there is any. Its frames end up in main memory, unlike VAAPI's.
fn apple_hardware() -> Option<HwDeviceHandle> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        static DEVICE: std::sync::OnceLock<Option<HwDeviceHandle>> = std::sync::OnceLock::new();
        *DEVICE.get_or_init(|| {
            use ffmpeg::ffi::*;
            let mut device: *mut AVBufferRef = std::ptr::null_mut();
            // SAFETY: a plain call, which sets `device` if it succeeds. It's kept for good.
            let result = unsafe {
                av_hwdevice_ctx_create(
                    &mut device,
                    AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            (result >= 0 && !device.is_null()).then_some(HwDeviceHandle(device as *mut std::ffi::c_void))
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    None
}

/// `get_format` callback for Apple's hardware. FFmpeg calls it again without the hardware's format if that
/// can't decode this video, and then this picks what FFmpeg would have.
unsafe extern "C" fn get_apple_format(
    ctx: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    use ffmpeg::ffi::AVPixelFormat::{AV_PIX_FMT_NONE, AV_PIX_FMT_VIDEOTOOLBOX};
    let mut format = formats;
    while *format != AV_PIX_FMT_NONE {
        if *format == AV_PIX_FMT_VIDEOTOOLBOX {
            return AV_PIX_FMT_VIDEOTOOLBOX;
        }
        format = format.add(1);
    }
    ffmpeg::ffi::avcodec_default_get_format(ctx, formats)
}

/// Set FFmpeg up, without its warnings: some videos have hundreds that don't matter
fn init_ffmpeg() -> Result<(), String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    if !video_debug() {
        ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Error);
    }
    Ok(())
}

/// `SwsContext` is `!Send` in ffmpeg-next, but a `VideoDecoder` (like its decoder/input) is only
/// ever accessed under the `VideoManager` mutex — never concurrently — so moving it between
/// threads is sound. The decoder/input fields rely on the same invariant.
struct SendScaler(ffmpeg::software::scaling::context::Context);
unsafe impl Send for SendScaler {}

/// Per-frame video decode tracing, gated behind `LB_VIDEO_DEBUG` (checked once). Off by
/// default — at export frame rates these prints are a lot of locked stderr writes.
fn video_debug() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("LB_VIDEO_DEBUG").is_ok())
}

/// How often Apple's hardware can fail in a row before a video is decoded without it
const MAX_APPLE_ERRORS: u32 = 3;

impl VideoDecoder {
    /// Create a new video decoder
    ///
    /// `max_width` and `max_height` specify the maximum output dimensions.
    /// Video will be scaled down if larger, preserving aspect ratio.
    /// `build_keyframes` controls whether to build the keyframe index immediately (slow)
    /// or defer it for async building later.
    fn new(source: VideoSource, max_width: Option<u32>, max_height: Option<u32>, build_keyframes: bool) -> Result<Self, String> {
        init_ffmpeg()?;

        let mut owned = source.open()?;
        let input = owned.get();

        let video_stream = input.streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or("No video stream found")?;

        let stream_index = video_stream.index();

        let context_decoder = ffmpeg::codec::context::Context::from_parameters(
            video_stream.parameters()
        ).map_err(|e| e.to_string())?;

        let decoder = context_decoder.decoder().video()
            .map_err(|e| e.to_string())?;

        let turns = quarter_turns(&video_stream);
        let (mut width, mut height) = (decoder.width(), decoder.height());
        if turns % 2 == 1 {
            std::mem::swap(&mut width, &mut height);
        }
        let time_base = f64::from(video_stream.time_base());

        // Output dimensions are now chosen per `get_frame` call (the caller's target res, capped to
        // native) rather than frozen here — so the same clip can be decoded at preview res for the
        // canvas and at full export res, and exporting above document res no longer upscales.
        // `max_width`/`max_height` are retained as an upper bound for callers that want a fixed cap
        // (e.g. thumbnails pass their thumb width per call instead).
        let _ = (max_width, max_height);

        // Try to get duration from stream, fallback to container
        let duration = if video_stream.duration() > 0 {
            video_stream.duration() as f64 * time_base
        } else if input.duration() > 0 {
            input.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
        } else {
            // If no duration available, estimate from frame count and fps
            let fps = f64::from(video_stream.avg_frame_rate());
            if video_stream.frames() > 0 && fps > 0.0 {
                video_stream.frames() as f64 / fps
            } else {
                0.0 // Unknown duration
            }
        };

        let fps = f64::from(video_stream.avg_frame_rate());

        // Optionally build keyframe index for fast seeking
        let keyframe_positions = if build_keyframes {
            eprintln!("[Video Decoder] Building keyframe index for {}", source.label());
            let positions = Self::scan_keyframes(&source, stream_index)?;
            eprintln!("[Video Decoder] Found {} keyframes", positions.len());
            positions
        } else {
            eprintln!("[Video Decoder] Deferring keyframe index building for {}", source.label());
            Vec::new()
        };

        Ok(Self {
            source,
            native_width: width,
            native_height: height,
            turns,
            fps,
            _duration: duration,
            time_base,
            stream_index,
            last_ok: false,
            input: None,
            decoder: None,
            last_decoded_ts: -1,
            last_requested_ts: i64::MIN,
            keyframe_positions,
            scaler: None,
            hw_device: None,
            importer: None,
            hw_failed: false,
            apple_errors: 0,
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            converter: None,
        })
    }

    /// Configure hardware (VAAPI) decode for this clip. The next decoder open attaches `hw_device`
    /// and decodes into VAAPI surfaces imported by `importer`. Resets any prior decoder so the new
    /// mode takes effect on the next `get_frame`.
    fn set_hardware(&mut self, hw_device: HwDeviceHandle, importer: Arc<dyn HwVideoImporter>) {
        self.hw_device = Some(hw_device);
        self.importer = Some(importer);
        self.hw_failed = false;
        self.decoder = None; // force a rebuild with hw_device_ctx
        self.input = None;
    }

    /// Whether this decoder will hardware-decode (configured + not failed).
    fn hw_active(&self) -> bool {
        // The GPU path has no way to turn frames
        self.turns == 0 && self.hw_device.is_some() && self.importer.is_some() && !self.hw_failed
    }

    /// The source this decoder reads from (file path or packed container blob).
    pub fn source(&self) -> VideoSource {
        self.source.clone()
    }

    /// Parameters needed to scan keyframes off-thread (source + video stream index).
    pub fn keyframe_scan_params(&self) -> (VideoSource, usize) {
        (self.source.clone(), self.stream_index)
    }

    /// Replace the keyframe index (built off-thread via [`VideoDecoder::scan_keyframes`]).
    pub fn set_keyframe_index(&mut self, positions: Vec<i64>) {
        self.keyframe_positions = positions;
    }

    /// The output size for a requested target: the target capped to native resolution, preserving
    /// aspect ratio (never upscale beyond native — there's no detail to invent).
    fn capped_output(&self, target_w: u32, target_h: u32) -> (u32, u32) {
        let (nw, nh) = (self.native_width as f32, self.native_height as f32);
        if nw <= 0.0 || nh <= 0.0 { return (self.native_width.max(1), self.native_height.max(1)); }
        let scale = (target_w as f32 / nw).min(target_h as f32 / nh).min(1.0);
        (((nw * scale) as u32).max(1), ((nh * scale) as u32).max(1))
    }

    /// Decode a frame at the specified timestamp, at native resolution (public wrapper).
    pub fn decode_frame(&mut self, timestamp: f64) -> Result<Vec<u8>, String> {
        // Software-only helper; request CPU output.
        match self.get_frame(timestamp, self.native_width, self.native_height, false)? {
            DecodedFrame::Cpu { rgba, .. } => Ok(rgba),
            DecodedFrame::Gpu(_) => Err("decode_frame: unexpected GPU frame".into()),
        }
    }

    /// Build an index of all keyframe positions in the video by scanning packets
    /// from a fresh input. Does not touch `self` — call it off-thread (it is slow
    /// on long videos) and hand the result to [`VideoDecoder::set_keyframe_index`].
    pub fn scan_keyframes(source: &VideoSource, stream_index: usize) -> Result<Vec<i64>, String> {
        let mut owned = source.open()
            .map_err(|e| format!("Failed to open video for indexing: {}", e))?;
        let input = owned.get();

        let mut keyframes = Vec::new();

        // Scan through all packets to find keyframes
        for (stream, packet) in input.packets() {
            if stream.index() == stream_index {
                // Check if this packet is a keyframe
                if packet.is_key() {
                    if let Some(pts) = packet.pts() {
                        keyframes.push(pts);
                    }
                }
            }
        }

        // Ensure keyframes are sorted (they should be already)
        keyframes.sort_unstable();

        Ok(keyframes)
    }

    /// Find the nearest keyframe at or before the target timestamp
    /// Returns the keyframe timestamp, or 0 if target is before first keyframe
    fn find_nearest_keyframe_before(&self, target_ts: i64) -> i64 {
        // Binary search to find the largest keyframe <= target_ts
        match self.keyframe_positions.binary_search(&target_ts) {
            Ok(idx) => self.keyframe_positions[idx],  // Exact match
            Err(0) => 0,  // Target is before first keyframe, seek to start
            Err(idx) => self.keyframe_positions[idx - 1],  // Use previous keyframe
        }
    }

    /// Decode the frame at `timestamp`. See [`Self::decode_at`].
    fn get_frame(&mut self, timestamp: f64, target_w: u32, target_h: u32, want_gpu: bool) -> Result<DecodedFrame, String> {
        loop {
            // The system's decoder leaves things to be released later, which adds up when decoding many frames
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let result = objc2::rc::autoreleasepool(|_| self.decode_at(timestamp, target_w, target_h, want_gpu));
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let result = self.decode_at(timestamp, target_w, target_h, want_gpu);
            let on_apple = self.apple_errors < MAX_APPLE_ERRORS && apple_hardware().is_some();
            match result {
                // iOS takes the hardware away when the app leaves the screen, so start again with it before
                // giving up on it
                Err(e) if on_apple && self.decoder.is_some() => {
                    eprintln!("[Video] hardware decode failed: {e}");
                    self.apple_errors += 1;
                    self.decoder = None;
                    self.input = None;
                }
                result => {
                    if result.is_ok() && on_apple {
                        self.apple_errors = 0;
                    }
                    return result;
                }
            }
        }
    }

    /// Decode the frame at `timestamp`, scaled to `capped_output(target_w, target_h)`. Returns GPU
    /// NV12 textures when hardware-decoding and `want_gpu` (the consumer is on the shared device,
    /// i.e. the preview); otherwise CPU RGBA. A hardware decoder serving a CPU consumer (export)
    /// downloads the surface via `av_hwframe_transfer_data` then swscales. The `VideoManager` caches
    /// the result, so the inner RGBA cache here is for CPU output only.
    fn decode_at(&mut self, timestamp: f64, target_w: u32, target_h: u32, want_gpu: bool) -> Result<DecodedFrame, String> {
        use std::time::Instant;
        let t_start = Instant::now();

        // `hw` = decoder is opened in hardware mode (produces VAAPI surfaces).
        // `gpu_out` = return GPU textures (hw + the consumer can use them).
        let vaapi = self.hw_active();
        let apple = if self.apple_errors < MAX_APPLE_ERRORS { apple_hardware() } else { None };
        let hw = vaapi || apple.is_some();
        let gpu_out = vaapi && want_gpu;
        let (out_w, out_h) = self.capped_output(target_w, target_h);

        // Round timestamp to nearest frame boundary to improve cache hits
        // This ensures that timestamps like 1.0001s and 0.9999s both map to frame 1.0s
        let frame_duration = 1.0 / self.fps;
        let rounded_timestamp = (timestamp / frame_duration).round() * frame_duration;

        // Convert timestamp to frame timestamp
        let frame_ts = (rounded_timestamp / self.time_base) as i64;
        // Determine if we need to seek. Seek if: no decoder open, the *request* jumped backward
        // (scrub/step-back/loop), or the request is more than 2s ahead of the decoder's position.
        //
        // Detect "backward" from the request stream, NOT the decoded frame PTS. The requested
        // presentation time is rounded to a frame and converted through floats
        // (`round(ts/fd)*fd / time_base`), which routinely lands a frame *behind* the exact PTS of
        // the frame just produced — so `frame_ts < last_decoded_ts` falsely fires during smooth
        // forward playback (every ~10 frames → a 40ms seek + whole-GOP re-decode = the 4K jerk).
        // The request `frame_ts` is strictly monotonic while playing forward, so comparing against
        // the previous request never falses; a real backward scrub still decreases it.
        let need_seek = self.decoder.is_none()
            || frame_ts < self.last_requested_ts
            // The same frame at another size: the decoder is already past it
            || (frame_ts == self.last_requested_ts && self.last_ok)
            || frame_ts > self.last_decoded_ts + (2.0 / self.time_base) as i64;

        if need_seek && video_debug() {
            let reason = if self.decoder.is_none() { "no decoder" }
                else if frame_ts < self.last_requested_ts { "backward" }
                else { "forward>2s" };
            eprintln!("[Video Seek?] need_seek={reason} frame_ts={frame_ts} last_requested_ts={} last_decoded_ts={}",
                self.last_requested_ts, self.last_decoded_ts);
        }
        self.last_requested_ts = frame_ts;
        self.last_ok = false;

        if need_seek {
            let t_seek_start = Instant::now();

            // Find the nearest keyframe at or before our target using the index
            // This is the exact keyframe position, so we can seek directly to it
            let keyframe_ts_stream = self.find_nearest_keyframe_before(frame_ts);

            // Convert from stream timebase to AV_TIME_BASE (microseconds) for container-level seek
            // input.seek() with stream=-1 expects AV_TIME_BASE units, not stream units
            let keyframe_seconds = keyframe_ts_stream as f64 * self.time_base;
            let keyframe_ts_av = (keyframe_seconds * 1_000_000.0) as i64; // AV_TIME_BASE = 1000000

            if video_debug() {
                eprintln!("[Video Seek] Target: {} | Keyframe(stream): {} | Keyframe(AV): {} | Index size: {}",
                    frame_ts, keyframe_ts_stream, keyframe_ts_av, self.keyframe_positions.len());
            }

            // Reopen input (a fresh BlobReader for packed sources).
            let mut owned = self.source.open()
                .map_err(|e| format!("Failed to reopen video: {}", e))?;

            {
                let input = owned.get();
                // Seek directly to the keyframe with a 1-unit window
                // Can't use keyframe_ts..keyframe_ts (empty) or ..= (not supported)
                input.seek(keyframe_ts_av, keyframe_ts_av..(keyframe_ts_av + 1))
                    .map_err(|e| format!("Seek failed: {}", e))?;

                if video_debug() {
                    eprintln!("[Video Timing] Seek call took {}ms", t_seek_start.elapsed().as_millis());
                }

                let context_decoder = ffmpeg::codec::context::Context::from_parameters(
                    input.streams().best(ffmpeg::media::Type::Video).unwrap().parameters()
                ).map_err(|e| e.to_string())?;

                let mut dec_ctx = context_decoder.decoder();
                if hw {
                    // Attach the VAAPI device + format selector before opening so the decoder
                    // produces hardware surfaces.
                    unsafe {
                        let ctx = dec_ctx.as_mut_ptr();
                        let hwdev = apple.or(self.hw_device).unwrap().0 as *mut ffmpeg::ffi::AVBufferRef;
                        (*ctx).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(hwdev);
                        (*ctx).get_format = Some(if apple.is_some() { get_apple_format } else { get_vaapi_format });
                    }
                }
                match dec_ctx.video() {
                    Ok(decoder) => self.decoder = Some(decoder),
                    Err(e) if hw => {
                        // Hardware decode unavailable for this clip — fall back to software. This
                        // frame fails; the next call rebuilds a software decoder.
                        eprintln!("[Video] hardware decode unavailable ({e}); falling back to software");
                        self.hw_failed = true;
                        self.apple_errors = MAX_APPLE_ERRORS;
                        self.decoder = None;
                        return Err(format!("hw decode init failed: {e}"));
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
            self.input = Some(owned);
            // Set last_decoded_ts to just before the seek target so forward playback works
            // Without this, every frame would trigger a new seek
            self.last_decoded_ts = frame_ts - 1;
        }

        let input = self.input.as_mut().unwrap().get();
        let decoder = self.decoder.as_mut().unwrap();

        // Decode frames until we find the one closest to our target timestamp
        let mut best_frame: Option<ffmpeg::util::frame::Video> = None;
        let mut best_gpu: Option<GpuVideoFrame> = None;
        let mut best_frame_ts: Option<i64> = None;
        let t_decode_start = Instant::now();
        let mut decode_count = 0;
        let mut hw_import_failed = false;

        'decode: {
            // First without a packet: the last call may have left frames, and the decoder can refuse packets
            // until they're taken
            let stream_index = self.stream_index;
            let packets = input.packets().filter(|(stream, _)| stream.index() == stream_index);
            for packet in std::iter::once(None).chain(packets.map(|(_, packet)| Some(packet))) {
                {
                    if let Some(packet) = packet {
                        decoder.send_packet(&packet)
                            .map_err(|e| e.to_string())?;
                    }

                    let mut frame = ffmpeg::util::frame::Video::empty();
                    while decoder.receive_frame(&mut frame).is_ok() {
                        decode_count += 1;
                        match process_decoded_video_frame(
                            &mut frame, decoder, gpu_out, frame_ts, self.importer.as_ref(),
                            &mut best_frame, &mut best_gpu, &mut best_frame_ts, &mut self.last_decoded_ts,
                        )? {
                            FrameOutcome::Continue => {}
                            FrameOutcome::ReachedTarget => break 'decode,
                            FrameOutcome::HwImportFailed => {
                                self.hw_failed = true;
                                hw_import_failed = true;
                                break 'decode;
                            }
                        }
                    }
                }
            }

            // Flush: the codec may still hold buffered frames (B-frame reorder delay) past the
            // last packet. Drain them so requesting the final frame(s) of a clip — scrubbing to
            // the end or exporting the tail — doesn't fail with "Failed to decode frame".
            if !hw_import_failed {
                let _ = decoder.send_eof();
                let mut frame = ffmpeg::util::frame::Video::empty();
                while decoder.receive_frame(&mut frame).is_ok() {
                    decode_count += 1;
                    match process_decoded_video_frame(
                        &mut frame, decoder, gpu_out, frame_ts, self.importer.as_ref(),
                        &mut best_frame, &mut best_gpu, &mut best_frame_ts, &mut self.last_decoded_ts,
                    )? {
                        FrameOutcome::Continue => {}
                        FrameOutcome::ReachedTarget => break 'decode,
                        FrameOutcome::HwImportFailed => {
                            self.hw_failed = true;
                            hw_import_failed = true;
                            break 'decode;
                        }
                    }
                }
            }
        }

        let t_scale_start = Instant::now();
        let best_frame_data = match best_frame {
            Some(frame) if !hw_import_failed => Some(convert_frame(
                &frame, hw, out_w, out_h, self.turns, &mut self.scaler,
                #[cfg(any(target_os = "macos", target_os = "ios"))] &mut self.converter,
            )?),
            _ => None,
        };
        let scale_time_ms = t_scale_start.elapsed().as_millis();

        if video_debug() {
            let total_time = t_start.elapsed().as_millis();
            let decode_time = t_decode_start.elapsed().as_millis();
            eprintln!("[Video Timing] ts={:.3}s | Decoded {} frames in {}ms | Scale: {}ms | Total: {}ms | {}",
                timestamp, decode_count, decode_time, scale_time_ms, total_time, if hw { "hw" } else { "sw" });
        }

        // Reached the target, EOF, or HW import failed mid-stream.
        if hw_import_failed {
            self.decoder = None; // force a software rebuild next call (decoder borrow ended here)
            self.input = None;
            return Err("hardware frame import failed; retrying software".to_string());
        }
        // Return the closest frame we found, if any.
        if gpu_out {
            if let Some(gpu) = best_gpu.take() {
                self.last_ok = true;
                return Ok(DecodedFrame::Gpu(gpu));
            }
        } else if let Some(data) = best_frame_data {
            self.last_ok = true;
            return Ok(DecodedFrame::Cpu { rgba: data, width: out_w, height: out_h });
        }

        eprintln!("[Video Decoder] ERROR: Failed to decode frame for timestamp {}", timestamp);
        Err("Failed to decode frame".to_string())
    }
}

/// Generate timeline thumbnails for a video using a **dedicated** decoder that
/// is independent of any shared playback decoder — so thumbnail work never holds
/// a lock the UI/playback needs.
///
/// Thumbnails are sampled at keyframes ~`interval_secs` apart. Decoding at a
/// keyframe is cheap (≈one frame) versus decoding forward to an arbitrary
/// timestamp (the whole GOP). Frames are decoded directly at `thumb_width` (so
/// `get_thumbnail_at`'s 128-wide assumption holds) and tightly packed RGBA is
/// handed to `on_thumb` as `(timestamp_secs, data)`.
pub fn generate_keyframe_thumbnails(
    source: VideoSource,
    interval_secs: f64,
    thumb_width: u32,
    mut should_skip: impl FnMut(f64) -> bool,
    mut on_thumb: impl FnMut(f64, Arc<Vec<u8>>),
) -> Result<(), String> {
    // Own decoder at thumbnail resolution; builds its own keyframe index. The
    // large max-height lets width be the constraining dimension, so output width
    // is exactly `thumb_width`.
    let mut decoder = VideoDecoder::new(
        source,
        Some(thumb_width),
        Some(100_000),
        true, // build keyframe index (needed to sample at keyframes)
    )?;

    let keyframe_secs: Vec<f64> = decoder
        .keyframe_positions
        .iter()
        .map(|&ts| ts as f64 * decoder.time_base)
        .collect();

    let mut last_emitted = f64::NEG_INFINITY;
    for ks in keyframe_secs {
        if ks - last_emitted < interval_secs {
            continue;
        }
        // This keyframe is a target slot; advance regardless of skip so the chosen
        // slots are deterministic (lets a resumed pass target the same timestamps).
        last_emitted = ks;
        // Skip slots already covered (resume after a partial save / dedup).
        if should_skip(ks) {
            continue;
        }
        // Decode at the thumbnail width (large height so width is the constraint), capped to native.
        // Thumbnail decoders are always software (no hardware importer).
        if let Ok(DecodedFrame::Cpu { rgba, width, height }) = decoder.get_frame(ks, thumb_width, 100_000, false) {
            // `capped_output` never upscales, so a source narrower than `thumb_width` decodes
            // smaller — but `get_thumbnail_at` reconstructs height assuming an exact `thumb_width`.
            // Force the exact width here (rare path) so that assumption holds and the thumbnail
            // isn't shown stretched.
            let data = if width == thumb_width || width == 0 || height == 0 {
                rgba
            } else {
                let new_h = ((thumb_width as u64 * height as u64) / width as u64).max(1) as u32;
                match image::RgbaImage::from_raw(width, height, rgba) {
                    Some(img) => image::imageops::resize(
                        &img, thumb_width, new_h, image::imageops::FilterType::Triangle,
                    ).into_raw(),
                    None => continue,
                }
            };
            on_thumb(ks, Arc::new(data));
        }
    }
    Ok(())
}

/// Probe video file for metadata without creating a full decoder
pub fn probe_video(source: &VideoSource) -> Result<VideoMetadata, String> {
    init_ffmpeg()?;

    let mut owned = source.open()?;
    let input = owned.get();

    let video_stream = input.streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or("No video stream found")?;

    let context_decoder = ffmpeg::codec::context::Context::from_parameters(
        video_stream.parameters()
    ).map_err(|e| e.to_string())?;

    let decoder = context_decoder.decoder().video()
        .map_err(|e| e.to_string())?;

    let (mut width, mut height) = (decoder.width(), decoder.height());
    if quarter_turns(&video_stream) % 2 == 1 {
        std::mem::swap(&mut width, &mut height);
    }
    let time_base = f64::from(video_stream.time_base());

    // Try to get duration from stream, fallback to container
    let duration = if video_stream.duration() > 0 {
        video_stream.duration() as f64 * time_base
    } else if input.duration() > 0 {
        input.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
    } else {
        // If no duration available, estimate from frame count and fps
        let fps = f64::from(video_stream.avg_frame_rate());
        if video_stream.frames() > 0 && fps > 0.0 {
            video_stream.frames() as f64 / fps
        } else {
            0.0 // Unknown duration
        }
    };

    let fps = f64::from(video_stream.avg_frame_rate());

    // Check for audio stream
    let has_audio = input.streams()
        .best(ffmpeg::media::Type::Audio)
        .is_some();

    Ok(VideoMetadata {
        width,
        height,
        fps,
        duration,
        has_audio,
    })
}

/// A single decoded video frame with RGBA data
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// CPU-decoded sRGB RGBA8 (software path). Empty when `gpu` is `Some`.
    pub rgba_data: Arc<Vec<u8>>,
    /// Hardware-decoded frame living on the GPU (NV12 plane textures). When `Some`, the compositor
    /// samples it directly and `rgba_data` is empty.
    pub gpu: Option<GpuVideoFrame>,
    pub timestamp: f64,
}

/// A hardware-decoded video frame on the GPU: two NV12 plane textures (Y = R8, UV = RG8) imported
/// from a VAAPI DMA-BUF on the editor's shared wgpu device. The compositor samples these directly
/// (NV12→RGB), no CPU copy.
#[derive(Clone, Debug)]
pub struct GpuVideoFrame {
    pub y: Arc<wgpu::Texture>,
    pub uv: Arc<wgpu::Texture>,
    pub width: u32,
    pub height: u32,
    /// Source YUV range: true = full/PC (0–255), false = limited/TV (16–235). Drives the NV12→RGB
    /// offset/scale in the compositor.
    pub full_range: bool,
    /// Y'CbCr→R'G'B' matrix coefficients derived from the frame's colorspace (BT.709/601/2020),
    /// so SD (BT.601) and HD/UHD clips each convert correctly: `[Cr→R, Cb→G, Cr→G, Cb→B]`.
    ///   R = Y + c[0]·Cr,  G = Y + c[1]·Cb + c[2]·Cr,  B = Y + c[3]·Cb
    pub coeffs: [f32; 4],
    /// Opto-electronic transfer of the encoded R'G'B' — the compositor applies the matching EOTF to
    /// reach scene-linear (graphics white = 1.0). HDR (PQ/HLG) values exceed 1.0.
    pub transfer: VideoTransfer,
    /// Colour primaries; BT.2020 is gamut-mapped to the compositor's BT.709 space in linear light.
    pub primaries: VideoPrimaries,
}

/// Transfer characteristic of a decoded video frame (selects the EOTF in the NV12→linear pass).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoTransfer {
    /// SDR gamma (BT.709/sRGB/601/gamma22) — approximated by the sRGB EOTF.
    Gamma,
    /// SMPTE ST 2084 (PQ) — absolute, normalized so 203 nits (graphics white) = 1.0.
    Pq,
    /// ARIB STD-B67 (HLG) — scene-referred, normalized so reference white ≈ 1.0.
    Hlg,
}

/// Colour primaries of a decoded video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPrimaries {
    /// BT.709 / sRGB (also used for BT.601, whose primaries differ only slightly).
    Bt709,
    /// BT.2020 (wide gamut) — converted to BT.709 in linear light by the compositor.
    Bt2020,
}

/// Y'CbCr→R'G'B' matrix coefficients (`[Cr→R, Cb→G, Cr→G, Cb→B]`) from the luma weights `kr`/`kb`
/// (`kg = 1−kr−kb`). BT.709 → `[1.5748, −0.1873, −0.4681, 1.8556]`.
pub fn ycbcr_coeffs(kr: f32, kb: f32) -> [f32; 4] {
    let kg = 1.0 - kr - kb;
    [
        2.0 * (1.0 - kr),
        -2.0 * kb * (1.0 - kb) / kg,
        -2.0 * kr * (1.0 - kr) / kg,
        2.0 * (1.0 - kb),
    ]
}

/// Imports a decoded VAAPI surface (a `*mut AVFrame`, passed as an opaque pointer so core needn't
/// reference the GPU crate's ffmpeg-sys types) into [`GpuVideoFrame`] textures on the shared device.
/// Implemented by the editor; `gpu-video-encoder` does the actual DMA-BUF import.
pub trait HwVideoImporter: Send + Sync {
    /// # Safety
    /// `av_frame` must be a valid `*mut ffmpeg_sys_next::AVFrame` holding a VAAPI surface.
    unsafe fn import(&self, av_frame: *mut std::ffi::c_void) -> Option<GpuVideoFrame>;
}

/// Opaque handle to the FFmpeg VAAPI hardware device (`*mut AVBufferRef`), created by the editor and
/// handed to core so decoders can attach it as `hw_device_ctx`. Core never frees it (the editor owns
/// it for the app's lifetime).
#[derive(Clone, Copy)]
pub struct HwDeviceHandle(pub *mut std::ffi::c_void);
// SAFETY: the pointer is an AVBufferRef whose refcount is managed by FFmpeg; we only `av_buffer_ref`
// it (atomic) and never free it, so sharing the handle across threads is sound.
unsafe impl Send for HwDeviceHandle {}
unsafe impl Sync for HwDeviceHandle {}

/// Approximate resident bytes of a cached frame for the byte budget: the CPU RGBA buffer, or for a
/// GPU (NV12) frame ~`w*h*3/2` of VRAM, so GPU frames stay bounded too.
fn frame_cache_bytes(frame: &VideoFrame) -> usize {
    if frame.gpu.is_some() {
        (frame.width as usize * frame.height as usize * 3) / 2
    } else {
        frame.rgba_data.len()
    }
}

/// When to file the picture of a video that hasn't arrived among its thumbnails: before the start, so that
/// it isn't taken for one of the video's own
pub const PLACEHOLDER_TIME: f64 = -1.0;

struct Placeholder {
    /// How much has arrived, from 0 to 1, or `None` if it isn't being loaded
    progress: Option<f32>,
    /// What to show meanwhile
    frame: Option<Arc<VideoFrame>>,
}

/// Manages video decoders and frame caching for multiple video clips
pub struct VideoManager {
    /// Pool of video decoders, one per clip
    decoders: HashMap<Uuid, Arc<Mutex<VideoDecoder>>>,

    /// Frame cache: (clip_id, timestamp_ms) -> frame. Stores decoded RGBA for
    /// zero-copy rendering. Bounded by a **byte budget** (not a frame count, which
    /// would be unsafe across resolutions — a 4K frame is ~33MB vs ~2MB at 800x600)
    /// so playback of arbitrarily long video never grows unbounded.
    frame_cache: LruCache<(Uuid, i64, u32, u32, bool), Arc<VideoFrame>>,
    /// Running total of bytes held in `frame_cache` (sum of each frame's RGBA len),
    /// kept in sync on insert/evict/remove so eviction is O(1) per frame.
    frame_cache_bytes: usize,

    /// Thumbnail cache: clip_id -> Vec of (timestamp, rgba_data)
    /// Low-resolution (64px width) thumbnails for scrubbing
    thumbnail_cache: HashMap<Uuid, Vec<(f64, Arc<Vec<u8>>)>>,

    /// Clips whose thumbnail generation finished. Only complete sets are worth
    /// persisting — a partial set (saved mid-generation) is dropped so the load
    /// regenerates it fully rather than leaving it permanently incomplete.
    thumbnails_complete: std::collections::HashSet<Uuid>,

    /// Clips whose video hasn't arrived yet
    placeholders: HashMap<Uuid, Placeholder>,


    /// Hardware (VAAPI) decode, injected by the editor once the shared device is up. When set, each
    /// decoder attaches the VAAPI device and imports frames as GPU textures via `hw_importer`.
    hw_device: Option<HwDeviceHandle>,
    hw_importer: Option<Arc<dyn HwVideoImporter>>,
    /// Whether the current render pass can consume GPU textures (preview = true; export = false,
    /// since it composites on a different device → a hardware decoder downloads to CPU instead).
    /// Set by the render caller before each pass.
    render_hardware_ok: bool,
    preview: bool,
}

/// Byte budget for [`VideoManager::frame_cache`] (decoded full-resolution frames).
/// At ~2MB/frame (800x600) this holds ~128 frames; at ~33MB/frame (4K) ~8 — in
/// both cases enough for the current frame plus a scrub window, while bounding RAM.
const FRAME_CACHE_BYTE_BUDGET: usize = if cfg!(any(target_os = "ios", target_os = "android", sailfish)) { 96 } else { 256 } * 1024 * 1024;

/// Round a preview's scale up to one of a few steps, so that zooming doesn't decode the same frame again for
/// every pixel of difference
fn preview_scale(scale: f64) -> f64 {
    2f64.powf((scale.log2() * 2.0 - 1e-6).ceil() / 2.0)
}

impl VideoManager {
    /// Create a new video manager
    pub fn new() -> Self {
        Self {
            decoders: HashMap::new(),
            frame_cache: LruCache::unbounded(),
            frame_cache_bytes: 0,
            thumbnail_cache: HashMap::new(),
            thumbnails_complete: std::collections::HashSet::new(),
            placeholders: HashMap::new(),
            hw_device: None,
            hw_importer: None,
            render_hardware_ok: true,
            preview: false,
        }
    }

    /// Whether frames are for a preview, which can be zoomed, rather than an export, which needs them at
    /// exactly the requested size
    pub fn set_preview(&mut self, preview: bool) {
        self.preview = preview;
    }

    /// Set whether the upcoming render pass can consume GPU video textures (preview = true; export =
    /// false). Call before `render_document_for_compositing`.
    pub fn set_render_hardware_ok(&mut self, ok: bool) {
        self.render_hardware_ok = ok;
    }

    /// Enable hardware (VAAPI) decode for all clips. Injected by the editor once the shared wgpu
    /// device is active; `hw_device` is the FFmpeg VAAPI device and `importer` imports decoded
    /// surfaces as GPU textures on that device. Applies to existing and future decoders. Clears the
    /// frame cache (cached CPU frames would otherwise hide the new GPU frames).
    pub fn set_hardware_decode(&mut self, hw_device: HwDeviceHandle, importer: Arc<dyn HwVideoImporter>) {
        self.hw_device = Some(hw_device);
        self.hw_importer = Some(Arc::clone(&importer));
        for dec in self.decoders.values() {
            if let Ok(mut d) = dec.lock() {
                d.set_hardware(hw_device, Arc::clone(&importer));
            }
        }
        self.frame_cache.clear();
        self.frame_cache_bytes = 0;
    }

    /// Load a video file and create a decoder for it
    ///
    /// `target_width` and `target_height` specify the maximum dimensions
    /// for decoded frames. Video will be scaled down if larger.
    ///
    /// The keyframe index is NOT built during this call — scan it off-thread via
    /// [`VideoDecoder::scan_keyframes`] and store it with
    /// [`VideoDecoder::set_keyframe_index`] so the slow scan never blocks playback.
    pub fn load_video(
        &mut self,
        clip_id: Uuid,
        source: VideoSource,
        target_width: u32,
        target_height: u32,
    ) -> Result<VideoMetadata, String> {
        // First probe the video for metadata
        let metadata = probe_video(&source)?;

        // Create decoder with target dimensions, without building keyframe index
        let mut decoder = VideoDecoder::new(
            source,
            Some(target_width),
            Some(target_height),
            false, // Don't build keyframe index synchronously
        )?;

        // Inherit hardware decode if the manager has it configured.
        if let (Some(hw), Some(imp)) = (self.hw_device, &self.hw_importer) {
            decoder.set_hardware(hw, Arc::clone(imp));
        }

        // Store decoder in pool
        self.decoders.insert(clip_id, Arc::new(Mutex::new(decoder)));

        Ok(metadata)
    }

    /// Projects saved before videos were turned the right way up have clips with the size of the
    /// sideways video, and may have turned them by hand. Keep those as they were.
    pub fn match_saved_size(&mut self, clip_id: &Uuid, width: u32, height: u32) {
        let Some(mut decoder) = self.decoders.get(clip_id).and_then(|d| d.lock().ok()) else { return };
        if decoder.turns % 2 == 1 && width != height && (width, height) == (decoder.native_height, decoder.native_width) {
            decoder.turns = 0;
            (decoder.native_width, decoder.native_height) = (width, height);
        }
    }

    /// Get a decoded frame for a specific clip at a specific timestamp
    ///
    /// Returns None if the clip is not loaded or decoding fails. Frames are cached.
    /// Whether a hardware decoder returns a GPU texture or downloads to CPU RGBA depends on
    /// [`set_render_hardware_ok`](Self::set_render_hardware_ok), set per render pass (true for the
    /// preview, false for export, which composites on a different device).
    pub fn get_frame(&mut self, clip_id: &Uuid, timestamp: f64, target_w: u32, target_h: u32) -> Option<Arc<VideoFrame>> {
        // Whether this pass wants (and can produce) a GPU frame. Gated on HW being configured at all
        // so that with software-only decode preview and export share one cache entry (no double-cache).
        let want_gpu = self.render_hardware_ok && self.hw_device.is_some();
        self.get_frame_inner(clip_id, timestamp, target_w, target_h, want_gpu)
    }

    /// Like [`get_frame`](Self::get_frame) but always returns a CPU (RGBA) frame, ignoring the
    /// render-pass hardware flag. For consumers that need pixel bytes (thumbnails, image readback)
    /// regardless of whether a render pass last enabled GPU frames.
    pub fn get_frame_cpu(&mut self, clip_id: &Uuid, timestamp: f64, target_w: u32, target_h: u32) -> Option<Arc<VideoFrame>> {
        self.get_frame_inner(clip_id, timestamp, target_w, target_h, false)
    }

    fn get_frame_inner(&mut self, clip_id: &Uuid, timestamp: f64, target_w: u32, target_h: u32, want_gpu: bool) -> Option<Arc<VideoFrame>> {
        if let Some(frame) = self.placeholder_frame(clip_id) {
            return Some(frame);
        }

        // Get the decoder for this clip. Clone the Arc so we don't hold a borrow of
        // `self.decoders` across the `&mut self` cache insert below.
        let decoder_arc = Arc::clone(self.decoders.get(clip_id)?);

        // Key the cache on the video FRAME INDEX, not milliseconds. A UI that refreshes finer than
        // the video frame rate (e.g. a 60 Hz canvas on a 30 fps clip) would otherwise miss the cache
        // on every sub-frame request and decode the NEXT frame each time — advancing the video faster
        // than the clock (it plays sped-up). Rounding to round(ts·fps) maps all requests within one
        // frame to a single entry, so each frame is decoded exactly once.
        let (fps, native_w, native_h) = {
            let decoder = decoder_arc.lock().ok()?;
            (decoder.fps, decoder.native_width, decoder.native_height)
        };
        let (target_w, target_h) = if self.preview && native_w > 0 && native_h > 0 {
            let scale = (target_w as f64 / native_w as f64).min(target_h as f64 / native_h as f64);
            let scale = preview_scale(scale.max(1e-3)).min(1.0);
            ((native_w as f64 * scale).ceil() as u32, (native_h as f64 * scale).ceil() as u32)
        } else {
            (target_w, target_h)
        };
        let frame_index = if fps > 0.0 { (timestamp * fps).round() as i64 } else { (timestamp * 1000.0) as i64 };
        // The key also includes (target size, want_gpu): preview (GPU, preview res) and export
        // (CPU, export res) request the same clip/time and must not collide or cross representation.
        let cache_key = (*clip_id, frame_index, target_w, target_h, want_gpu);

        // Check frame cache first
        if let Some(cached_frame) = self.frame_cache.get(&cache_key) {
            return Some(Arc::clone(cached_frame));
        }

        let mut decoder = decoder_arc.lock().ok()?;

        // Decode the frame at the requested target (capped to native by the decoder).
        let decoded = decoder.get_frame(timestamp, target_w, target_h, want_gpu).ok()?;
        drop(decoder); // release the lock before touching `self`

        // Create VideoFrame and cache it.
        let frame = Arc::new(match decoded {
            DecodedFrame::Cpu { rgba, width, height } => VideoFrame {
                width,
                height,
                rgba_data: Arc::new(rgba),
                gpu: None,
                timestamp,
            },
            DecodedFrame::Gpu(gpu) => VideoFrame {
                width: gpu.width,
                height: gpu.height,
                rgba_data: Arc::new(Vec::new()),
                gpu: Some(gpu),
                timestamp,
            },
        });

        self.cache_frame(cache_key, Arc::clone(&frame));

        Some(frame)
    }

    /// Insert a frame into the byte-budgeted cache, evicting least-recently-used
    /// frames until the total is within [`FRAME_CACHE_BYTE_BUDGET`].
    fn cache_frame(&mut self, key: (Uuid, i64, u32, u32, bool), frame: Arc<VideoFrame>) {
        let bytes = frame_cache_bytes(&frame);
        if let Some(old) = self.frame_cache.put(key, frame) {
            self.frame_cache_bytes = self.frame_cache_bytes.saturating_sub(frame_cache_bytes(&old));
        }
        self.frame_cache_bytes += bytes;
        // Keep at least one frame resident even if it alone exceeds the budget.
        while self.frame_cache_bytes > FRAME_CACHE_BYTE_BUDGET && self.frame_cache.len() > 1 {
            if let Some((_, evicted)) = self.frame_cache.pop_lru() {
                self.frame_cache_bytes = self.frame_cache_bytes.saturating_sub(frame_cache_bytes(&evicted));
            } else {
                break;
            }
        }
    }

    /// Get the decoder Arc for a clip (for external thumbnail generation)
    /// This allows external code to decode frames without holding the VideoManager lock
    pub fn get_decoder(&self, clip_id: &Uuid) -> Option<Arc<Mutex<VideoDecoder>>> {
        self.decoders.get(clip_id).cloned()
    }

    /// Snapshot all cached thumbnails for persistence (clip id -> sorted
    /// (timestamp, rgba) pairs). Cheap: clones the `Arc`s, not the pixel data.
    /// Partial sets are persisted too — pair with [`complete_thumbnail_clips`] so
    /// the load knows which clips still need generation resumed.
    pub fn snapshot_all_thumbnails(&self) -> HashMap<Uuid, Vec<(f64, Arc<Vec<u8>>)>> {
        self.thumbnail_cache.clone()
    }

    /// The set of clips whose thumbnail generation has finished (a full keyframe
    /// pass). A persisted set flagged incomplete is resumed on load.
    pub fn complete_thumbnail_clips(&self) -> std::collections::HashSet<Uuid> {
        self.thumbnails_complete.clone()
    }

    /// Mark a clip's thumbnail generation as complete (called when the background
    /// generator finishes the full keyframe pass).
    pub fn mark_thumbnails_complete(&mut self, clip_id: &Uuid) {
        self.thumbnails_complete.insert(*clip_id);
    }

    /// Whether the clip already has a thumbnail within `tol` seconds of `ts`.
    /// Lets the generator skip keyframes already covered (resume / dedup).
    pub fn has_thumbnail_near(&self, clip_id: &Uuid, ts: f64, tol: f64) -> bool {
        self.thumbnail_cache
            .get(clip_id)
            .map_or(false, |v| v.iter().any(|(t, _)| (t - ts).abs() < tol))
    }

    /// Insert a thumbnail into the cache, keeping it **sorted by timestamp** and
    /// **deduped** (an existing entry at the same timestamp is replaced). Sorted
    /// order is required by `get_thumbnail_at`'s binary search, and dedup makes
    /// concurrent restore + resumed generation idempotent (no double inserts).
    pub fn insert_thumbnail(&mut self, clip_id: &Uuid, timestamp: f64, data: Arc<Vec<u8>>) {
        if let Some(placeholder) = self.placeholders.get_mut(clip_id) {
            placeholder.frame = None;
        }
        let vec = self.thumbnail_cache.entry(*clip_id).or_default();
        match vec.binary_search_by(|(t, _)| {
            t.partial_cmp(&timestamp).unwrap_or(std::cmp::Ordering::Equal)
        }) {
            Ok(i) => vec[i] = (timestamp, data),
            Err(i) => vec.insert(i, (timestamp, data)),
        }
    }

    /// Show a placeholder for this clip until [`unload_video`](Self::unload_video), or update how much of
    /// the video has arrived. `None` means it isn't being loaded.
    pub fn set_placeholder(&mut self, clip_id: Uuid, progress: Option<f32>) {
        self.placeholders.entry(clip_id).or_insert(Placeholder { progress, frame: None }).progress = progress;
    }

    /// If the clip is a placeholder, how much of the video has arrived, or `Some(None)` if it isn't being
    /// loaded
    pub fn placeholder(&self, clip_id: &Uuid) -> Option<Option<f32>> {
        self.placeholders.get(clip_id).map(|p| p.progress)
    }

    /// The video's thumbnail, darkened, or plain grey without one
    fn placeholder_frame(&mut self, clip_id: &Uuid) -> Option<Arc<VideoFrame>> {
        if let Some(frame) = &self.placeholders.get(clip_id)?.frame {
            return Some(frame.clone());
        }
        let (width, height, rgba) = match self.get_thumbnail_at(clip_id, PLACEHOLDER_TIME) {
            Some((_, width, height, rgba)) if height > 0 => {
                let dark = |p: &[u8]| [(p[0] as u16 * 2 / 5) as u8, (p[1] as u16 * 2 / 5) as u8, (p[2] as u16 * 2 / 5) as u8, 255];
                (width, height, rgba.chunks_exact(4).flat_map(dark).collect())
            }
            _ => (2, 2, [44, 44, 48, 255].repeat(4)),
        };
        let frame = Arc::new(VideoFrame { width, height, rgba_data: Arc::new(rgba), gpu: None, timestamp: 0.0 });
        self.placeholders.get_mut(clip_id)?.frame = Some(frame.clone());
        Some(frame)
    }

    /// Get the thumbnail closest to the specified timestamp.
    ///
    /// Returns `(actual_timestamp, width, height, data)` — `actual_timestamp` is
    /// the time of the thumbnail actually chosen (which may differ from the
    /// requested `timestamp`, and changes as closer thumbnails finish generating).
    /// Callers key their GPU texture cache on it so the on-clip strip refreshes as
    /// better thumbnails load instead of freezing on the first one.
    /// Returns None if no thumbnails have been generated for this clip.
    pub fn get_thumbnail_at(&self, clip_id: &Uuid, timestamp: f64) -> Option<(f64, u32, u32, Arc<Vec<u8>>)> {
        let thumbnails = self.thumbnail_cache.get(clip_id)?;

        if thumbnails.is_empty() {
            return None;
        }

        // Binary search for closest thumbnail
        let idx = thumbnails.binary_search_by(|(t, _)| {
            t.partial_cmp(&timestamp).unwrap_or(std::cmp::Ordering::Equal)
        }).unwrap_or_else(|idx| {
            // If exact match not found, pick the closest
            if idx == 0 {
                0
            } else if idx >= thumbnails.len() {
                thumbnails.len() - 1
            } else {
                // Compare distance to previous and next
                let prev_dist = (thumbnails[idx - 1].0 - timestamp).abs();
                let next_dist = (thumbnails[idx].0 - timestamp).abs();
                if prev_dist < next_dist {
                    idx - 1
                } else {
                    idx
                }
            }
        });

        let (actual_ts, rgba_data) = &thumbnails[idx];

        // Return (actual_timestamp, width, height, data)
        // Thumbnails are always 128px width
        let thumb_width = 128;
        let thumb_height = (rgba_data.len() / (thumb_width * 4)) as u32;

        Some((*actual_ts, thumb_width as u32, thumb_height, Arc::clone(rgba_data)))
    }

    /// Remove a video clip and its cached data
    pub fn unload_video(&mut self, clip_id: &Uuid) {
        self.decoders.remove(clip_id);

        // Remove all cached frames for this clip (LruCache has no retain; collect
        // matching keys, then pop each, keeping the byte total in sync).
        let keys: Vec<(Uuid, i64, u32, u32, bool)> = self
            .frame_cache
            .iter()
            .filter(|((id, _, _, _, _), _)| id == clip_id)
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            if let Some(frame) = self.frame_cache.pop(&key) {
                self.frame_cache_bytes = self.frame_cache_bytes.saturating_sub(frame_cache_bytes(&frame));
            }
        }

        self.placeholders.remove(clip_id);

        // Remove thumbnails
        self.thumbnail_cache.remove(clip_id);
        self.thumbnails_complete.remove(clip_id);
    }

    /// Clear all frame caches (useful for memory management)
    pub fn clear_frame_cache(&mut self) {
        self.frame_cache.clear();
        self.frame_cache_bytes = 0;
    }
}

impl Default for VideoManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod turning_tests {
    use super::*;

    #[test]
    fn rgba_is_turned_clockwise() {
        // 1 2 3
        // 4 5 6
        let image: Vec<u8> = (1..=6).flat_map(|n| [n; 4]).collect();
        let turned = |turns| turn_rgba(image.clone(), 3, 2, turns).chunks(4).map(|p| p[0]).collect::<Vec<_>>();
        assert_eq!(turned(0), [1, 2, 3, 4, 5, 6]);
        assert_eq!(turned(1), [4, 1, 5, 2, 6, 3]);
        assert_eq!(turned(2), [6, 5, 4, 3, 2, 1]);
        assert_eq!(turned(3), [3, 6, 2, 5, 1, 4]);
    }

    /// A portrait video from a phone: stored sideways, with a note to turn it clockwise
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn a_sideways_video_is_shown_upright() {
        use ffmpeg::ffi::*;
        use ffmpeg::format::Pixel;
        ffmpeg::init().unwrap();
        let path = std::env::temp_dir().join(format!("lb_sideways_{}.mkv", std::process::id()));
        let (w, h) = (64u32, 32u32);

        let codec = ffmpeg::encoder::find(ffmpeg::codec::Id::FFV1).unwrap();
        let mut encoder = ffmpeg::codec::Context::new_with_codec(codec).encoder().video().unwrap();
        encoder.set_width(w);
        encoder.set_height(h);
        encoder.set_format(Pixel::BGRA);
        encoder.set_time_base(ffmpeg::Rational(1, 30));
        encoder.set_frame_rate(Some(ffmpeg::Rational(30, 1)));
        let mut encoder = encoder.open_as(codec).unwrap();
        let mut output = ffmpeg::format::output(&path).unwrap();
        let mut stream = output.add_stream(codec).unwrap();
        stream.set_parameters(&encoder);
        // SAFETY: the stream was just made, and the side data is the size asked for
        unsafe {
            let p = (*stream.as_mut_ptr()).codecpar;
            let data = av_packet_side_data_new(
                &mut (*p).coded_side_data, &mut (*p).nb_coded_side_data,
                AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX, 36, 0,
            );
            av_display_rotation_set((*data).data as *mut i32, 90.0); // clockwise, unlike the getter
        }
        output.write_header().unwrap();
        let stream_time = output.stream(0).unwrap().time_base();
        // Red on the left, which belongs at the top
        for i in 0..5 {
            let mut frame = ffmpeg::frame::Video::new(Pixel::BGRA, w, h);
            let stride = frame.stride(0);
            for (at, pixel) in frame.data_mut(0).chunks_exact_mut(4).enumerate() {
                let left = at * 4 % stride < w as usize * 2;
                pixel.copy_from_slice(if left { &[0, 0, 255, 255] } else { &[255, 0, 0, 255] });
            }
            frame.set_pts(Some(i));
            encoder.send_frame(&frame).unwrap();
            let mut packet = ffmpeg::Packet::empty();
            while encoder.receive_packet(&mut packet).is_ok() {
                packet.set_stream(0);
                packet.rescale_ts(ffmpeg::Rational(1, 30), stream_time);
                packet.write_interleaved(&mut output).unwrap();
            }
        }
        output.write_trailer().unwrap();
        drop(output);

        let source = VideoSource::Path(path.to_string_lossy().into_owned());
        let info = probe_video(&source).unwrap();
        assert_eq!((info.width, info.height), (h, w));
        let mut manager = VideoManager::new();
        let id = Uuid::new_v4();
        manager.load_video(id, source, 1000, 1000).unwrap();
        let frame = manager.get_frame(&id, 0.0, 1000, 1000).unwrap();
        assert_eq!((frame.width, frame.height), (h, w));
        let pixel = |x: u32, y: u32| &frame.rgba_data[((y * h + x) * 4) as usize..][..3];
        assert_eq!((pixel(16, 5), pixel(16, 60)), (&[255u8, 0, 0][..], &[0u8, 0, 255][..]));

        // A project saved with it sideways keeps it that way
        manager.match_saved_size(&id, w, h);
        manager.clear_frame_cache();
        let frame = manager.get_frame(&id, 0.0, 1000, 1000).unwrap();
        assert_eq!((frame.width, frame.height), (w, h));
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod placeholder_tests {
    use super::*;

    #[test]
    fn a_clip_without_its_video_shows_a_dark_picture_of_it() {
        let mut manager = VideoManager::new();
        let id = Uuid::new_v4();
        assert!(manager.get_frame(&id, 1.0, 100, 100).is_none());

        manager.set_placeholder(id, Some(0.25));
        assert_eq!(manager.placeholder(&id), Some(Some(0.25)));
        assert_eq!(manager.get_frame(&id, 1.0, 100, 100).unwrap().rgba_data[..4], [44, 44, 48, 255]);

        manager.insert_thumbnail(&id, PLACEHOLDER_TIME, Arc::new([200, 100, 50, 255].repeat(128 * 72)));
        let frame = manager.get_frame(&id, 1.0, 100, 100).unwrap();
        assert_eq!((frame.width, frame.height), (128, 72));
        assert_eq!(frame.rgba_data[..4], [80, 40, 20, 255]);

        manager.unload_video(&id);
        assert_eq!(manager.placeholder(&id), None);
        assert!(manager.get_thumbnail_at(&id, 0.0).is_none());
    }

    #[test]
    fn placed_clips_keep_their_size_when_the_video_arrives() {
        let mut clip = crate::clip::VideoClip::new("a", "", 1920.0, 1080.0, 10.0, 30.0);
        clip.waiting_for = Some("somewhere".into());
        assert_eq!(clip.arrived("a.mov".into(), 3840.0, 2160.0, 10.02, 60.0), (0.5, 0.5));
        assert_eq!((clip.width, clip.duration, clip.waiting_for), (3840.0, 10.02, None));
    }
}

#[cfg(test)]
mod speed_tests {
    use super::*;

    /// LB_TEST_VIDEO=/path cargo test …: compare decoding with and without the video hardware
    #[test]
    #[ignore]
    fn compare_hardware_and_software() {
        let source = VideoSource::Path(std::env::var("LB_TEST_VIDEO").unwrap());
        for errors in [MAX_APPLE_ERRORS, 0] {
            let mut decoder = VideoDecoder::new(source.clone(), None, None, false).unwrap();
            decoder.apple_errors = errors;
            let start = std::time::Instant::now();
            let mut pixels = Vec::new();
            for frame in 0..50 {
                let DecodedFrame::Cpu { rgba, width, height } = decoder.get_frame(frame as f64 / 30.0, 720, 1280, false).unwrap() else { panic!() };
                assert_eq!(rgba.len(), (width * height * 4) as usize);
                pixels = rgba[..12].to_vec();
            }
            println!("webcam {} ms a frame, errors {}, {:?} ok", start.elapsed().as_millis() / 50, decoder.apple_errors, pixels);
        }
    }
}

#[cfg(test)]
mod preview_size_tests {
    use super::*;

    #[test]
    fn zooming_uses_few_sizes_and_never_too_small() {
        let mut sizes = std::collections::BTreeSet::new();
        for i in 1..=1000 {
            let scale = i as f64 / 1000.0;
            let step = preview_scale(scale);
            assert!(step >= scale * 0.999_99 && step <= scale * 1.415, "{scale} {step}");
            sizes.insert((step * 1e6).round() as i64);
        }
        assert!(sizes.len() <= 21, "{}", sizes.len());
        assert!((preview_scale(0.5) - 0.5).abs() < 1e-9);
    }
}
