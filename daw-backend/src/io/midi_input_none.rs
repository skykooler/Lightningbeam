//! For Android, where midir can't be used: no MIDI devices

use crate::audio::track::TrackId;
use crate::command::Command;

pub struct MidiInputManager;

impl MidiInputManager {
    pub fn new(_command_tx: rtrb::Producer<Command>) -> Result<Self, String> {
        Ok(Self)
    }

    pub fn set_active_track(&self, _track_id: Option<TrackId>) {}

    pub fn device_count(&self) -> usize {
        0
    }
}
