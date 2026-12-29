//! Export functionality for audio and video
//!
//! This module provides the export orchestrator and progress tracking
//! for exporting audio and video from the timeline.

pub mod dialog;
pub mod gif_exporter;
pub mod image_exporter;
pub mod video_exporter;
pub mod readback_pipeline;
pub mod perf_metrics;
pub mod cpu_yuv_converter;
pub mod gpu_yuv;
pub mod hdr_frame;

use lightningbeam_core::export::{AudioExportSettings, GifExportSettings, ImageExportSettings, VideoExportSettings, ExportProgress};
use gif_exporter::GifFrameMessage;
use lightningbeam_core::document::Document;
use lightningbeam_core::renderer::ImageCache;
use lightningbeam_core::video::VideoManager;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Message sent from main thread to video encoder thread
enum VideoFrameMessage {
    /// YUV420p frame data with frame number and timestamp (GPU-converted)
    Frame {
        frame_num: usize,
        timestamp: f64,
        y_plane: Vec<u8>,
        u_plane: Vec<u8>,
        v_plane: Vec<u8>,
    },
    /// Signal that all frames have been sent
    Done,
}

/// Video export state for incremental rendering
pub struct VideoExportState {
    /// Current frame number being rendered
    current_frame: usize,
    /// Total number of frames to export
    total_frames: usize,
    /// Start time in seconds
    start_time: f64,
    /// End time in seconds
    #[allow(dead_code)]
    end_time: f64,
    /// Frames per second
    framerate: f64,
    /// Export width in pixels
    width: u32,
    /// Export height in pixels
    height: u32,
    /// HDR output mode — HDR uses a synchronous 10-bit path instead of the async RGBA pipeline.
    hdr: lightningbeam_core::export::HdrExportMode,
    /// How the document is fit into the export frame (stretch/letterbox/crop).
    fit: lightningbeam_core::export::ExportFitMode,
    /// SDR color range: true = full (PC, 0–255), false = limited (TV, 16–235). The YUV
    /// converters and the encoder color tag must agree on this.
    full_range: bool,
    /// Channel to send rendered frames to encoder thread
    frame_tx: Option<Sender<VideoFrameMessage>>,
    /// HDR GPU resources for compositing pipeline (effects, color conversion)
    gpu_resources: Option<video_exporter::ExportGpuResources>,
    /// Async triple-buffered readback pipeline for GPU RGBA frames
    readback_pipeline: Option<readback_pipeline::ReadbackPipeline>,
    /// CPU YUV converter for RGBA→YUV420p conversion
    cpu_yuv_converter: Option<cpu_yuv_converter::CpuYuvConverter>,
    /// ProRes 422 export: forces the CPU (RGBA) readback path and converts to 10-bit 4:2:2 instead
    /// of 8-bit 4:2:0. `true` only for `VideoCodec::ProRes422` (SDR).
    prores: bool,
    /// CPU RGBA→YUV422P10LE converter, used only on the ProRes path.
    cpu_yuv422p10: Option<cpu_yuv_converter::CpuYuv422P10Converter>,
    /// Frames that have been submitted to GPU but not yet encoded
    frames_in_flight: usize,
    /// Next frame number to send to encoder (for ordering)
    next_frame_to_encode: usize,
    /// Performance metrics for instrumentation
    perf_metrics: Option<perf_metrics::ExportMetrics>,
}

/// Zero-copy VAAPI video production: renders each frame to RGBA and hardware-encodes it
/// into a VAAPI surface, all on the encoder's own wgpu device (no readback / swscale).
/// VAAPI is Linux-only, so this and its machinery are `cfg`-gated; other platforms always
/// use the software encoder path.
#[cfg(target_os = "linux")]
struct ZeroCopyVideo {
    encoder: gpu_video_encoder::encoder::ZeroCopyEncoder,
    renderer: vello::Renderer,
    gpu_resources: video_exporter::ExportGpuResources,
    /// Reused RGBA target (RENDER_ATTACHMENT | TEXTURE_BINDING) on the encoder's device.
    rgba: wgpu::Texture,
    /// True when running on the shared device → compositing can consume hardware-decoded GPU frames.
    on_shared_device: bool,
    /// How the document is fit into the export frame (stretch/letterbox/crop).
    fit: lightningbeam_core::export::ExportFitMode,
}

/// State for a single-frame image export (runs on the GPU render thread, one frame per update).
pub struct ImageExportState {
    pub settings: ImageExportSettings,
    pub output_path: PathBuf,
    /// Resolved pixel dimensions (after applying any width/height overrides).
    pub width: u32,
    pub height: u32,
    /// True once rendering has been submitted; the next call reads back and encodes.
    pub rendered: bool,
    /// GPU resources allocated on the first render call.
    pub gpu_resources: Option<video_exporter::ExportGpuResources>,
    /// Output RGBA texture — kept separate from gpu_resources to avoid split-borrow issues.
    pub output_texture: Option<wgpu::Texture>,
    /// View for output_texture.
    pub output_texture_view: Option<wgpu::TextureView>,
    /// Staging buffer for synchronous GPU→CPU readback.
    pub staging_buffer: Option<wgpu::Buffer>,
}

/// Export orchestrator that manages the export process
pub struct ExportOrchestrator {
    /// Channel for receiving progress updates (video or audio-only export)
    progress_rx: Option<Receiver<ExportProgress>>,

    /// Handle to the export thread (video or audio-only export)
    thread_handle: Option<std::thread::JoinHandle<()>>,

    /// Cancel flag
    cancel_flag: Arc<AtomicBool>,

    /// Video export state (if video export is in progress)
    video_state: Option<VideoExportState>,

    /// Parallel audio+video export state
    parallel_export: Option<ParallelExportState>,

    /// Single-frame image export state
    image_state: Option<ImageExportState>,

    /// Animated GIF export state (frames rendered on the UI thread, encoded on `thread_handle`).
    gif_state: Option<GifExportState>,
}

/// State for an in-progress animated GIF export. Frames are rendered + read back on the UI thread
/// (one per `render_next_gif_frame` call) and streamed to the encoder thread over `frame_tx`.
struct GifExportState {
    /// Resolved pixel dimensions (after applying any width/height overrides).
    width: u32,
    height: u32,
    /// Total frames to render.
    total_frames: usize,
    /// Next frame index to render (0-based).
    next_frame: usize,
    /// Document time (seconds) of frame 0.
    start_time: f64,
    /// Seconds between frames (1 / framerate).
    frame_step: f64,
    /// How the document is fit into the export frame.
    fit: lightningbeam_core::export::ExportFitMode,
    /// Preserve alpha as GIF transparency (else the encoder flattens onto black).
    transparency: bool,
    /// GPU resources allocated on the first render call, reused each frame.
    gpu_resources: Option<video_exporter::ExportGpuResources>,
    /// Output RGBA texture (kept separate from gpu_resources to avoid split-borrow issues).
    output_texture: Option<wgpu::Texture>,
    output_texture_view: Option<wgpu::TextureView>,
    /// Staging buffer for synchronous GPU→CPU readback (reused each frame).
    staging_buffer: Option<wgpu::Buffer>,
    /// Sender to the encoder thread; dropped after the final frame to signal completion.
    frame_tx: Option<Sender<GifFrameMessage>>,
}

/// State for parallel audio+video export
struct ParallelExportState {
    /// Video progress channel
    video_progress_rx: Receiver<ExportProgress>,
    /// Audio progress channel
    audio_progress_rx: Receiver<ExportProgress>,
    /// Video encoder thread handle (taken when the mux thread is spawned).
    video_thread: Option<std::thread::JoinHandle<()>>,
    /// Audio export thread handle (taken when the mux thread is spawned).
    audio_thread: Option<std::thread::JoinHandle<()>>,
    /// Temporary video file path
    temp_video_path: PathBuf,
    /// Temporary audio file path
    temp_audio_path: PathBuf,
    /// Final output path
    final_output_path: PathBuf,
    /// Latest video progress
    video_progress: Option<ExportProgress>,
    /// Latest audio progress
    audio_progress: Option<ExportProgress>,
    /// Result channel for the background mux. `Some` once muxing has started; the
    /// mux runs off the UI thread so the app stays responsive during finalization.
    mux_rx: Option<Receiver<Result<(), String>>>,
}

impl ExportOrchestrator {
    /// Create a new export orchestrator
    pub fn new() -> Self {
        Self {
            progress_rx: None,
            thread_handle: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            video_state: None,
            parallel_export: None,
            image_state: None,
            gif_state: None,
        }
    }

    /// Start an audio export in the background
    ///
    /// Returns immediately, spawning a background thread for the export.
    /// Use `poll_progress()` to check the export progress.
    pub fn start_audio_export(
        &mut self,
        settings: AudioExportSettings,
        output_path: PathBuf,
        audio_controller: Arc<std::sync::Mutex<daw_backend::EngineController>>,
    ) {
        println!("🔄 [ORCHESTRATOR] start_audio_export called");

        // Create progress channel
        let (tx, rx) = channel();
        self.progress_rx = Some(rx);

        // Reset cancel flag
        self.cancel_flag.store(false, Ordering::Relaxed);
        let cancel_flag = Arc::clone(&self.cancel_flag);

        println!("🔄 [ORCHESTRATOR] Spawning background thread...");
        // Spawn background thread
        let handle = std::thread::spawn(move || {
            println!("🧵 [EXPORT THREAD] Background thread started!");
            Self::run_audio_export(
                settings,
                output_path,
                audio_controller,
                tx,
                cancel_flag,
            );
            println!("🧵 [EXPORT THREAD] Background thread finished!");
        });

        self.thread_handle = Some(handle);
        println!("🔄 [ORCHESTRATOR] Thread spawned, returning");
    }

    /// Poll for progress updates
    ///
    /// Returns None if no updates are available.
    /// Returns Some(progress) if an update is available.
    ///
    /// For parallel video+audio exports, returns combined progress.
    pub fn poll_progress(&mut self) -> Option<ExportProgress> {
        // Handle parallel video+audio export
        if let Some(ref mut _parallel) = self.parallel_export {
            return self.poll_parallel_progress();
        }

        // Handle single export (audio-only or video-only). Recv into a local first so we can
        // clear the channel on a terminal event without a borrow conflict — that lets
        // `has_pending_progress()` (and thus the UI poll loop) go quiet once the export ends,
        // instead of polling forever. The thread may already be finished here, so we must drain
        // the final Complete/Error from the channel rather than rely on `is_exporting()`.
        let recv = self.progress_rx.as_ref().map(|rx| rx.try_recv());
        match recv {
            Some(Ok(progress)) => {
                println!("📨 [ORCHESTRATOR] Received progress: {:?}", std::mem::discriminant(&progress));
                if matches!(progress, ExportProgress::Complete { .. } | ExportProgress::Error { .. }) {
                    self.progress_rx = None;
                    self.thread_handle = None;
                }
                Some(progress)
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                // Thread gone without a terminal message; stop polling.
                self.progress_rx = None;
                self.thread_handle = None;
                None
            }
            _ => None, // Empty, or no channel
        }
    }

    /// Whether the orchestrator still has progress to report (an active export, or an
    /// unconsumed terminal message). Used to gate the UI poll loop so it doesn't run every
    /// repaint forever after an export finishes.
    pub fn has_pending_progress(&self) -> bool {
        self.parallel_export.is_some() || self.image_state.is_some() || self.gif_state.is_some() || self.progress_rx.is_some()
    }

