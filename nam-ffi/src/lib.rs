use std::path::Path;

#[allow(dead_code)]
mod ffi {
    use std::os::raw::{c_char, c_float, c_int};

    #[cfg(windows)]
    type PathChar = u16; // wchar_t on Windows
    #[cfg(not(windows))]
    type PathChar = c_char; // char on Linux/macOS

    #[repr(C)]
    pub struct NeuralModel {
        _opaque: [u8; 0],
    }

    unsafe extern "C" {
        pub fn CreateModelFromFile(model_path: *const PathChar) -> *mut NeuralModel;
        pub fn DeleteModel(model: *mut NeuralModel);

        pub fn SetLSTMLoadMode(load_mode: c_int);
        pub fn SetWaveNetLoadMode(load_mode: c_int);
        pub fn SetAudioInputLevelDBu(audio_dbu: c_float);
        pub fn SetDefaultMaxAudioBufferSize(max_size: c_int);

        pub fn GetLoadMode(model: *mut NeuralModel) -> c_int;
        pub fn IsStatic(model: *mut NeuralModel) -> bool;
        pub fn SetMaxAudioBufferSize(model: *mut NeuralModel, max_size: c_int);
        pub fn GetRecommendedInputDBAdjustment(model: *mut NeuralModel) -> c_float;
        pub fn GetRecommendedOutputDBAdjustment(model: *mut NeuralModel) -> c_float;
        pub fn GetSampleRate(model: *mut NeuralModel) -> c_float;

        pub fn HasQualityScaling(model: *mut NeuralModel) -> bool;
        pub fn GetQualityScaleFactor(model: *mut NeuralModel) -> c_float;
        pub fn SetQualityScaleFactor(model: *mut NeuralModel, scale: c_float);

        pub fn Process(
            model: *mut NeuralModel,
            input: *mut c_float,
            output: *mut c_float,
            num_samples: usize,
        );
    }
}

#[derive(Debug)]
pub enum NamError {
    ModelLoadFailed(String),
}

impl std::fmt::Display for NamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NamError::ModelLoadFailed(path) => write!(f, "Failed to load NAM model: {}", path),
        }
    }
}

pub struct NamModel {
    ptr: *mut ffi::NeuralModel,
}

impl NamModel {
    /// Load a model from in-memory bytes by writing to a temp file first.
    /// The NAM C API only supports file-based loading.
    ///
    /// `name` is only a hint for diagnostics: the temp file gets a unique name (content hash and
    /// process id, so concurrent loads and same-named models never collide) and always ends in
    /// `.nam`, because NeuralAudio picks the loader from the extension. The model is fully read
    /// by the time `from_file` returns, so the temp file is removed straight away.
    pub fn from_bytes(name: &str, data: &[u8]) -> Result<Self, NamError> {
        use std::hash::{Hash, Hasher};
        let dir = std::env::temp_dir().join("lightningbeam-nam");
        std::fs::create_dir_all(&dir)
            .map_err(|e| NamError::ModelLoadFailed(format!("create_dir_all failed: {}", e)))?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        data.hash(&mut hasher);
        // Numbered, as another thread may be loading the same model
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_path = dir.join(format!("{:016x}-{}-{count}.nam", hasher.finish(), std::process::id()));
        std::fs::write(&file_path, data)
            .map_err(|e| NamError::ModelLoadFailed(format!("{name}: write failed: {}", e)))?;
        let result = Self::from_file(&file_path);
        let _ = std::fs::remove_file(&file_path);
        result.map_err(|e| match e {
            NamError::ModelLoadFailed(_) => NamError::ModelLoadFailed(name.to_string()),
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, NamError> {
        // The library fills its global tables during the first load, without a lock of its own
        use std::sync::{atomic::{AtomicBool, Ordering}, Mutex};
        static READY: AtomicBool = AtomicBool::new(false);
        static FIRST_LOAD: Mutex<()> = Mutex::new(());
        let _first = (!READY.load(Ordering::Acquire))
            .then(|| FIRST_LOAD.lock().unwrap_or_else(|e| e.into_inner()));

        let ptr = unsafe {
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                ffi::CreateModelFromFile(wide.as_ptr())
            }
            #[cfg(not(windows))]
            {
                use std::ffi::CString;
                let c_path = CString::new(path.to_string_lossy().as_bytes())
                    .map_err(|_| NamError::ModelLoadFailed(path.display().to_string()))?;
                ffi::CreateModelFromFile(c_path.as_ptr())
            }
        };
        if ptr.is_null() {
            return Err(NamError::ModelLoadFailed(path.display().to_string()));
        }
        READY.store(true, Ordering::Release);

        Ok(NamModel { ptr })
    }

    pub fn sample_rate(&self) -> f32 {
        unsafe { ffi::GetSampleRate(self.ptr) }
    }

    pub fn recommended_input_db(&self) -> f32 {
        unsafe { ffi::GetRecommendedInputDBAdjustment(self.ptr) }
    }

    pub fn recommended_output_db(&self) -> f32 {
        unsafe { ffi::GetRecommendedOutputDBAdjustment(self.ptr) }
    }

    /// True for slimmable NAM A2 models, which can trade quality for CPU.
    pub fn has_quality_scaling(&self) -> bool {
        unsafe { ffi::HasQualityScaling(self.ptr) }
    }

    pub fn quality_scale(&self) -> f32 {
        unsafe { ffi::GetQualityScaleFactor(self.ptr) }
    }

    /// 0.0 = fastest, 1.0 = best quality. No-op for non-slimmable models.
    /// Realtime-safe with the default (load-all) composite loading.
    pub fn set_quality_scale(&mut self, scale: f32) {
        if self.has_quality_scaling() {
            unsafe { ffi::SetQualityScaleFactor(self.ptr, scale.clamp(0.0, 1.0)) }
        }
    }

    pub fn set_max_buffer_size(&mut self, size: i32) {
        unsafe { ffi::SetMaxAudioBufferSize(self.ptr, size) }
    }

    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let len = input.len().min(output.len());
        if len == 0 {
            return;
        }
        // The C API takes mutable input pointer (even though it doesn't modify it).
        // Copy to a mutable scratch to avoid UB from casting away const.
        let mut input_copy: Vec<f32> = input[..len].to_vec();
        unsafe {
            ffi::Process(
                self.ptr,
                input_copy.as_mut_ptr(),
                output.as_mut_ptr(),
                len,
            );
        }
    }
}

impl Drop for NamModel {
    fn drop(&mut self) {
        unsafe { ffi::DeleteModel(self.ptr) }
    }
}

// SAFETY: NeuralModel is a self-contained C++ object with no thread-local state.
// It is safe to move between threads, but not to share across threads (no Sync).
unsafe impl Send for NamModel {}
