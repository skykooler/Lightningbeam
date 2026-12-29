//! A log of how fast frames come, for finding what's slow on a phone. On when a file named
//! `frame-log.on` sits next to the app; then each second appends a line to `frame-log.txt` there.
//! Each line: frames drawn, the gap between frames (median and slowest), the time `update` took
//! (the app's own CPU work; the rest of a gap is egui's drawing, the GPU and the display),
//! frames slower than 30 fps, and whether a finger was down or playback ran during the second.

use eframe::egui;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Log {
    file: std::fs::File,
    second_start: Instant,
    last_frame: Option<Instant>,
    /// When the last `update` and the last stage render ended, to time what egui does between
    update_end: Option<Instant>,
    stage_end: Option<Instant>,
    gaps: Vec<Duration>,
    updates: Vec<Duration>,
    stage_cpu: Vec<Duration>,
    stage_gpu: Vec<Duration>,
    /// Named parts of the stage's render, in ms, in the order first seen
    parts: Vec<(&'static str, Vec<f64>)>,
    touching: bool,
    playing: bool,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);
static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.to_path_buf())) else {
            return false;
        };
        if !dir.join("frame-log.on").exists() {
            return false;
        }
        let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("frame-log.txt")) else {
            return false;
        };
        let _ = writeln!(file, "# started; per second: frames | gap median/max ms | update median/max ms | frames over 33 ms | stage draws, CPU median/max ms, GPU median/max ms | flags");
        *LOG.lock().unwrap() = Some(Log {
            file,
            second_start: Instant::now(),
            last_frame: None,
            update_end: None,
            stage_end: None,
            gaps: Vec::new(),
            updates: Vec::new(),
            stage_cpu: Vec::new(),
            stage_gpu: Vec::new(),
            parts: Vec::new(),
            touching: false,
            playing: false,
        });
        true
    })
}

/// Record one stage render: its CPU time and the GPU's time to finish it after
pub fn stage(cpu: Duration, gpu: Duration) {
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        log.stage_cpu.push(cpu);
        log.stage_gpu.push(gpu);
    }
}

/// Record the times of named parts of a stage render, in ms
pub fn parts(parts: &[(&'static str, f64)]) {
    if !enabled() {
        return;
    }
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        for &(name, ms) in parts {
            match log.parts.iter_mut().find(|(n, _)| *n == name) {
                Some((_, v)) => v.push(ms),
                None => log.parts.push((name, vec![ms])),
            }
        }
    }
}

/// Times a named part of a stage render, recording it when dropped
pub struct Timer(Option<(&'static str, Instant)>);

impl Timer {
    pub fn new(name: &'static str) -> Timer {
        Timer(enabled().then(|| (name, Instant::now())))
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some((name, start)) = self.0 {
            parts(&[(name, start.elapsed().as_secs_f64() * 1000.0)]);
        }
    }
}

/// Times one `update`; record it by dropping
pub struct Frame(Option<Instant>);

impl Frame {
    pub fn start(ctx: &egui::Context, playing: bool) -> Frame {
        if !enabled() {
            return Frame(None);
        }
        let now = Instant::now();
        let mut guard = LOG.lock().unwrap();
        let log = guard.as_mut().unwrap();
        if let Some(last) = log.last_frame {
            log.gaps.push(now - last);
        }
        // After the stage rendered: egui's own drawing, presenting and waiting for the display
        if let Some(stage_end) = log.stage_end.take() {
            push_part(log, "after-stage", (now - stage_end).as_secs_f64() * 1000.0);
        }
        log.last_frame = Some(now);
        log.touching |= ctx.input(|i| i.pointer.any_down() || i.any_touches());
        log.playing |= playing;
        if now - log.second_start >= Duration::from_secs(1) {
            flush(log, now);
        }
        Frame(Some(now))
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            if let Some(log) = LOG.lock().unwrap().as_mut() {
                log.updates.push(start.elapsed());
                log.update_end = Some(Instant::now());
            }
        }
    }
}

/// Mark the start and end of the stage's render (egui calls it while drawing the frame)
pub fn stage_started() {
    if !enabled() {
        return;
    }
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        // Between update and the stage: egui laying out and tessellating, and starting to draw
        if let Some(update_end) = log.update_end.take() {
            push_part(log, "before-stage", update_end.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

pub fn stage_ended() {
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        log.stage_end = Some(Instant::now());
    }
}

fn push_part(log: &mut Log, name: &'static str, ms: f64) {
    match log.parts.iter_mut().find(|(n, _)| *n == name) {
        Some((_, v)) => v.push(ms),
        None => log.parts.push((name, vec![ms])),
    }
}

fn flush(log: &mut Log, now: Instant) {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let median_max = |v: &mut Vec<Duration>| {
        v.sort();
        match (v.get(v.len() / 2), v.last()) {
            (Some(m), Some(x)) => format!("{:6.1} {:6.1}", ms(*m), ms(*x)),
            _ => format!("{:>6} {:>6}", "-", "-"),
        }
    };
    let slow = log.gaps.iter().filter(|g| **g > Duration::from_millis(33)).count();
    let frames = log.gaps.len();
    let gaps = median_max(&mut log.gaps);
    let updates = median_max(&mut log.updates);
    let draws = log.stage_cpu.len();
    let stage_cpu = median_max(&mut log.stage_cpu);
    let stage_gpu = median_max(&mut log.stage_gpu);
    let flags = format!("{}{}", if log.touching { "touch " } else { "" }, if log.playing { "play" } else { "" });
    let _ = writeln!(log.file, "{frames:4} | {gaps} | {updates} | {slow:3} | {draws:3} {stage_cpu} {stage_gpu} | {flags}");
    log.gaps.clear();
    log.updates.clear();
    log.stage_cpu.clear();
    if log.parts.iter().any(|(_, v)| !v.is_empty()) {
        let mut line = String::from("       median ms:");
        for (name, v) in &mut log.parts {
            if v.is_empty() {
                continue;
            }
            v.sort_by(f64::total_cmp);
            line += &format!(" {name} {:.1} (max {:.1})", v[v.len() / 2], v[v.len() - 1]);
            v.clear();
        }
        let _ = writeln!(log.file, "{line}");
    }
    log.stage_gpu.clear();
    log.touching = false;
    log.playing = false;
    log.second_start = now;
}