    /// Poll progress for parallel video+audio export
    fn poll_parallel_progress(&mut self) -> Option<ExportProgress> {
        let parallel = self.parallel_export.as_mut()?;

        // Poll video progress
        while let Ok(progress) = parallel.video_progress_rx.try_recv() {
            parallel.video_progress = Some(progress);
        }

        // Poll audio progress
        while let Ok(progress) = parallel.audio_progress_rx.try_recv() {
            parallel.audio_progress = Some(progress);
        }

        // If a background mux is already running, poll it without blocking the UI.
        if parallel.mux_rx.is_some() {
            match parallel.mux_rx.as_ref().unwrap().try_recv() {
                Ok(Ok(())) => {
                    println!("✅ [MUX] Muxing complete, cleaning up temp files");
                    let state = self.parallel_export.take().unwrap();
                    std::fs::remove_file(&state.temp_video_path).ok();
                    std::fs::remove_file(&state.temp_audio_path).ok();
                    return Some(ExportProgress::Complete { output_path: state.final_output_path });
                }
                Ok(Err(err)) => {
                    println!("❌ [MUX] Muxing failed: {}", err);
                    self.parallel_export = None;
                    return Some(ExportProgress::Error { message: format!("Muxing failed: {}", err) });
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Still muxing — keep the UI responsive and show finalizing state.
                    return Some(ExportProgress::Finalizing);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.parallel_export = None;
                    return Some(ExportProgress::Error { message: "Mux thread terminated unexpectedly".to_string() });
                }
            }
        }

        // Check for errors before completion.
        if let Some(ExportProgress::Error { ref message }) = parallel.video_progress {
            return Some(ExportProgress::Error { message: format!("Video: {}", message) });
        }
        if let Some(ExportProgress::Error { ref message }) = parallel.audio_progress {
            return Some(ExportProgress::Error { message: format!("Audio: {}", message) });
        }

        // Both streams done → spawn the mux on a background thread (the previous
        // implementation muxed synchronously here on the UI thread, which froze the
        // app for the whole re-mux pass after progress already hit 100%).
        let video_complete = matches!(parallel.video_progress, Some(ExportProgress::Complete { .. }));
        let audio_complete = matches!(parallel.audio_progress, Some(ExportProgress::Complete { .. }));
        if video_complete && audio_complete {
            println!("🎬🎵 [PARALLEL] Both video and audio complete, starting background mux");
            let video_thread = parallel.video_thread.take();
            let audio_thread = parallel.audio_thread.take();
            let video_path = parallel.temp_video_path.clone();
            let audio_path = parallel.temp_audio_path.clone();
            let output_path = parallel.final_output_path.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // The export threads have signalled Complete; join is near-instant.
                if let Some(t) = video_thread { t.join().ok(); }
                if let Some(t) = audio_thread { t.join().ok(); }
                let result = Self::mux_video_and_audio(&video_path, &audio_path, &output_path);
                tx.send(result).ok();
            });
            parallel.mux_rx = Some(rx);
            return Some(ExportProgress::Finalizing);
        }

        // Return combined progress
        match (&parallel.video_progress, &parallel.audio_progress) {
            (Some(ExportProgress::FrameRendered { frame, total }), _) => {
                Some(ExportProgress::FrameRendered { frame: *frame, total: *total })
            }
            (_, Some(ExportProgress::Started { .. })) |
            (Some(ExportProgress::Started { .. }), _) => {
                Some(ExportProgress::Started { total_frames: 0 })
            }
            _ => None,
        }
    }

    /// Mux video and audio files together using FFmpeg CLI
    ///
    /// # Arguments
    /// * `video_path` - Path to video file (no audio)
    /// * `audio_path` - Path to audio file
    /// * `output_path` - Path for final output file
    ///
    /// # Returns
    /// Ok(()) on success, Err with message on failure
    fn mux_video_and_audio(
        video_path: &PathBuf,
        audio_path: &PathBuf,
        output_path: &PathBuf,
    ) -> Result<(), String> {
        use ffmpeg_next as ffmpeg;

        println!("🎬🎵 [MUX] Muxing video and audio using ffmpeg-next");
        println!("  Video: {:?}", video_path);
        println!("  Audio: {:?}", audio_path);
        println!("  Output: {:?}", output_path);

        // Initialize FFmpeg
        ffmpeg::init().map_err(|e| format!("FFmpeg init failed: {}", e))?;

        // Open input video
        let mut video_input = ffmpeg::format::input(&video_path)
            .map_err(|e| format!("Failed to open video file: {}", e))?;

        // Open input audio
        let mut audio_input = ffmpeg::format::input(&audio_path)
            .map_err(|e| format!("Failed to open audio file: {}", e))?;

        // Create output
        let mut output = ffmpeg::format::output(&output_path)
            .map_err(|e| format!("Failed to create output file: {}", e))?;

        // Find video stream
        let video_stream_index = video_input.streams().best(ffmpeg::media::Type::Video)
            .ok_or("No video stream found")?.index();

        // Find audio stream
        let audio_stream_index = audio_input.streams().best(ffmpeg::media::Type::Audio)
            .ok_or("No audio stream found")?.index();

        // Extract video stream info (do this before adding output streams)
        let video_input_tb = {
            let video_stream = video_input.stream(video_stream_index)
                .ok_or("Failed to get video stream")?;
            let input_tb = video_stream.time_base();
            let codec_id = video_stream.parameters().id();
            let params = video_stream.parameters();

            // Add video stream to output and extract time_base before dropping
            let mut video_out_stream = output.add_stream(ffmpeg::encoder::find(codec_id))
                .map_err(|e| format!("Failed to add video stream: {}", e))?;
            video_out_stream.set_parameters(params);
            // Set time base explicitly (params might not include it, resulting in 0/0)
            video_out_stream.set_time_base(input_tb);

            input_tb
        }; // video_out_stream drops here

        // Extract audio stream info (after video stream is dropped)
        let audio_input_tb = {
            let audio_stream = audio_input.stream(audio_stream_index)
                .ok_or("Failed to get audio stream")?;
            let input_tb = audio_stream.time_base();
            let codec_id = audio_stream.parameters().id();
            let params = audio_stream.parameters();

            // Add audio stream to output and extract time_base before dropping
            let mut audio_out_stream = output.add_stream(ffmpeg::encoder::find(codec_id))
                .map_err(|e| format!("Failed to add audio stream: {}", e))?;
            audio_out_stream.set_parameters(params);
            // Set time base explicitly (params might not include it, resulting in 0/0)
            audio_out_stream.set_time_base(input_tb);

            input_tb
        }; // audio_out_stream drops here

        // Write header
        output.write_header().map_err(|e| format!("Failed to write header: {}", e))?;

        // Only final now: writing the header lets the muxer pick its own (WebM always uses 1/1000)
        let video_output_tb = output.stream(0).ok_or("No output video stream")?.time_base();
        let audio_output_tb = output.stream(1).ok_or("No output audio stream")?.time_base();

        println!("🎬 [MUX] Video stream - Input TB: {}/{}, Output TB: {}/{}",
                 video_input_tb.0, video_input_tb.1, video_output_tb.0, video_output_tb.1);
        println!("🎵 [MUX] Audio stream - Input TB: {}/{}, Output TB: {}/{}",
                 audio_input_tb.0, audio_input_tb.1, audio_output_tb.0, audio_output_tb.1);

        // Stream-merge the two inputs by PTS, writing each packet as it's read —
        // O(1) memory (one pending packet per stream) instead of collecting every
        // packet first, so muxing a long export never grows unbounded.
        let video_idx = video_stream_index;
        let audio_idx = audio_stream_index;
        let mut v_iter = video_input.packets();
        let mut a_iter = audio_input.packets();

        // Pull the next packet belonging to the desired stream from each input.
        let mut next_video = move || -> Option<ffmpeg::Packet> {
            loop {
                match v_iter.next() {
                    Some((stream, packet)) => {
                        if stream.index() == video_idx {
                            return Some(packet);
                        }
                    }
                    None => return None,
                }
            }
        };
        let mut next_audio = move || -> Option<ffmpeg::Packet> {
            loop {
                match a_iter.next() {
                    Some((stream, packet)) => {
                        if stream.index() == audio_idx {
                            return Some(packet);
                        }
                    }
                    None => return None,
                }
            }
        };

        let mut pending_v = next_video();
        let mut pending_a = next_audio();
        let mut v_count = 0usize;
        let mut a_count = 0usize;
        let mut log_count = 0;

        loop {
            // Write whichever pending packet has the earlier PTS (in a common
            // microsecond base); when one stream is exhausted, drain the other.
            let write_video = match (&pending_v, &pending_a) {
                (None, None) => break,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(v), Some(a)) => {
                    let v_us = v.pts().unwrap_or(0) * 1_000_000 * video_input_tb.0 as i64
                        / video_input_tb.1 as i64;
                    let a_us = a.pts().unwrap_or(0) * 1_000_000 * audio_input_tb.0 as i64
                        / audio_input_tb.1 as i64;
                    v_us <= a_us
                }
            };

            if write_video {
                let mut packet = pending_v.take().unwrap();
                packet.set_stream(0);
                packet.rescale_ts(video_input_tb, video_output_tb);
                if log_count < 10 {
                    println!("🎬 [MUX] Writing V packet - PTS={:?}, DTS={:?}", packet.pts(), packet.dts());
                    log_count += 1;
                }
                packet.write_interleaved(&mut output)
                    .map_err(|e| format!("Failed to write video packet: {}", e))?;
                v_count += 1;
                pending_v = next_video();
            } else {
                let mut packet = pending_a.take().unwrap();
                packet.set_stream(1);
                packet.rescale_ts(audio_input_tb, audio_output_tb);
                if log_count < 10 {
                    println!("🎵 [MUX] Writing A packet - PTS={:?}, DTS={:?}", packet.pts(), packet.dts());
                    log_count += 1;
                }
                packet.write_interleaved(&mut output)
                    .map_err(|e| format!("Failed to write audio packet: {}", e))?;
                a_count += 1;
                pending_a = next_audio();
            }
        }

        println!("🎬 [MUX] Wrote {} video packets, {} audio packets", v_count, a_count);

        // Write trailer
        output.write_trailer().map_err(|e| format!("Failed to write trailer: {}", e))?;

        println!("✅ [MUX] Muxing completed successfully");
        Ok(())
    }

    /// Cancel the current export
    pub fn cancel(&mut self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        // Tear down so `is_exporting()` goes false and the UI can drop the progress dialog.
        // The background threads observe the cancel flag and exit on their own; we detach their
        // handles here rather than joining (joining would block the UI). Partial temp files are
        // removed — any still-open encoder fd just writes to the unlinked inode, which is freed
        // on close.
        if let Some(parallel) = self.parallel_export.take() {
            std::fs::remove_file(&parallel.temp_video_path).ok();
            std::fs::remove_file(&parallel.temp_audio_path).ok();
        }
        self.video_state = None;
        self.image_state = None;
        // Dropping gif_state drops its frame sender, unblocking the encoder thread's recv() so it
        // observes the cancel flag, removes the partial file, and exits.
        self.gif_state = None;
        self.progress_rx = None;
        self.thread_handle = None;
    }

    /// Check if an export is in progress
    pub fn is_exporting(&self) -> bool {
        if self.parallel_export.is_some() { return true; }
        if self.image_state.is_some()     { return true; }
        if self.gif_state.is_some()       { return true; }
        if let Some(handle) = &self.thread_handle {
            !handle.is_finished()
        } else {
            false
        }
    }

    /// Enqueue a single-frame image export.  Call `render_image_frame()` from the
    /// egui update loop (where the wgpu device/queue are available) to complete it.
    pub fn start_image_export(
        &mut self,
        settings: ImageExportSettings,
        output_path: PathBuf,
        doc_width: u32,
        doc_height: u32,
    ) {
        self.cancel_flag.store(false, Ordering::Relaxed);
        let width  = settings.width.unwrap_or(doc_width).max(1);
        let height = settings.height.unwrap_or(doc_height).max(1);
        self.image_state = Some(ImageExportState {
            settings,
            output_path,
            width,
            height,
            rendered: false,
            gpu_resources: None,
            output_texture: None,
            output_texture_view: None,
            staging_buffer: None,
        });
    }

    /// Drive the single-frame image export.  Returns `Ok(true)` when done (success or
    /// cancelled), `Ok(false)` if another call is needed next frame.
    pub fn render_image_frame(
        &mut self,
        document: &mut Document,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut vello::Renderer,
        image_cache: &mut ImageCache,
        video_manager: &Arc<std::sync::Mutex<VideoManager>>,
        floating_selection: Option<&lightningbeam_core::selection::RasterFloatingSelection>,
        raster_store: Option<&lightningbeam_core::raster_store::RasterStore>,
    ) -> Result<bool, String> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            self.image_state = None;
            return Ok(true);
        }

        let state = match self.image_state.as_mut() {
            Some(s) => s,
            None    => return Ok(true),
        };

        if !state.rendered {
            // ── First call: render the frame to the GPU output texture ────────
            let w = state.width;
            let h = state.height;
            let fit = state.settings.fit;

            if state.gpu_resources.is_none() {
                state.gpu_resources = Some(video_exporter::ExportGpuResources::new(device, w, h));
            }
            if state.output_texture.is_none() {
                let tex = device.create_texture(&wgpu::TextureDescriptor {
                    label:              Some("image_export_output"),
                    size:               wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count:    1,
                    sample_count:       1,
                    dimension:          wgpu::TextureDimension::D2,
                    format:             wgpu::TextureFormat::Rgba8Unorm,
                    usage:              wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats:       &[],
                });
                state.output_texture_view = Some(tex.create_view(&wgpu::TextureViewDescriptor::default()));
                state.output_texture = Some(tex);
            }

            // Borrow separately to avoid a split-borrow conflict (gpu mutably, view immutably).
            let gpu = state.gpu_resources.as_mut().unwrap();
            let output_view = state.output_texture_view.as_ref().unwrap();

            let encoder = video_exporter::render_frame_to_gpu_rgba(
                document,
                state.settings.time,
                w, h,
                device, queue, renderer, image_cache, video_manager,
                gpu,
                output_view,
                floating_selection,
                state.settings.allow_transparency,
                raster_store,
                true, // image export composites on the shared device
                fit,
            )?;
            queue.submit(Some(encoder.finish()));

            // Create a staging buffer for synchronous readback.
            // wgpu requires bytes_per_row to be a multiple of 256.
            let align        = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let bytes_per_row = (w * 4 + align - 1) / align * align;
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label:              Some("image_export_staging"),
                size:               (bytes_per_row * h) as u64,
                usage:              wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });

            let mut copy_enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("image_export_copy"),
            });
            let output_tex = state.output_texture.as_ref().unwrap();
            copy_enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture:   output_tex,
                    mip_level: 0,
                    origin:    wgpu::Origin3d::ZERO,
                    aspect:    wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset:         0,
                        bytes_per_row:  Some(bytes_per_row),
                        rows_per_image: Some(h),
                    },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
            queue.submit(Some(copy_enc.finish()));

            state.staging_buffer = Some(staging);
            state.rendered       = true;
            return Ok(false); // Come back next frame to read the result.
        }

        // ── Second call: map the staging buffer, encode, and save ─────────────
        let staging = match state.staging_buffer.as_ref() {
            Some(b) => b,
            None    => { self.image_state = None; return Ok(true); }
        };

        // Map synchronously.
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = device.poll(wgpu::PollType::wait_indefinitely());

        let w = state.width;
        let h = state.height;
        let align        = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let bytes_per_row = (w * 4 + align - 1) / align * align;

        let pixels: Vec<u8> = {
            let mapped = slice.get_mapped_range();
            // Strip row padding: copy only w*4 bytes from each bytes_per_row-wide row.
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for row in 0..h {
                let start = (row * bytes_per_row) as usize;
                out.extend_from_slice(&mapped[start..start + (w * 4) as usize]);
            }
            out
        };
        staging.unmap();

        let result = image_exporter::save_rgba_image(
            &pixels, w, h,
            state.settings.format,
            state.settings.quality,
            state.settings.allow_transparency,
            &state.output_path,
        );

        self.image_state = None;
        result.map(|_| true)
    }

    /// Enqueue an animated GIF export. Spawns the encoder thread now; call `render_next_gif_frame()`
    /// from the egui update loop (where the wgpu device/queue are available) to render + stream each
    /// frame to it.
    pub fn start_gif_export(
        &mut self,
        settings: GifExportSettings,
        output_path: PathBuf,
        doc_width: u32,
        doc_height: u32,
    ) {
        self.cancel_flag.store(false, Ordering::Relaxed);

        let width  = settings.width.unwrap_or(doc_width).max(1);
        let height = settings.height.unwrap_or(doc_height).max(1);
        let total_frames = settings.total_frames();
        let delay_ms = settings.frame_delay_ms();
        let frame_step = 1.0 / settings.framerate;

        let (progress_tx, progress_rx) = channel();
        let (frame_tx, frame_rx) = channel();
        self.progress_rx = Some(progress_rx);

        let cancel_flag = Arc::clone(&self.cancel_flag);
        let loop_forever = settings.loop_forever;
        let transparency = settings.transparency;
        let handle = std::thread::spawn(move || {
            gif_exporter::run_gif_encoder(
                frame_rx, output_path, width, height, total_frames, delay_ms,
                loop_forever, transparency, progress_tx, cancel_flag,
            );
        });
        self.thread_handle = Some(handle);

        self.gif_state = Some(GifExportState {
            width,
            height,
            total_frames,
            next_frame: 0,
            start_time: settings.start_time,
            frame_step,
            fit: settings.fit,
            transparency,
            gpu_resources: None,
            output_texture: None,
            output_texture_view: None,
            staging_buffer: None,
            frame_tx: Some(frame_tx),
        });
    }

    /// Drive the animated GIF export: render + read back one frame per call and stream it to the
    /// encoder thread. Returns `Ok(true)` while more frames remain (call again next egui frame),
    /// `Ok(false)` once every frame has been sent (encoding then finishes on the background thread).
    pub fn render_next_gif_frame(
        &mut self,
        document: &mut Document,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut vello::Renderer,
        image_cache: &mut ImageCache,
        video_manager: &Arc<std::sync::Mutex<VideoManager>>,
        raster_store: Option<&lightningbeam_core::raster_store::RasterStore>,
    ) -> Result<bool, String> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            // Dropping frame_tx unblocks the encoder thread's recv() so it can clean up.
            self.gif_state = None;
            return Ok(false);
        }

        let state = match self.gif_state.as_mut() {
            Some(s) => s,
            None    => return Ok(false),
        };

        // All frames sent → drop the sender (signals the encoder to finalize) and finish.
        if state.next_frame >= state.total_frames {
            if let Some(tx) = state.frame_tx.take() {
                let _ = tx.send(GifFrameMessage::Done);
                drop(tx);
            }
            self.gif_state = None;
            return Ok(false);
        }

        let w = state.width;
        let h = state.height;
        let fit = state.fit;
        let timestamp = state.start_time + state.next_frame as f64 * state.frame_step;

        if state.gpu_resources.is_none() {
            state.gpu_resources = Some(video_exporter::ExportGpuResources::new(device, w, h));
        }
        if state.output_texture.is_none() {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label:           Some("gif_export_output"),
                size:            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count:    1,
                dimension:       wgpu::TextureDimension::D2,
                format:          wgpu::TextureFormat::Rgba8Unorm,
                usage:           wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats:    &[],
            });
            state.output_texture_view = Some(tex.create_view(&wgpu::TextureViewDescriptor::default()));
            state.output_texture = Some(tex);
        }

        // Render the frame (transparency preserved through readback; the encoder flattens if needed).
        {
            let gpu = state.gpu_resources.as_mut().unwrap();
            let output_view = state.output_texture_view.as_ref().unwrap();
            let encoder = video_exporter::render_frame_to_gpu_rgba(
                document,
                timestamp,
                w, h,
                device, queue, renderer, image_cache, video_manager,
                gpu,
                output_view,
                None, // no floating raster selection during export
                state.transparency,
                raster_store,
                true, // GIF export composites on the shared device
                fit,
            )?;
            queue.submit(Some(encoder.finish()));
        }

        // Synchronous readback (wgpu requires bytes_per_row aligned to 256).
        let align         = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let bytes_per_row = (w * 4 + align - 1) / align * align;
        if state.staging_buffer.is_none() {
            state.staging_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label:              Some("gif_export_staging"),
                size:               (bytes_per_row * h) as u64,
                usage:              wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }));
        }
        let staging = state.staging_buffer.as_ref().unwrap();

        let mut copy_enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gif_export_copy"),
        });
        let output_tex = state.output_texture.as_ref().unwrap();
        copy_enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture:   output_tex,
                mip_level: 0,
                origin:    wgpu::Origin3d::ZERO,
                aspect:    wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset:         0,
                    bytes_per_row:  Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        queue.submit(Some(copy_enc.finish()));

        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = device.poll(wgpu::PollType::wait_indefinitely());

        let pixels: Vec<u8> = {
            let mapped = slice.get_mapped_range();
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for row in 0..h {
                let start = (row * bytes_per_row) as usize;
                out.extend_from_slice(&mapped[start..start + (w * 4) as usize]);
            }
            out
        };
        staging.unmap();

        let frame_num = state.next_frame;
        if let Some(tx) = state.frame_tx.as_ref() {
            // If the encoder thread died, stop — its dropped receiver returns an error here.
            if tx.send(GifFrameMessage::Frame { frame_num, pixels }).is_err() {
                self.gif_state = None;
                return Ok(false);
            }
        }
        state.next_frame += 1;
        Ok(true)
    }

    /// Wait for the export to complete
    ///
    /// This blocks until the export thread finishes.
    #[allow(dead_code)]
    pub fn wait_for_completion(&mut self) {
        if let Some(handle) = self.thread_handle.take() {
            handle.join().ok();
        }
    }

    /// Run audio export in background thread
    fn run_audio_export(
        settings: AudioExportSettings,
        output_path: PathBuf,
        audio_controller: Arc<std::sync::Mutex<daw_backend::EngineController>>,
        progress_tx: Sender<ExportProgress>,
        cancel_flag: Arc<AtomicBool>,
    ) {
        println!("🧵 [EXPORT THREAD] run_audio_export started");

        // Send start notification with calculated total frames
        let duration = settings.end_time - settings.start_time;
        let total_frames = (duration * settings.sample_rate as f64).round() as usize;
        progress_tx
            .send(ExportProgress::Started { total_frames })
            .ok();
        println!("🧵 [EXPORT THREAD] Sent Started progress");

        // Check for cancellation
        if cancel_flag.load(Ordering::Relaxed) {
            progress_tx
                .send(ExportProgress::Error {
                    message: "Export cancelled by user".to_string(),
                })
                .ok();
            return;
        }

        println!("🧵 [EXPORT THREAD] Starting export for format: {:?}", settings.format);

        // Convert settings to DAW backend format
        let daw_settings = daw_backend::audio::ExportSettings {
            format: match settings.format {
                lightningbeam_core::export::AudioFormat::Wav => daw_backend::audio::ExportFormat::Wav,
                lightningbeam_core::export::AudioFormat::Flac => daw_backend::audio::ExportFormat::Flac,
                lightningbeam_core::export::AudioFormat::Mp3 => daw_backend::audio::ExportFormat::Mp3,
                lightningbeam_core::export::AudioFormat::Aac => daw_backend::audio::ExportFormat::Aac,
                lightningbeam_core::export::AudioFormat::Opus => daw_backend::audio::ExportFormat::Opus,
            },
            sample_rate: settings.sample_rate,
            channels: settings.channels,
            bit_depth: settings.bit_depth,
            mp3_bitrate: settings.bitrate_kbps,
            start_time: daw_backend::Seconds(settings.start_time),
            end_time: daw_backend::Seconds(settings.end_time),
            tempo_map: daw_backend::TempoMap::constant(settings.bpm),
            metadata: settings
                .metadata
                .pairs()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };

        // Use DAW backend export for all formats
        let result = Self::run_daw_backend_export(
            &daw_settings,
            &output_path,
            &audio_controller,
            &cancel_flag,
        );

        println!("🧵 [EXPORT THREAD] Export finished");

        // Send completion or error
        match result {
            Ok(_) => {
                println!("📤 [EXPORT THREAD] Sending Complete event");
                let send_result = progress_tx.send(ExportProgress::Complete {
                    output_path: output_path.clone(),
                });
                println!("📤 [EXPORT THREAD] Complete event sent: {:?}", send_result.is_ok());
            }
            Err(err) => {
                println!("📤 [EXPORT THREAD] Sending Error event: {}", err);
                let send_result = progress_tx.send(ExportProgress::Error { message: err });
                println!("📤 [EXPORT THREAD] Error event sent: {:?}", send_result.is_ok());
            }
        }
    }

    /// Run export using DAW backend (for all formats)
    fn run_daw_backend_export(
        settings: &daw_backend::audio::ExportSettings,
        output_path: &PathBuf,
        audio_controller: &Arc<std::sync::Mutex<daw_backend::EngineController>>,
        cancel_flag: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        println!("🧵 [EXPORT THREAD] Starting DAW backend export...");

        // Start the export (non-blocking - just sends the query)
        {
            let mut controller = audio_controller.lock().unwrap();
            println!("🧵 [EXPORT THREAD] Sending export query...");
            controller.start_export_audio(settings, output_path)?;
            println!("🧵 [EXPORT THREAD] Export query sent, lock released");
        }

        // Poll for completion without holding the lock for extended periods
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err("Export cancelled by user".to_string());
            }

            // Sleep before polling to avoid spinning
            std::thread::sleep(std::time::Duration::from_millis(100));

            // Brief lock to poll for completion
            let poll_result = {
                let mut controller = audio_controller.lock().unwrap();
                controller.poll_export_completion()
            };

            match poll_result {
                Ok(Some(result)) => {
                    println!("🧵 [EXPORT THREAD] DAW backend export completed: {:?}", result.is_ok());
                    return result;
                }
                Ok(None) => {
                    // Still in progress
                }
                Err(e) => {
                    println!("🧵 [EXPORT THREAD] Poll error: {}", e);
                    return Err(e);
                }
            }
        }
    }

    /// Spawn the software video-encoder thread and build its UI-driven export state. Used by every
    /// non-zero-copy path (non-H.264, VAAPI unavailable, or non-Linux platforms). The caller drives
    /// frames into it via `render_next_video_frame()`.
    #[allow(clippy::too_many_arguments)]
    fn spawn_software_video(
        settings: VideoExportSettings,
        output_path: PathBuf,
        frame_rx: Receiver<VideoFrameMessage>,
        frame_tx: Sender<VideoFrameMessage>,
        progress_tx: Sender<ExportProgress>,
        cancel_flag: Arc<AtomicBool>,
        total_frames: usize,
        start_time: f64,
        end_time: f64,
        framerate: f64,
        width: u32,
        height: u32,
    ) -> (std::thread::JoinHandle<()>, VideoExportState) {
        let hdr = settings.hdr;
        let fit = settings.fit;
        let full_range = settings.color_range.is_full();
        let prores = matches!(settings.codec, lightningbeam_core::export::VideoCodec::ProRes422)
            && !hdr.is_hdr();
        let handle = std::thread::spawn(move || {
            Self::run_video_encoder(settings, output_path, frame_rx, progress_tx, cancel_flag, total_frames);
        });
        // GPU resources + readback pipeline init lazily on the first frame (needs device).
        let state = VideoExportState {
            current_frame: 0,
            total_frames,
            start_time,
            end_time,
            framerate,
            width,
            height,
            hdr,
            fit,
            full_range,
            frame_tx: Some(frame_tx),
            gpu_resources: None,
            readback_pipeline: None,
            cpu_yuv_converter: None,
            prores,
            cpu_yuv422p10: None,
            frames_in_flight: 0,
            next_frame_to_encode: 0,
            perf_metrics: Some(perf_metrics::ExportMetrics::new()),
        };
        (handle, state)
    }

    /// Build a zero-copy VAAPI H.264 encoder targeting `output_path` (with its own vello
    /// renderer + GPU resources + RGBA texture on the encoder's device), or `None` when the
    /// codec isn't H.264 or VAAPI / the GPU device is unavailable — in which case the caller
    /// falls back to the software encoder path. Used by both the video-only and video+audio
    /// export entry points. VAAPI is Linux-only, so this whole path is `cfg`-gated.
    #[cfg(target_os = "linux")]
    fn try_build_zero_copy(
        settings: &VideoExportSettings,
        width: u32,
        height: u32,
        framerate: f64,
        output_path: &std::path::Path,
        shared_device: Option<(wgpu::Device, wgpu::Queue, wgpu::Adapter)>,
    ) -> Option<ZeroCopyVideo> {
        // Zero-copy is 8-bit H.264 only; HDR needs the 10-bit HEVC software path.
        if settings.hdr.is_hdr()
            || !matches!(settings.codec, lightningbeam_core::export::VideoCodec::H264)
        {
            return None;
        }
        let bitrate = settings.quality.bitrate_kbps();
        let fr = framerate.round() as i32;
        let full = settings.color_range.is_full();
        println!("🎬 [EXPORT] zero-copy H.264 color range: {} (full_range={})",
            settings.color_range.name(), full);
        let on_shared_device = shared_device.is_some();
        // Prefer the shared device → decode→composite→encode stay GPU-resident on one device.
        // Without it, the encoder builds its own device (decode still downloads to CPU per Step 1's
        // hardware_ok=false on this path).
        let encoder_result = match shared_device {
            Some((device, queue, adapter)) => {
                println!("🎬 [EXPORT] zero-copy on shared device (GPU-resident decode)");
                gpu_video_encoder::encoder::ZeroCopyEncoder::new_on_device(
                    device, queue, adapter, width, height, fr, bitrate, output_path, full,
                )
            }
            None => gpu_video_encoder::encoder::ZeroCopyEncoder::new(
                width, height, fr, bitrate, output_path, full,
            ),
        };
        let encoder = match encoder_result {
            Ok(e) => e,
            Err(e) => {
                println!("🎬 [EXPORT] zero-copy unavailable ({e}); software path");
                return None;
            }
        };
        let renderer = match vello::Renderer::new(
            encoder.device(),
            vello::RendererOptions {
                use_cpu: false,
                antialiasing_support: crate::panes::stage::vello_aa_support(),
                num_init_threads: None,
                pipeline_cache: None,
            },
        ) {
            Ok(r) => r,
            Err(e) => {
                println!("🎬 [EXPORT] zero-copy renderer init failed ({e}); software path");
                return None;
            }
        };
        let gpu_resources = video_exporter::ExportGpuResources::new(encoder.device(), width, height);
        let rgba = encoder.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("zerocopy_export_rgba"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        println!("🎬 [EXPORT] zero-copy VAAPI H.264 enabled");
        Some(ZeroCopyVideo { encoder, renderer, gpu_resources, rgba, on_shared_device, fit: settings.fit })
    }

    /// Start a video export in the background.
    ///
    /// For H.264 with VAAPI available this renders + hardware-encodes on a background thread
    /// (writing `output_path` directly); otherwise it spawns the software encoder thread and the
    /// caller drives frames via `render_next_video_frame()` from the main thread.
    ///
    /// # Arguments
    /// * `settings` - Video export settings
    /// * `output_path` - Output file path
    /// * `document`/`video_manager`/`raster_store`/`container_path` - scene data; the zero-copy
    ///   path snapshots the document and renders off-thread (the UI keeps the live one).
    ///
    /// # Returns
    /// Ok(()) on success, Err on failure
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_video_export(
        &mut self,
        settings: VideoExportSettings,
        output_path: PathBuf,
        document: &Document,
        video_manager: Arc<std::sync::Mutex<VideoManager>>,
        raster_store: lightningbeam_core::raster_store::RasterStore,
        container_path: Option<PathBuf>,
        // The shared VAAPI device, `Some` only when active → zero-copy encode runs on it.
        shared_device: Option<(wgpu::Device, wgpu::Queue, wgpu::Adapter)>,
    ) -> Result<(), String> {
        println!("🎬 [VIDEO EXPORT] Starting video export");

        // Extract values we need before moving settings to thread
        let start_time = settings.start_time;
        let end_time = settings.end_time;
        let framerate = settings.framerate;
        let width = settings.width.unwrap_or(1920);
        let height = settings.height.unwrap_or(1080);
        let duration = end_time - start_time;
        let total_frames = (duration * framerate).ceil() as usize;

        // Create channels
        let (progress_tx, progress_rx) = channel();
        let (frame_tx, frame_rx) = channel();

        self.progress_rx = Some(progress_rx);

        // Reset cancel flag
        self.cancel_flag.store(false, Ordering::Relaxed);
        let cancel_flag = Arc::clone(&self.cancel_flag);

        // Zero-copy VAAPI H.264 (Linux only) writes the final output directly on a background
        // thread (no audio → no mux), reporting through the single-export progress channel. On
        // success it returns here; otherwise we fall through to the software encoder thread.
        #[cfg(target_os = "linux")]
        {
            if let Some(zc) = Self::try_build_zero_copy(&settings, width, height, framerate, &output_path, shared_device) {
                drop(frame_rx);
                let document_snapshot = document.clone();
                let mut image_cache = ImageCache::new();
                image_cache.set_container_path(container_path);
                let handle = std::thread::spawn(move || {
                    Self::run_zerocopy_video_export(
                        zc, document_snapshot, image_cache, video_manager, raster_store,
                        total_frames, start_time, framerate, width, height,
                        output_path, progress_tx, cancel_flag,
                    );
                });
                self.thread_handle = Some(handle);
                self.video_state = None;
                println!("🎬 [VIDEO EXPORT] zero-copy thread spawned");
                return Ok(());
            }
        }
        // Zero-copy isn't used here; the scene-snapshot inputs are Linux-zero-copy-only.
        #[cfg(not(target_os = "linux"))]
        let _ = (document, &video_manager, &raster_store, &container_path);

        let (handle, video_state) = {
            let (h, s) = Self::spawn_software_video(
                settings, output_path, frame_rx, frame_tx, progress_tx, cancel_flag,
                total_frames, start_time, end_time, framerate, width, height,
            );
            (h, Some(s))
        };

        self.thread_handle = Some(handle);
        self.video_state = video_state;

        println!("🎬 [VIDEO EXPORT] Encoder thread spawned, ready for frames");
        Ok(())
    }

    /// Start a video+audio export in parallel
    ///
    /// Exports video and audio simultaneously to temporary files, then muxes them together.
    /// Returns immediately after spawning both threads. Caller must call
    /// `render_next_video_frame()` repeatedly for video rendering.
    ///
    /// # Arguments
    /// * `video_settings` - Video export settings
    /// * `audio_settings` - Audio export settings
    /// * `output_path` - Final output file path
    /// * `audio_controller` - DAW audio controller for audio export
    ///
    /// # Returns
    /// Ok(()) on success, Err on failure
    #[allow(clippy::too_many_arguments)]
    pub fn start_video_with_audio_export(
        &mut self,
        video_settings: VideoExportSettings,
        mut audio_settings: AudioExportSettings,
        output_path: PathBuf,
        audio_controller: Arc<std::sync::Mutex<daw_backend::EngineController>>,
        // For the zero-copy H.264 path the export runs on a background thread, so it needs an
        // owned snapshot of the scene data (the live document/caches stay with the UI thread).
        document: &Document,
        video_manager: Arc<std::sync::Mutex<VideoManager>>,
        raster_store: lightningbeam_core::raster_store::RasterStore,
        container_path: Option<PathBuf>,
        // The shared VAAPI device, `Some` only when active → zero-copy encode runs on it.
        shared_device: Option<(wgpu::Device, wgpu::Queue, wgpu::Adapter)>,
    ) -> Result<(), String> {
        println!("🎬🎵 [PARALLEL EXPORT] Starting parallel video+audio export");

        // The container dictates the soundtrack format, whatever is selected for audio-only export
        audio_settings.format = video_settings.codec.audio_format();
        if audio_settings.format == lightningbeam_core::export::AudioFormat::Opus {
            audio_settings.sample_rate = 48000; // the only full-band rate Opus has
        }
        println!("🎵 [PARALLEL EXPORT] Soundtrack format: {}", audio_settings.format.name());

        // Generate temporary file paths
        let temp_dir = std::env::temp_dir();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Use the codec's real container for the temp video, not a hardcoded .mp4 — VP8 isn't a
        // valid MP4 codec, so an .mp4 temp made `write_header` fail for any VP8+audio export.
        let temp_video_path = temp_dir.join(format!("lightningbeam_video_{}.{}",
            timestamp, video_settings.codec.container_format()));
        let temp_audio_path = temp_dir.join(format!("lightningbeam_audio_{}.{}",
            timestamp,
            match audio_settings.format {
                lightningbeam_core::export::AudioFormat::Wav => "wav",
                lightningbeam_core::export::AudioFormat::Flac => "flac",
                lightningbeam_core::export::AudioFormat::Mp3 => "mp3",
                lightningbeam_core::export::AudioFormat::Aac => "m4a",
                // Same container as the final file, so Opus's encoder delay carries over exactly
                lightningbeam_core::export::AudioFormat::Opus => "webm",
            }
        ));

        println!("🎬 [PARALLEL EXPORT] Temp video: {:?}", temp_video_path);
        println!("🎵 [PARALLEL EXPORT] Temp audio: {:?}", temp_audio_path);

        // Extract values we need before moving settings
        let video_start_time = video_settings.start_time;
        let video_end_time = video_settings.end_time;
        let video_framerate = video_settings.framerate;
        let video_width = video_settings.width.unwrap_or(1920);
        let video_height = video_settings.height.unwrap_or(1080);
        let video_duration = video_end_time - video_start_time;
        let total_frames = (video_duration * video_framerate).ceil() as usize;

        // Create channels for video export
        let (video_progress_tx, video_progress_rx) = channel();
        let (frame_tx, frame_rx) = channel();

        // Create channel for audio export
        let (audio_progress_tx, audio_progress_rx) = channel();

        // Reset cancel flag
        self.cancel_flag.store(false, Ordering::Relaxed);
        let video_cancel_flag = Arc::clone(&self.cancel_flag);
        let audio_cancel_flag = Arc::clone(&self.cancel_flag);

        // Spawn the video thread: on Linux, try the background zero-copy renderer/encoder (its own
        // device + a document snapshot, decoupled from the UI vsync loop, writing the temp .mp4
        // directly); otherwise (non-H.264, no VAAPI, or non-Linux) the software encoder thread fed
        // by `render_next_video_frame` on the UI thread.
        #[cfg(target_os = "linux")]
        let (video_thread, video_state) = match Self::try_build_zero_copy(
            &video_settings, video_width, video_height, video_framerate, &temp_video_path, shared_device,
        ) {
            Some(zc) => {
                drop(frame_rx); // the zero-copy path renders internally, no frame channel
                let document_snapshot = document.clone();
                let mut image_cache = ImageCache::new();
                image_cache.set_container_path(container_path.clone());
                let raster_store = raster_store.clone();
                let video_manager = Arc::clone(&video_manager);
                let temp_video_path = temp_video_path.clone();
                let handle = std::thread::spawn(move || {
                    Self::run_zerocopy_video_export(
                        zc, document_snapshot, image_cache, video_manager, raster_store,
                        total_frames, video_start_time, video_framerate, video_width, video_height,
                        temp_video_path, video_progress_tx, video_cancel_flag,
                    );
                });
                // No UI-thread video state: rendering happens entirely on the background thread.
                (Some(handle), None)
            }
            None => {
                let (h, s) = Self::spawn_software_video(
                    video_settings.clone(), temp_video_path.clone(), frame_rx, frame_tx,
                    video_progress_tx, video_cancel_flag, total_frames,
                    video_start_time, video_end_time, video_framerate, video_width, video_height,
                );
                (Some(h), Some(s))
            }
        };
        #[cfg(not(target_os = "linux"))]
        let (video_thread, video_state) = {
            // VAAPI/zero-copy is Linux-only; these scene-snapshot inputs are unused elsewhere.
            let _ = (document, &video_manager, &raster_store, &container_path);
            let (h, s) = Self::spawn_software_video(
                video_settings.clone(), temp_video_path.clone(), frame_rx, frame_tx,
                video_progress_tx, video_cancel_flag, total_frames,
                video_start_time, video_end_time, video_framerate, video_width, video_height,
            );
            (Some(h), Some(s))
        };

        // Spawn audio export thread
        let temp_audio_path_clone = temp_audio_path.clone();
        let audio_thread = std::thread::spawn(move || {
            Self::run_audio_export(
                audio_settings,
                temp_audio_path_clone,
                audio_controller,
                audio_progress_tx,
                audio_cancel_flag,
            );
        });

        // The software path drives frames from the UI thread (state is `Some`); the zero-copy
        // path renders on its own background thread (`None`). GPU resources + readback pipeline
        // init lazily on the first frame for the software path.
        self.video_state = video_state;

        // Initialize parallel export state
        self.parallel_export = Some(ParallelExportState {
            video_progress_rx,
            audio_progress_rx,
            video_thread,
            audio_thread: Some(audio_thread),
            temp_video_path,
            temp_audio_path,
            final_output_path: output_path,
            video_progress: None,
            audio_progress: None,
            mux_rx: None,
        });

        println!("🎬🎵 [PARALLEL EXPORT] Both threads spawned, ready for frames");
        Ok(())
    }

    /// Render and send the next video frame (call from main thread)
    ///
    /// Uses async triple-buffered pipeline for maximum throughput.
    /// Returns true if there are more frames to render, false if done.
    ///
    /// # Arguments
    /// * `document` - Document to render
    /// * `device` - wgpu device
    /// * `queue` - wgpu queue
    /// * `renderer` - Vello renderer
    /// * `image_cache` - Image cache
    /// * `video_manager` - Video manager
    ///
    /// # Returns
    /// Ok(true) if more frames remain, Ok(false) if done, Err on failure
    pub fn render_next_video_frame(
        &mut self,
        document: &mut Document,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut vello::Renderer,
        image_cache: &mut ImageCache,
        video_manager: &Arc<std::sync::Mutex<VideoManager>>,
        raster_store: Option<&lightningbeam_core::raster_store::RasterStore>,
    ) -> Result<bool, String> {
        use std::time::Instant;

        // The zero-copy VAAPI H.264 path runs entirely on its own background thread
        // (see `run_zerocopy_video_export`); this UI-thread entry only drives the software
        // readback/encode pipeline.
        let state = self.video_state.as_mut()
            .ok_or("No video export in progress")?;

        // Already completed (Done sent, all frames done): don't re-initialize and
        // re-run. The completion path nulls gpu_resources but leaves video_state set
        // (cleared only when the parallel export finishes); without this guard the
        // function would re-create the GPU pipeline and re-emit "Complete" every frame
        // while the encoder/mux drains.
        if state.frame_tx.is_none()
            && state.current_frame >= state.total_frames
            && state.frames_in_flight == 0
        {
            return Ok(false);
        }

        let width = state.width;
        let height = state.height;
        let fit = state.fit;

        // HDR path: synchronous 10-bit render (composite → PQ/HLG → readback → 10-bit YUV), one
        // frame per call. Bypasses the SDR async RGBA pipeline (which is 8-bit only).
        if state.hdr.is_hdr() {
            if state.gpu_resources.is_none() {
                println!("🎬 [VIDEO EXPORT] Initializing HDR GPU resources {}x{} ({})", width, height, state.hdr.name());
                state.gpu_resources = Some(video_exporter::ExportGpuResources::new(device, width, height));
            }
            if state.current_frame < state.total_frames {
                let timestamp = state.start_time + (state.current_frame as f64 / state.framerate);
                let gpu_resources = state.gpu_resources.as_mut().unwrap();
                let (y, u, v) = video_exporter::render_frame_to_yuv10_hdr(
                    document, timestamp, width, height,
                    device, queue, renderer, image_cache, video_manager,
                    gpu_resources, state.hdr, fit, raster_store,
                )?;
                if let Some(tx) = &state.frame_tx {
                    tx.send(VideoFrameMessage::Frame {
                        frame_num: state.current_frame,
                        timestamp,
                        y_plane: y,
                        u_plane: u,
                        v_plane: v,
                    }).map_err(|_| "Failed to send HDR frame")?;
                }
                state.current_frame += 1;
            }
            if state.current_frame >= state.total_frames {
                println!("🎬 [VIDEO EXPORT] HDR complete: {} frames", state.total_frames);
                if let Some(tx) = state.frame_tx.take() {
                    tx.send(VideoFrameMessage::Done).ok();
                }
                state.gpu_resources = None;
                return Ok(false);
            }
            return Ok(true);
        }

        // Initialize GPU resources and readback pipeline on first frame
        if state.gpu_resources.is_none() {
            println!("🎬 [VIDEO EXPORT] Initializing HDR GPU + async pipeline {}x{}", width, height);
            state.gpu_resources = Some(video_exporter::ExportGpuResources::new(device, width, height));
            // Enable GPU YUV only when the encoder's YUV420P planes are tight (no linesize
            // padding) — then the packed GPU planes copy in without row misalignment.
            // Otherwise fall back to RGBA readback + CPU swscale.
            // ProRes needs 10-bit 4:2:2 (built on the CPU from the RGBA readback), so it forces the
            // RGBA path — the GPU YUV converter only produces 8-bit 4:2:0.
            let gpu_yuv_tight = !state.prores && std::env::var("LB_DISABLE_GPU_YUV").is_err() && {
                let probe = ffmpeg_next::frame::Video::new(
                    ffmpeg_next::format::Pixel::YUV420P, width, height,
                );
                probe.stride(0) == width as usize && probe.stride(1) == (width / 2) as usize
            };
            if !gpu_yuv_tight && !state.prores {
                println!("🎬 [VIDEO EXPORT] YUV planes are padded at {width}x{height}; using CPU YUV path");
            }
            state.readback_pipeline = Some(readback_pipeline::ReadbackPipeline::new(device, queue, width, height, gpu_yuv_tight, state.full_range));
            if state.prores {
                state.cpu_yuv422p10 = Some(cpu_yuv_converter::CpuYuv422P10Converter::new(width, height, state.full_range)?);
                println!("🎬 [VIDEO EXPORT] ProRes 422: 10-bit 4:2:2 (YUV422P10LE) CPU converter initialized");
            } else {
                state.cpu_yuv_converter = Some(cpu_yuv_converter::CpuYuvConverter::new(width, height, state.full_range)?);
            }
            println!("🚀 [ASYNC PIPELINE] Triple-buffered pipeline initialized");
            println!("🚀 [CPU YUV] swscale converter initialized");
        }

        let pipeline = state.readback_pipeline.as_mut().unwrap();
        let gpu_resources = state.gpu_resources.as_mut().unwrap();
        // Exactly one of these is present: cpu_yuv422p10 on the ProRes path, cpu_converter on the
        // SDR fallback path (or neither is used when the GPU YUV converter is active).
        let mut cpu_converter = state.cpu_yuv_converter.as_mut();
        let mut cpu_yuv422p10 = state.cpu_yuv422p10.as_mut();
        let mut metrics = state.perf_metrics.as_mut();

        // Poll for completed async readbacks (non-blocking)
        if let Some(m) = metrics.as_mut() {
            m.poll_count += 1;
        }
        let completed_frames = pipeline.poll_nonblocking();
        if let Some(m) = metrics.as_mut() {
            m.completions_per_poll.push(completed_frames.len());
        }

        // Process completed frames IN ORDER
        for result in completed_frames {
            if result.frame_num == state.next_frame_to_encode {
                // Record readback completion time
                if let Some(m) = metrics.as_mut() {
                    if let Some(frame_metrics) = m.frames.get_mut(result.frame_num) {
                        frame_metrics.readback_complete = Some(Instant::now());
                    }
                }

                // Extract readback data (timed)
                let extraction_start = Instant::now();
                let data = pipeline.extract_rgba_data(result.buffer_id);
                let extraction_end = Instant::now();

                // YUV planes: ProRes 10-bit 4:2:2, else GPU-converted (just slice), else CPU
                // swscale 8-bit 4:2:0 fallback (timed).
                let conversion_start = Instant::now();
                let (y, u, v) = if let Some(conv) = cpu_yuv422p10.as_deref_mut() {
                    conv.convert(&data)?
                } else if pipeline.is_yuv_mode() {
                    pipeline.split_yuv(&data)
                } else {
                    cpu_converter.as_deref_mut()
                        .ok_or("SDR export missing its CPU YUV converter")?
                        .convert(&data)?
                };
                let conversion_end = Instant::now();

                if let Some(m) = metrics.as_mut() {
                    if let Some(frame_metrics) = m.frames.get_mut(result.frame_num) {
                        frame_metrics.extraction_start = Some(extraction_start);
                        frame_metrics.extraction_end = Some(extraction_end);
                        frame_metrics.conversion_start = Some(conversion_start);
                        frame_metrics.conversion_end = Some(conversion_end);
                    }
                }

                // Send to encoder
                if let Some(tx) = &state.frame_tx {
                    tx.send(VideoFrameMessage::Frame {
                        frame_num: result.frame_num,
                        timestamp: result.timestamp,
                        y_plane: y,
                        u_plane: u,
                        v_plane: v,
                    }).map_err(|_| "Failed to send frame")?;
                }

                pipeline.release(result.buffer_id);
                state.frames_in_flight -= 1;
                state.next_frame_to_encode += 1;
            }
        }

        // Submit new frames (up to 3 in flight)
        while state.current_frame < state.total_frames && state.frames_in_flight < 3 {
            let timestamp = state.start_time + (state.current_frame as f64 / state.framerate);

            if let Some(acquired) = pipeline.acquire(state.current_frame, timestamp) {
                // Create frame metrics entry
                if let Some(m) = metrics.as_mut() {
                    m.frames.push(perf_metrics::FrameMetrics::new(state.current_frame));
                }

                // Render to GPU (timed)
                let _render_start = Instant::now();
                let encoder = video_exporter::render_frame_to_gpu_rgba(
                    document, timestamp, width, height,
                    device, queue, renderer, image_cache, video_manager,
                    gpu_resources, &acquired.rgba_texture_view,
                    None,  // No floating selection during video export
                    false, // Video export is never transparent
                    raster_store,
                    true,  // software export composites on the shared device → may use HW frames
                    fit,
                )?;
                let render_end = Instant::now();

                // Record render timing
                if let Some(m) = metrics.as_mut() {
                    if let Some(frame_metrics) = m.frames.get_mut(state.current_frame) {
                        frame_metrics.render_end = Some(render_end);
                        frame_metrics.submit_time = Some(Instant::now());
                    }
                }

                // Submit for async readback
                pipeline.submit_and_readback(acquired.id, encoder);

                state.current_frame += 1;
                state.frames_in_flight += 1;
            } else {
                break; // All buffers in use
            }
        }

        // Done when all submitted AND all completed
        if state.current_frame >= state.total_frames && state.frames_in_flight == 0 {
            println!("🎬 [VIDEO EXPORT] Complete: {} frames", state.total_frames);

            // Print performance summary
            if let Some(m) = &state.perf_metrics {
                m.print_summary();
                m.print_per_frame_details(10);
            }

            if let Some(tx) = state.frame_tx.take() {
                tx.send(VideoFrameMessage::Done).ok();
            }

            state.gpu_resources = None;
            state.readback_pipeline = None;
            state.cpu_yuv_converter = None;
            state.cpu_yuv422p10 = None;
            state.perf_metrics = None;
            return Ok(false);
        }

        Ok(true) // More work to do
    }

    /// Zero-copy video production: render the document to RGBA on the encoder's own device
    /// and hardware-encode it into a VAAPI surface, writing the temp `.mp4` directly. Drives
    /// the parallel export's `video_progress` and triggers the mux on completion.
    /// Background thread for the zero-copy VAAPI H.264 path: renders every frame with Vello on
    /// the encoder's own VAAPI-capable device and hardware-encodes it straight into the temp
    /// `.mp4`. Runs entirely off the UI thread (its own device + a `Document` snapshot), so it's
    /// not throttled by egui's vsync'd repaint loop. Reports progress through `progress_tx`
    /// (the same channel the software encoder thread uses); `poll_parallel_progress` muxes with
    /// the audio track once both stream's `Complete` arrive. VAAPI is Linux-only.
    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn run_zerocopy_video_export(
        mut zc: ZeroCopyVideo,
        mut document: Document,
        mut image_cache: ImageCache,
        video_manager: Arc<std::sync::Mutex<VideoManager>>,
        raster_store: lightningbeam_core::raster_store::RasterStore,
        total_frames: usize,
        start_time: f64,
        framerate: f64,
        width: u32,
        height: u32,
        temp_video_path: PathBuf,
        progress_tx: Sender<ExportProgress>,
        cancel_flag: Arc<AtomicBool>,
    ) {
        progress_tx.send(ExportProgress::Started { total_frames }).ok();

        let wall = std::time::Instant::now();
        let mut render_time = std::time::Duration::ZERO;
        let mut encode_time = std::time::Duration::ZERO;
        // Throttle progress sends to ~6/s: each one forces a full editor repaint on the UI thread,
        // which steals CPU/GPU from this render loop. The dialog doesn't need finer granularity.
        let mut last_progress = std::time::Instant::now();

        for frame in 0..total_frames {
            if cancel_flag.load(Ordering::Relaxed) {
                println!("🎬 [VIDEO EXPORT] zero-copy cancelled at frame {frame}");
                return; // dropping `zc` closes the encoder / temp file; no Complete → no mux
            }

            let timestamp = start_time + (frame as f64 / framerate);
            let rgba_view = zc.rgba.create_view(&Default::default());

            let t0 = std::time::Instant::now();
            let fit = zc.fit;
            let cmd = match video_exporter::render_frame_to_gpu_rgba(
                &mut document,
                timestamp,
                width,
                height,
                zc.encoder.device(),
                zc.encoder.queue(),
                &mut zc.renderer,
                &mut image_cache,
                &video_manager,
                &mut zc.gpu_resources,
                &rgba_view,
                None,
                false,
                Some(&raster_store),
                zc.on_shared_device, // GPU-resident decode only when on the shared device
                fit,
            ) {
                Ok(cmd) => cmd,
                Err(e) => {
                    progress_tx.send(ExportProgress::Error { message: format!("render: {e}") }).ok();
                    return;
                }
            };
            zc.encoder.queue().submit(Some(cmd.finish()));
            let t1 = std::time::Instant::now();
            if let Err(e) = zc.encoder.encode_rgba(&zc.rgba) {
                progress_tx.send(ExportProgress::Error { message: format!("encode: {e}") }).ok();
                return;
            }
            let t2 = std::time::Instant::now();
            render_time += t1 - t0;
            encode_time += t2 - t1;

            if last_progress.elapsed() >= std::time::Duration::from_millis(160) || frame + 1 == total_frames {
                progress_tx
                    .send(ExportProgress::FrameRendered { frame: frame + 1, total: total_frames })
                    .ok();
                last_progress = std::time::Instant::now();
            }
        }

        // Flush the encoder + write the container trailer.
        let ZeroCopyVideo { encoder, .. } = zc;
        if let Err(e) = encoder.finish() {
            progress_tx.send(ExportProgress::Error { message: format!("finish: {e}") }).ok();
            return;
        }

        // Performance breakdown.
        let wall = wall.elapsed();
        let n = total_frames.max(1) as f64;
        let fps = if wall.as_secs_f64() > 0.0 { total_frames as f64 / wall.as_secs_f64() } else { 0.0 };
        println!("🎬 [VIDEO EXPORT] zero-copy complete: {} frames", total_frames);
        println!(
            "   ⏱  wall {:.2}s  ({:.1} fps)  |  render {:.2}ms/frame  |  nv12+encode {:.2}ms/frame  |  overhead {:.2}ms/frame",
            wall.as_secs_f64(),
            fps,
            render_time.as_secs_f64() * 1000.0 / n,
            encode_time.as_secs_f64() * 1000.0 / n,
            (wall.saturating_sub(render_time + encode_time)).as_secs_f64() * 1000.0 / n,
        );

        progress_tx.send(ExportProgress::Complete { output_path: temp_video_path }).ok();
    }

    /// Background thread that receives frames and encodes them
    fn run_video_encoder(
        settings: VideoExportSettings,
        output_path: PathBuf,
        frame_rx: Receiver<VideoFrameMessage>,
        progress_tx: Sender<ExportProgress>,
        cancel_flag: Arc<AtomicBool>,
        total_frames: usize,
    ) {
        println!("🧵 [ENCODER THREAD] Video encoder thread started");

        // Send started progress
        progress_tx.send(ExportProgress::Started {
            total_frames,
        }).ok();

        // Delegate to inner function for better error handling
        match Self::run_video_encoder_inner(
            &settings,
            &output_path,
            frame_rx,
            &progress_tx,
            &cancel_flag,
            total_frames,
        ) {
            Ok(()) => {
                println!("🧵 [ENCODER] Export completed successfully");
                progress_tx.send(ExportProgress::Complete {
                    output_path: output_path.clone(),
                }).ok();
            }
            Err(err) => {
                println!("🧵 [ENCODER] Export failed: {}", err);
                progress_tx.send(ExportProgress::Error {
                    message: err,
                }).ok();
            }
        }
    }

    /// Inner encoder function with proper error handling
    fn run_video_encoder_inner(
        settings: &VideoExportSettings,
        output_path: &PathBuf,
        frame_rx: Receiver<VideoFrameMessage>,
        progress_tx: &Sender<ExportProgress>,
        cancel_flag: &Arc<AtomicBool>,
        total_frames: usize,
    ) -> Result<(), String> {
        use lightningbeam_core::export::VideoCodec;

        // Initialize FFmpeg
        ffmpeg_next::init().map_err(|e| format!("Failed to initialize FFmpeg: {}", e))?;

        // Convert codec enum to FFmpeg codec ID. HDR requires 10-bit HEVC (Main10), so force HEVC
        // regardless of the chosen codec when an HDR mode is selected.
        let codec_id = if settings.hdr.is_hdr() {
            // HEVC can only be muxed into MP4/MOV, not WebM — reject the incompatible combo up
            // front with a clear message instead of letting the muxer fail cryptically.
            if settings.codec.container_format() == "webm" {
                return Err(format!(
                    "HDR export needs H.265/HEVC in an MP4 container, but {} uses WebM. \
                     Pick H.265 (or H.264) for HDR.",
                    settings.codec.name()
                ));
            }
            if !matches!(settings.codec, VideoCodec::H265) {
                println!(
                    "⚠️  [ENCODER] HDR selected: overriding codec {} → H.265/HEVC (Main10)",
                    settings.codec.name()
                );
            }
            ffmpeg_next::codec::Id::HEVC
        } else {
            match settings.codec {
                VideoCodec::H264 => ffmpeg_next::codec::Id::H264,
                VideoCodec::H265 => ffmpeg_next::codec::Id::HEVC,
                VideoCodec::VP8 => ffmpeg_next::codec::Id::VP8,
                VideoCodec::VP9 => ffmpeg_next::codec::Id::VP9,
                VideoCodec::ProRes422 => ffmpeg_next::codec::Id::PRORES,
            }
        };

        // Get bitrate from quality settings
        let bitrate_kbps = settings.quality.bitrate_kbps();
        let framerate = settings.framerate;

        // Wait for first frame to determine dimensions
        let first_frame = match frame_rx.recv() {
            Ok(VideoFrameMessage::Frame { frame_num, timestamp, y_plane, u_plane, v_plane }) => {
                println!("🧵 [ENCODER] Received first YUV frame (Y: {} bytes)", y_plane.len());
                Some((frame_num, timestamp, y_plane, u_plane, v_plane))
            }
            Ok(VideoFrameMessage::Done) => {
                return Err("No frames to encode".to_string());
            }
            Err(_) => {
                return Err("Frame channel disconnected before first frame".to_string());
            }
        };

        // Determine dimensions from first frame
        let (width, height) = if let Some((_, _, ref y_plane, _, _)) = first_frame {
            // Calculate dimensions from Y plane size (full resolution, 1 byte per pixel)
            let _pixel_count = y_plane.len();
            // Use settings dimensions if provided, otherwise infer from buffer
            let w = settings.width.unwrap_or(1920); // Default to 1920 if not specified
            let h = settings.height.unwrap_or(1080); // Default to 1080 if not specified
            (w, h)
        } else {
            return Err("Failed to determine dimensions".to_string());
        };

        println!("🧵 [ENCODER] Setting up encoder: {}×{} @ {} fps, {} kbps",
            width, height, framerate, bitrate_kbps);

        // Setup encoder
        let (mut encoder, encoder_codec) = video_exporter::setup_video_encoder(
            codec_id,
            width,
            height,
            framerate,
            bitrate_kbps,
            settings.hdr,
            settings.color_range.is_full(),
        )?;

        // Pixel format the encoder frames are built in, as chosen by setup_video_encoder.
        let pixel_format = encoder.format();

        // Create output file
        let mut output = ffmpeg_next::format::output(&output_path)
            .map_err(|e| format!("Failed to create output file: {}", e))?;

        // Add stream AFTER opening encoder (critical order!)
        {
            let mut stream = output.add_stream(encoder_codec)
                .map_err(|e| format!("Failed to add stream: {}", e))?;
            stream.set_parameters(&encoder);
        }

        // Write header
        output.write_header()
            .map_err(|e| format!("Failed to write header: {}", e))?;

        println!("🧵 [ENCODER] Encoder initialized, ready to encode frames");

        // Process first frame
        if let Some((_frame_num, timestamp, y_plane, u_plane, v_plane)) = first_frame {
            Self::encode_frame(
                &mut encoder,
                &mut output,
                &y_plane,
                &u_plane,
                &v_plane,
                width,
                height,
                timestamp,
                pixel_format,
            )?;

            // Send progress update for first frame
            progress_tx.send(ExportProgress::FrameRendered {
                frame: 1,
                total: total_frames,
            }).ok();
        }

        // Process remaining frames
        let mut frames_encoded = 1;
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err("Export cancelled by user".to_string());
            }

            match frame_rx.recv() {
                Ok(VideoFrameMessage::Frame { frame_num: _, timestamp, y_plane, u_plane, v_plane }) => {
                    Self::encode_frame(
                        &mut encoder,
                        &mut output,
                        &y_plane,
                        &u_plane,
                        &v_plane,
                        width,
                        height,
                        timestamp,
                        pixel_format,
                    )?;

                    frames_encoded += 1;

                    // Send progress update
                    progress_tx.send(ExportProgress::FrameRendered {
                        frame: frames_encoded,
                        total: total_frames,
                    }).ok();
                }
                Ok(VideoFrameMessage::Done) => {
                    println!("🧵 [ENCODER] All frames received, flushing encoder");
                    break;
                }
                Err(_) => {
                    return Err("Frame channel disconnected".to_string());
                }
            }
        }

        // Flush encoder
        encoder.send_eof()
            .map_err(|e| format!("Failed to send EOF to encoder: {}", e))?;

        video_exporter::receive_and_write_packets(&mut encoder, &mut output)?;

        // Write trailer
        output.write_trailer()
            .map_err(|e| format!("Failed to write trailer: {}", e))?;

        println!("🧵 [ENCODER] Video export completed: {} frames", frames_encoded);
        Ok(())
    }

    /// Encode a single YUV420p frame (already converted by GPU)
    fn encode_frame(
        encoder: &mut ffmpeg_next::encoder::Video,
        output: &mut ffmpeg_next::format::context::Output,
        y_plane: &[u8],
        u_plane: &[u8],
        v_plane: &[u8],
        width: u32,
        height: u32,
        timestamp: f64,
        pixel_format: ffmpeg_next::format::Pixel,
    ) -> Result<(), String> {
        // YUV planes already converted (8-bit YUV420P, or 10-bit YUV420P10LE for HDR).

        // Create FFmpeg video frame in the encoder's pixel format.
        let mut video_frame = ffmpeg_next::frame::Video::new(pixel_format, width, height);

        // Copy each plane row-by-row honoring the frame's stride (10-bit / arbitrary widths can have
        // row padding that a flat copy would misalign). `bytes_per_row` = samples × sample size.
        // Sample size + chroma subsampling depend on the pixel format:
        //   YUV420P     → 8-bit,  4:2:0 (chroma = w/2 × h/2)
        //   YUV420P10LE → 10-bit, 4:2:0 (chroma = w/2 × h/2)
        //   YUV422P10LE → 10-bit, 4:2:2 (chroma = w/2 × h, full-height)  [ProRes]
        //   P010LE      → YUV420P10LE input repacked below                [VideoToolbox HDR]
        use ffmpeg_next::format::Pixel;
        let (sample_bytes, chroma_h_div) = match pixel_format {
            Pixel::YUV420P => (1usize, 2usize),
            Pixel::YUV420P10LE => (2usize, 2usize),
            Pixel::YUV422P10LE => (2usize, 1usize),
            _ => (1usize, 2usize),
        };
        let copy_plane = |frame: &mut ffmpeg_next::frame::Video, idx: usize, src: &[u8], w: usize, h: usize| {
            let bytes_per_row = w * sample_bytes;
            let stride = frame.stride(idx);
            let dst = frame.data_mut(idx);
            for row in 0..h {
                let s = row * bytes_per_row;
                let d = row * stride;
                let n = bytes_per_row.min(src.len().saturating_sub(s)).min(dst.len().saturating_sub(d));
                if n == 0 { break; }
                dst[d..d + n].copy_from_slice(&src[s..s + n]);
            }
        };
        let (w, h) = (width as usize, height as usize);
        if pixel_format == Pixel::P010LE {
            copy_yuv420p10_to_p010(&mut video_frame, y_plane, u_plane, v_plane, w, h);
        } else {
            copy_plane(&mut video_frame, 0, y_plane, w, h);
            copy_plane(&mut video_frame, 1, u_plane, w / 2, h / chroma_h_div);
            copy_plane(&mut video_frame, 2, v_plane, w / 2, h / chroma_h_div);
        }

        // Set PTS (presentation timestamp) in encoder's time base
        // Encoder time base is 1/(framerate * 1000), so PTS = timestamp * (framerate * 1000)
        let encoder_tb = encoder.time_base();
        let pts = (timestamp * encoder_tb.1 as f64) as i64;
        video_frame.set_pts(Some(pts));

        // Send frame to encoder
        encoder.send_frame(&video_frame)
            .map_err(|e| format!("Failed to send frame to encoder: {}", e))?;

        // Receive and write packets
        video_exporter::receive_and_write_packets(encoder, output)?;

        Ok(())
    }
}

