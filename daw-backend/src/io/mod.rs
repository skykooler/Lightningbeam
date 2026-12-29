pub mod audio_file;
pub mod midi_file;
#[cfg_attr(target_os = "android", path = "midi_input_none.rs")]
pub mod midi_input;
pub mod wav_writer;
#[cfg(sailfish)]
pub mod pulse_output;
#[cfg(windows)]
pub mod wasapi_output;

pub use audio_file::{AudioFile, AudioFormat, AudioMetadata, WavHeaderInfo, WaveformChunk, WaveformChunkKey, WaveformPeak, parse_wav_header, read_metadata};
pub use midi_file::load_midi_file;
pub use midi_input::MidiInputManager;
pub use wav_writer::WavWriter;
