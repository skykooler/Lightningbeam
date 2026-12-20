//! Low-latency audio output on Windows.
//!
//! cpal opens WASAPI streams with the engine's default period, so however small a buffer it's asked
//! for, it gets over 20 ms. `IAudioClient3` (Windows 10 and later) lets a shared-mode stream run at
//! a shorter period, down to what the device's driver supports.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use windows::core::{w, Error};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient3, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject,
};

type Render = Box<dyn FnMut(&mut [f32]) + Send>;

/// A stream on the default output device. It plays from [`start`](Self::start) until dropped.
pub struct LowLatencyOutput {
    /// Frames rendered at a time
    pub period: u32,
    render_tx: mpsc::Sender<Render>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LowLatencyOutput {
    /// Open the default device with a period of about `buffer_size` frames. Fails if the device
    /// can't run faster than the default period, or that wouldn't be needed for `buffer_size`.
    pub fn open(buffer_size: u32, sample_rate: u32, channels: u32) -> Result<Self, String> {
        let (render_tx, render_rx) = mpsc::channel::<Render>();
        let (opened_tx, opened_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();

        // All COM objects stay on this thread
        let thread = std::thread::Builder::new()
            .name("wasapi_low_latency_out".into())
            .spawn(move || {
                let device = match Device::open(buffer_size, sample_rate, channels) {
                    Ok(device) => device,
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                let _ = opened_tx.send(Ok(device.period));
                if let Ok(mut render) = render_rx.recv() {
                    if let Err(e) = device.run(&mut *render, &thread_stop) {
                        eprintln!("Output stream error: {e}");
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        let period = opened_rx.recv().map_err(|e| e.to_string())??;
        Ok(Self { period, render_tx, stop, thread: Some(thread) })
    }

    /// Start playing what `render` writes to the interleaved buffers it's given
    pub fn start(self, render: impl FnMut(&mut [f32]) + Send + 'static) -> Self {
        let _ = self.render_tx.send(Box::new(render));
        self
    }
}

impl Drop for LowLatencyOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Never started: let the thread stop waiting for a renderer
        let _ = self.render_tx.send(Box::new(|_| {}));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Device {
    client: IAudioClient3,
    render_client: IAudioRenderClient,
    event: HANDLE,
    /// Frames the device's buffer holds
    buffer_frames: u32,
    period: u32,
    channels: usize,
}

impl Device {
    fn open(buffer_size: u32, sample_rate: u32, channels: u32) -> Result<Self, String> {
        let err = |e: Error| e.to_string();
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(err)?;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err)?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole).map_err(err)?;
            let client: IAudioClient3 = device.Activate(CLSCTX_ALL, None).map_err(err)?;

            let format = MixFormat(client.GetMixFormat().map_err(err)?);
            if !format.is_f32(sample_rate, channels) {
                return Err("the device's format isn't the expected one".into());
            }

            let (mut default, mut step, mut min, mut max) = (0, 0, 0, 0);
            client
                .GetSharedModeEnginePeriod(format.0, &mut default, &mut step, &mut min, &mut max)
                .map_err(err)?;
            let period = choose_period(buffer_size, default, step, min)
                .ok_or_else(|| format!("{buffer_size} frames needs no shorter period than {default} (shortest: {min})"))?;

            client
                .InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, format.0, None)
                .map_err(err)?;
            let buffer_frames = client.GetBufferSize().map_err(err)?;
            let render_client = client.GetService().map_err(err)?;
            let event = CreateEventW(None, false, false, None).map_err(err)?;
            let device = Self { client, render_client, event, buffer_frames, period, channels: channels as usize };
            device.client.SetEventHandle(event).map_err(err)?;
            Ok(device)
        }
    }

    fn run(&self, render: &mut dyn FnMut(&mut [f32]), stop: &AtomicBool) -> windows::core::Result<()> {
        unsafe {
            // Best effort: it plays at normal priority too, only less reliably
            let mut task_index = 0;
            let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index);

            self.fill(render)?;
            self.client.Start()?;
            while !stop.load(Ordering::Relaxed) {
                match WaitForSingleObject(self.event, 200) {
                    // After a timeout, `fill` reports whether the device is gone
                    WAIT_OBJECT_0 | WAIT_TIMEOUT => self.fill(render)?,
                    _ => return Err(Error::from_thread()),
                }
            }
            self.client.Stop()
        }
    }

    /// Render as much as there's room for
    unsafe fn fill(&self, render: &mut dyn FnMut(&mut [f32])) -> windows::core::Result<()> {
        let frames = self.buffer_frames - self.client.GetCurrentPadding()?;
        if frames > 0 {
            let data = self.render_client.GetBuffer(frames)? as *mut f32;
            render(std::slice::from_raw_parts_mut(data, frames as usize * self.channels));
            self.render_client.ReleaseBuffer(frames, 0)?;
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

/// The period to use for a requested buffer size: a multiple of `step` from `min`, or `None` if it
/// isn't shorter than the default
fn choose_period(buffer_size: u32, default: u32, step: u32, min: u32) -> Option<u32> {
    let period = buffer_size.next_multiple_of(step.max(1)).max(min);
    (period < default).then_some(period)
}

struct MixFormat(*mut WAVEFORMATEX);

impl MixFormat {
    unsafe fn is_f32(&self, sample_rate: u32, channels: u32) -> bool {
        let format = self.0.read_unaligned();
        let tag = format.wFormatTag as u32;
        let float = tag == WAVE_FORMAT_IEEE_FLOAT
            || tag == WAVE_FORMAT_EXTENSIBLE && {
                let extensible = (self.0 as *const WAVEFORMATEXTENSIBLE).read_unaligned();
                let sub_format = extensible.SubFormat;
                sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            };
        float
            && format.wBitsPerSample == 32
            && format.nSamplesPerSec == sample_rate
            && format.nChannels as u32 == channels
    }
}

impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const _)) }
    }
}

#[cfg(test)]
mod tests {
    use super::choose_period;

    #[test]
    fn periods_fit_the_device() {
        // As reported by a typical driver: default 480, in steps of 32 from 128
        assert_eq!(choose_period(64, 480, 32, 128), Some(128));
        assert_eq!(choose_period(128, 480, 32, 128), Some(128));
        assert_eq!(choose_period(250, 480, 32, 128), Some(256));
        assert_eq!(choose_period(512, 480, 32, 128), None);
        // A driver without low-latency support
        assert_eq!(choose_period(128, 480, 480, 480), None);
    }
}