/// Repack tight YUV420P10LE planes into a P010LE frame: samples move to the high 10 bits of each
/// 16-bit word, and U/V are interleaved into a single plane.
fn copy_yuv420p10_to_p010(
    frame: &mut ffmpeg_next::frame::Video,
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    w: usize,
    h: usize,
) {
    let shift = |s: &[u8]| (u16::from_le_bytes([s[0], s[1]]) << 6).to_le_bytes();

    let stride = frame.stride(0);
    for (dst, src) in frame.data_mut(0).chunks_mut(stride).zip(y_plane.chunks_exact(w * 2)).take(h) {
        for (d, s) in dst.chunks_exact_mut(2).zip(src.chunks_exact(2)) {
            d.copy_from_slice(&shift(s));
        }
    }

    let chroma_row = (w / 2) * 2;
    let stride = frame.stride(1);
    let chroma = u_plane.chunks_exact(chroma_row).zip(v_plane.chunks_exact(chroma_row));
    for (dst, (u, v)) in frame.data_mut(1).chunks_mut(stride).zip(chroma).take(h / 2) {
        for (d, (u, v)) in dst.chunks_exact_mut(4).zip(u.chunks_exact(2).zip(v.chunks_exact(2))) {
            d[..2].copy_from_slice(&shift(u));
            d[2..].copy_from_slice(&shift(v));
        }
    }
}

