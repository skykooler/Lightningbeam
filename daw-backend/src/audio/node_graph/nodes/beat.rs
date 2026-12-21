use crate::audio::node_graph::{AudioNode, NodeCategory, NodePort, Parameter, ParameterUnit, SignalType};
use crate::audio::midi::MidiEvent;
use crate::time::Beats;

const PARAM_RESOLUTION: u32 = 0;
const PARAM_FREE_RUN: u32 = 1;

const DEFAULT_BPM: f32 = 120.0;
const DEFAULT_BEATS_PER_BAR: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BeatResolution {
    Whole = 0,      // 1/1
    Half = 1,       // 1/2
    Quarter = 2,    // 1/4
    Eighth = 3,     // 1/8
    Sixteenth = 4,  // 1/16
    QuarterT = 5,   // 1/4 triplet
    EighthT = 6,    // 1/8 triplet
}

impl BeatResolution {
    fn from_f32(value: f32) -> Self {
        match value.round() as i32 {
            0 => BeatResolution::Whole,
            1 => BeatResolution::Half,
            2 => BeatResolution::Quarter,
            3 => BeatResolution::Eighth,
            4 => BeatResolution::Sixteenth,
            5 => BeatResolution::QuarterT,
            6 => BeatResolution::EighthT,
            _ => BeatResolution::Quarter,
        }
    }

    /// How many subdivisions per quarter note beat
    fn subdivisions_per_beat(&self) -> f64 {
        match self {
            BeatResolution::Whole => 0.25,     // 1 per 4 beats
            BeatResolution::Half => 0.5,       // 1 per 2 beats
            BeatResolution::Quarter => 1.0,    // 1 per beat
            BeatResolution::Eighth => 2.0,     // 2 per beat
            BeatResolution::Sixteenth => 4.0,  // 4 per beat
            BeatResolution::QuarterT => 1.5,   // 3 per 2 beats (triplet)
            BeatResolution::EighthT => 3.0,    // 3 per beat (triplet)
        }
    }
}

/// A position in beats that follows the timeline while playing, and runs on at the project tempo
/// while stopped.
pub struct BeatClock {
    bpm: f32,
    /// Playback time in beats, set by the graph before process()
    playback_time: Beats,
    playing: bool,
    /// Free-running beat accumulator for when playback is stopped
    free_run_time: Beats,
}

impl BeatClock {
    pub fn new(bpm: f32) -> Self {
        Self { bpm, playback_time: Beats::ZERO, playing: false, free_run_time: Beats::ZERO }
    }

    pub fn sync(&mut self, time: Beats, bpm: f32, playing: bool) {
        self.playback_time = time;
        self.playing = playing;
        self.bpm = bpm;
    }

    /// Advance by a block, returning the position in beats at its start and the beats per sample.
    pub fn next_block(&mut self, frames: usize, sample_rate: u32) -> (f64, f64) {
        let start = if self.playing { self.playback_time } else { self.free_run_time };

        let beats_per_sample = self.bpm as f64 / 60.0 / sample_rate as f64;
        // Always ticks, so it's ready when playback stops
        self.free_run_time += Beats(frames as f64 * beats_per_sample);
        (start.0, beats_per_sample)
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.bpm);
    }
}

/// Beat clock node — generates tempo-synced CV signals.
///
/// BPM and time signature are synced from the project document via SetTempo.
/// When playing: synced to timeline position.
/// When stopped: free-runs continuously at the project BPM, or with Free Run off, holds still with
/// the gate closed.
///
/// Outputs:
/// - BPM: constant CV proportional to tempo (bpm / 240)
/// - Beat Phase: sawtooth 0→1 per beat subdivision
/// - Bar Phase: sawtooth 0→1 per bar (uses project time signature)
/// - Gate: 1.0 for first half of each subdivision, 0.0 otherwise
pub struct BeatNode {
    name: String,
    clock: BeatClock,
    beats_per_bar: u32,
    resolution: BeatResolution,
    free_run: bool,
    /// Beat and bar phase last put out, held while stopped
    phases: (f32, f32),
    inputs: Vec<NodePort>,
    outputs: Vec<NodePort>,
    parameters: Vec<Parameter>,
}

impl BeatNode {
    pub fn new(name: impl Into<String>) -> Self {
        let inputs = vec![];

        let outputs = vec![
            NodePort::new("BPM", SignalType::CV, 0),
            NodePort::new("Beat Phase", SignalType::CV, 1),
            NodePort::new("Bar Phase", SignalType::CV, 2),
            NodePort::new("Gate", SignalType::CV, 3),
        ];

        let parameters = vec![
            Parameter::new(PARAM_RESOLUTION, "Resolution", 0.0, 6.0, 2.0, ParameterUnit::Generic),
            Parameter::new(PARAM_FREE_RUN, "Free Run", 0.0, 1.0, 1.0, ParameterUnit::Generic),
        ];

        Self {
            name: name.into(),
            clock: BeatClock::new(DEFAULT_BPM),
            beats_per_bar: DEFAULT_BEATS_PER_BAR,
            resolution: BeatResolution::Quarter,
            free_run: true,
            phases: (0.0, 0.0),
            inputs,
            outputs,
            parameters,
        }
    }

    pub fn sync(&mut self, time: Beats, bpm: f32, beats_per_bar: u32, playing: bool) {
        self.clock.sync(time, bpm, playing);
        self.beats_per_bar = beats_per_bar;
    }
}

impl AudioNode for BeatNode {
    fn category(&self) -> NodeCategory {
        NodeCategory::Utility
    }