impl Default for ExportOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod encoder_roundtrip_tests {
    use super::*;
    use lightningbeam_core::export::{HdrExportMode, VideoCodec};

    /// Push flat-colour frames through the real encoder thread body, then decode the file and
    /// return (frame count, width, height, [Y, U, V] near the bottom-right corner in 10-bit units).
    fn roundtrip(codec: VideoCodec, hdr: HdrExportMode, name: &str) -> (usize, u32, u32, [u16; 3]) {
        const W: u32 = 1920;
        const H: u32 = 1080;
        const FRAMES: usize = 10;
        let ten_bit = hdr.is_hdr();
        let plane = |v10: u16, n: u32| -> Vec<u8> {
            if ten_bit { v10.to_le_bytes().repeat(n as usize) } else { vec![(v10 >> 2) as u8; n as usize] }
        };

        let settings = VideoExportSettings {
            codec, hdr, width: Some(W), height: Some(H), framerate: 30.0, ..Default::default()
        };
        let path = std::env::temp_dir().join(format!(
            "lb_roundtrip_{}_{name}.{}", std::process::id(), codec.container_format()));
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..FRAMES {
            tx.send(VideoFrameMessage::Frame {
                frame_num: i,
                timestamp: i as f64 / 30.0,
                y_plane: plane(600, W * H),
                u_plane: plane(400, W * H / 4),
                v_plane: plane(700, W * H / 4),
            }).ok().unwrap();
        }
        tx.send(VideoFrameMessage::Done).ok().unwrap();
        let (ptx, _prx) = std::sync::mpsc::channel();
        ExportOrchestrator::run_video_encoder_inner(
            &settings, &path, rx, &ptx, &Arc::new(AtomicBool::new(false)), FRAMES,
        ).expect("export failed");

        let mut input = ffmpeg_next::format::input(&path).unwrap();
        let params = input.streams().best(ffmpeg_next::media::Type::Video).unwrap().parameters();
        let mut dec = ffmpeg_next::codec::Context::from_parameters(params).unwrap().decoder().video().unwrap();
        let mut count = 0;
        let mut last = ffmpeg_next::frame::Video::empty();
        // A failed receive clears the frame it was given, so only keep successful ones.
        let mut f = ffmpeg_next::frame::Video::empty();
        for (_, packet) in input.packets() {
            dec.send_packet(&packet).unwrap();
            while dec.receive_frame(&mut f).is_ok() { count += 1; last = f.clone(); }
        }
        dec.send_eof().unwrap();
        while dec.receive_frame(&mut f).is_ok() { count += 1; last = f.clone(); }

        let sample = |p: usize, x: usize, y: usize| -> u16 {
            let (d, st) = (last.data(p), last.stride(p));
            if ten_bit { u16::from_le_bytes([d[y * st + x * 2], d[y * st + x * 2 + 1]]) }
            else { (d[y * st + x] as u16) << 2 }
        };
        let (w, h) = (last.width(), last.height());
        // Sample the last rows too, so any unfilled padding shows up as a wrong colour.
        let (x, y) = (w as usize - 2, h as usize - 1);
        let px = [sample(0, x, y), sample(1, x / 2, y / 2), sample(2, x / 2, y / 2)];
        let _ = std::fs::remove_file(&path);
        (count, w, h, px)
    }

    fn check(id: ffmpeg_next::codec::Id, codec: VideoCodec, hdr: HdrExportMode, name: &str) {
        ffmpeg_next::init().unwrap();
        if ffmpeg_next::encoder::find(id).is_none() {
            // Software-less builds exist on other platforms; on macOS the encoder is required.
            assert!(!cfg!(target_os = "macos"), "{id:?} encoder missing from this FFmpeg build");
            eprintln!("{id:?} encoder not present; skipping");
            return;
        }
        let (count, w, h, px) = roundtrip(codec, hdr, name);
        println!("{name}: {count} frames {w}x{h} {px:?}");
        assert_eq!((count, w, h), (10, 1920, 1080));
        for (got, want) in px.iter().zip([600u16, 400, 700]) {
            assert!(got.abs_diff(want) <= 12, "{name}: decoded {px:?} at {w}x{h}, expected [600, 400, 700]");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn h264_roundtrip() {
        check(ffmpeg_next::codec::Id::H264, VideoCodec::H264, HdrExportMode::Sdr, "h264");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hevc_roundtrip() {
        check(ffmpeg_next::codec::Id::HEVC, VideoCodec::H265, HdrExportMode::Sdr, "hevc");
    }

    /// Video with a soundtrack must mux in every container, with both streams intact.
    fn check_with_audio(codec: VideoCodec, audio_id: ffmpeg_next::codec::Id) {
        use daw_backend::audio::{export_audio, AudioPool, ExportFormat, ExportSettings, Project};
        use lightningbeam_core::export::AudioFormat;
        ffmpeg_next::init().unwrap();
        const W: u32 = 320;
        const H: u32 = 240;
        let ext = codec.container_format();
        let file = |part: &str, ext: &str| {
            std::env::temp_dir().join(format!("lb_av_{}_{codec:?}_{part}.{ext}", std::process::id()))
        };

        let video = file("video", ext);
        let settings = VideoExportSettings {
            codec, width: Some(W), height: Some(H), framerate: 30.0, ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..30 {
            tx.send(VideoFrameMessage::Frame {
                frame_num: i,
                timestamp: i as f64 / 30.0,
                y_plane: vec![(i * 8) as u8; (W * H) as usize],
                u_plane: vec![128; (W * H / 4) as usize],
                v_plane: vec![128; (W * H / 4) as usize],
            }).ok().unwrap();
        }
        tx.send(VideoFrameMessage::Done).ok().unwrap();
        let (ptx, _prx) = std::sync::mpsc::channel();
        ExportOrchestrator::run_video_encoder_inner(
            &settings, &video, rx, &ptx, &Arc::new(AtomicBool::new(false)), 30,
        ).expect("video export failed");

        let (format, audio_ext) = match codec.audio_format() {
            AudioFormat::Opus => (ExportFormat::Opus, "webm"),
            _ => (ExportFormat::Aac, "m4a"),
        };
        let audio = file("audio", audio_ext);
        // 44.1 kHz on purpose: Opus can't encode it, so the exporter has to switch to 48 kHz
        let audio_settings = ExportSettings {
            format, sample_rate: 44100, end_time: daw_backend::Seconds(1.0), ..Default::default()
        };
        export_audio(&mut Project::new(48000), &AudioPool::new(), &audio_settings, &audio, None)
            .expect("audio export failed");

        let out = file("muxed", ext);
        ExportOrchestrator::mux_video_and_audio(&video, &audio, &out).expect("mux failed");

        let mut input = ffmpeg_next::format::input(&out).unwrap();
        let a = input.streams().best(ffmpeg_next::media::Type::Audio).expect("no audio stream");
        let v = input.streams().best(ffmpeg_next::media::Type::Video).expect("no video stream");
        assert_eq!(a.parameters().id(), audio_id);
        let v_index = v.index();
        // (packet count, end time in seconds) per stream
        let mut stats = [(0usize, 0f64); 2];
        for (stream, packet) in input.packets() {
            let s = &mut stats[(stream.index() != v_index) as usize];
            let end = (packet.pts().unwrap() + packet.duration()) as f64 * f64::from(stream.time_base());
            *s = (s.0 + 1, s.1.max(end));
        }
        for f in [&video, &audio, &out] { let _ = std::fs::remove_file(f); }
        println!("{codec:?} + {audio_id:?}: video {:?}, audio {:?}", stats[0], stats[1]);
        assert_eq!(stats[0].0, 30, "video packets lost in mux");
        for (name, (_, end)) in ["video", "audio"].iter().zip(stats) {
            assert!((end - 1.0).abs() < 0.05, "{name} ends at {end}s, expected 1s");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webm_with_audio() {
        check_with_audio(VideoCodec::VP9, ffmpeg_next::codec::Id::OPUS);
        check_with_audio(VideoCodec::VP8, ffmpeg_next::codec::Id::OPUS);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mp4_and_mov_with_audio() {
        check_with_audio(VideoCodec::H264, ffmpeg_next::codec::Id::AAC);
        check_with_audio(VideoCodec::H265, ffmpeg_next::codec::Id::AAC);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mp3_export_is_decodable() {
        use daw_backend::audio::{export_audio, AudioPool, ExportFormat, ExportSettings, Project};
        let settings = ExportSettings {
            format: ExportFormat::Mp3,
            sample_rate: 48000,
            end_time: daw_backend::Seconds(0.5),
            ..Default::default()
        };
        let path = std::env::temp_dir().join(format!("lb_mp3_export_{}.mp3", std::process::id()));
        export_audio(&mut Project::new(48000), &AudioPool::new(), &settings, &path, None)
            .expect("MP3 export failed");

        let mut input = ffmpeg_next::format::input(&path).unwrap();
        let params = input.streams().best(ffmpeg_next::media::Type::Audio).unwrap().parameters();
        assert_eq!(params.id(), ffmpeg_next::codec::Id::MP3);
        let mut dec = ffmpeg_next::codec::Context::from_parameters(params).unwrap().decoder().audio().unwrap();
        let mut frame = ffmpeg_next::frame::Audio::empty();
        let mut samples = 0;
        for (_, packet) in input.packets() {
            dec.send_packet(&packet).unwrap();
            while dec.receive_frame(&mut frame).is_ok() { samples += frame.samples(); }
        }
        let _ = std::fs::remove_file(&path);
        // The exporter truncates the last chunk's length, so it can be one sample short
        assert!(samples >= 23999, "expected 0.5s of audio, got {samples} samples");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vp8_roundtrip() {
        check(ffmpeg_next::codec::Id::VP8, VideoCodec::VP8, HdrExportMode::Sdr, "vp8");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vp9_roundtrip() {
        check(ffmpeg_next::codec::Id::VP9, VideoCodec::VP9, HdrExportMode::Sdr, "vp9");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hevc_hdr_roundtrip() {
        check(ffmpeg_next::codec::Id::HEVC, VideoCodec::H265, HdrExportMode::Pq, "hevc_hdr");
    }
}