    fn inputs(&self) -> &[NodePort] {
        &self.inputs
    }

    fn outputs(&self) -> &[NodePort] {
        &self.outputs
    }

    fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }

    fn set_parameter(&mut self, id: u32, value: f32) {
        match id {
            PARAM_RESOLUTION => self.resolution = BeatResolution::from_f32(value),
            PARAM_FREE_RUN => self.free_run = value >= 0.5,
            _ => {}
        }
    }

    fn get_parameter(&self, id: u32) -> f32 {
        match id {
            PARAM_RESOLUTION => self.resolution as i32 as f32,
            PARAM_FREE_RUN => self.free_run as u8 as f32,
            _ => 0.0,
        }
    }

    fn process(
        &mut self,
        _inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        _midi_inputs: &[&[MidiEvent]],
        _midi_outputs: &mut [&mut Vec<MidiEvent>],
        sample_rate: u32,
    ) {
        if outputs.len() < 4 {
            return;
        }

        let bpm_cv = (self.clock.bpm / 240.0).clamp(0.0, 1.0);
        let len = outputs[0].len();
        let subs_per_beat = self.resolution.subdivisions_per_beat();
        let (start, beats_per_sample) = self.clock.next_block(len, sample_rate);

        if !self.clock.playing && !self.free_run {
            outputs[0].fill(bpm_cv);
            outputs[1].fill(self.phases.0);
            outputs[2].fill(self.phases.1);
            outputs[3].fill(0.0);
            return;
        }

        for i in 0..len {
            let beat_pos = start + i as f64 * beats_per_sample;

            // Beat subdivision phase: 0→1 sawtooth
            let sub_phase = ((beat_pos * subs_per_beat) % 1.0) as f32;

            // Bar phase: 0→1 over one bar (beats_per_bar beats)
            let bar_phase = ((beat_pos / self.beats_per_bar as f64) % 1.0) as f32;

            // Gate: high for first half of each subdivision
            let gate = if sub_phase < 0.5 { 1.0f32 } else { 0.0 };

            outputs[0][i] = bpm_cv;
            outputs[1][i] = sub_phase;
            outputs[2][i] = bar_phase;
            outputs[3][i] = gate;
            self.phases = (sub_phase, bar_phase);
        }
    }

    fn reset(&mut self) {
        self.clock.reset();
        self.phases = (0.0, 0.0);
    }

    fn node_type(&self) -> &str {
        "Beat"
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn clone_node(&self) -> Box<dyn AudioNode> {
        Box::new(Self {
            name: self.name.clone(),
            clock: BeatClock::new(self.clock.bpm),
            beats_per_bar: self.beats_per_bar,
            resolution: self.resolution,
            free_run: self.free_run,
            phases: (0.0, 0.0),
            inputs: self.inputs.clone(),
            outputs: self.outputs.clone(),
            parameters: self.parameters.clone(),
        })
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::node_graph::nodes::SequencerNode;

    const FRAMES: usize = 480;

    /// One block at 120 BPM: the last beat phase and gate, and the notes a sequencer on the beat
    /// phase plays, as (note, is_on)
    fn block(beat: &mut BeatNode, seq: &mut SequencerNode, time: f64, playing: bool) -> (f32, f32, Vec<(u8, bool)>) {
        let mut out = vec![vec![0.0; FRAMES]; 4];
        beat.sync(Beats(time), 120.0, 4, playing);
        beat.process(&[], &mut out.iter_mut().map(|b| &mut b[..]).collect::<Vec<_>>(), &[], &mut [], 48000);
        let mut midi = Vec::new();
        seq.sync(playing);
        seq.process(&[&out[1]], &mut [], &[], &mut [&mut midi], 48000);
        (out[1][FRAMES - 1], out[3][FRAMES - 1], midi.iter().map(|e| (e.data1, e.is_note_on())).collect())
    }

    fn nodes(free_run: bool) -> (BeatNode, SequencerNode) {
        let (mut beat, mut seq) = (BeatNode::new("Beat"), SequencerNode::new("Seq"));
        beat.set_parameter(PARAM_FREE_RUN, free_run as u8 as f32);
        seq.set_parameter(7, 1.0); // lowest row, first step
        (beat, seq)
    }

    #[test]
    fn free_run_ticks_while_stopped() {
        let (mut beat, mut seq) = nodes(true);
        let first = block(&mut beat, &mut seq, 0.0, false);
        assert_eq!(first.2, vec![(48, true)]);
        assert!(block(&mut beat, &mut seq, 0.0, false).0 > first.0);
    }

    #[test]
    fn holding_starts_and_stops_with_the_transport() {
        let (mut beat, mut seq) = nodes(false);
        assert_eq!(block(&mut beat, &mut seq, 0.0, false), (0.0, 0.0, vec![]));

        let (phase, gate, notes) = block(&mut beat, &mut seq, 0.0, true);
        assert!(phase > 0.0 && gate == 1.0);
        assert_eq!(notes, vec![(48, true)]);

        // Stopping sends the playhead back to 0, but mustn't leave a note hanging or play another
        assert_eq!(block(&mut beat, &mut seq, 0.0, false), (phase, 0.0, vec![(48, false)]));
        assert_eq!(block(&mut beat, &mut seq, 0.0, false), (phase, 0.0, vec![]));

        // Playing again picks the step back up
        assert_eq!(block(&mut beat, &mut seq, 0.1, true).2, vec![(48, true)]);
    }
}
