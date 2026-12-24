//! Engine budgets (ARCHITECTURE.md §5). Configurable with a rebuild outside the
//! real-time thread; enforced before compilation, never silently truncated.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineLimits {
    pub max_mixer_channels: u32,
    pub max_processing_nodes: u32,
    pub max_voices_per_synth: u32,
    pub default_voices_per_synth: u32,
    pub max_layers_per_voice: u32,
    pub max_unison_per_layer: u32,
    /// Total simultaneous voice×oscillator budget for one synth instance.
    pub max_voice_oscillators: u32,
    pub max_scheduled_events_per_block: u32,
    pub max_control_messages_per_queue: u32,
    pub max_block_frames: u32,
    pub max_compensated_latency_seconds: f32,
    /// Internal feedback processing quantum in frames.
    pub feedback_quantum_frames: u32,
    /// Sends across the whole mixer the engine plays: the audio thread runs each one per block
    /// and matches them on every recompile. A project over it opens and edits, but does not play.
    #[serde(default = "default_max_sends")]
    pub max_sends: u32,
}

fn default_max_sends() -> u32 {
    EngineLimits::DEFAULT.max_sends
}

impl EngineLimits {
    pub const DEFAULT: EngineLimits = EngineLimits {
        max_mixer_channels: 128,
        max_processing_nodes: 512,
        max_voices_per_synth: 64,
        default_voices_per_synth: 32,
        max_layers_per_voice: 4,
        max_unison_per_layer: 8,
        max_voice_oscillators: 256,
        max_scheduled_events_per_block: 4096,
        max_control_messages_per_queue: 4096,
        max_block_frames: 8192,
        max_compensated_latency_seconds: 2.0,
        feedback_quantum_frames: 64,
        max_sends: 512,
    };

    /// Supported host block sizes (devices may negotiate other actual values;
    /// oversized callbacks are split into prepared chunks).
    pub const PREFERRED_BLOCK_SIZES: [u32; 7] = [32, 64, 128, 256, 512, 1024, 2048];
    pub const PREFERRED_BLOCK: u32 = 256;

    pub fn is_valid(&self) -> bool {
        self.max_mixer_channels >= 1
            && self.max_processing_nodes >= 2
            && self.max_voices_per_synth >= 1
            && self.default_voices_per_synth >= 1
            && self.default_voices_per_synth <= self.max_voices_per_synth
            && (1..=8).contains(&self.max_layers_per_voice)
            && (1..=16).contains(&self.max_unison_per_layer)
            && self.max_voice_oscillators >= 1
            && self.max_scheduled_events_per_block >= 16
            && self.max_control_messages_per_queue >= 16
            && self.max_block_frames >= 32
            && self.max_block_frames.is_power_of_two()
            && self.max_compensated_latency_seconds > 0.0
            && self.feedback_quantum_frames >= 1
            && self.feedback_quantum_frames.is_power_of_two()
            && self.max_sends >= 1
    }
}

impl Default for EngineLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The events rawDAWg gives a hosted plugin in one block at most under the default event budget
/// (a larger budget prepares the plan for more: `PrepareSpec::max_events`, review 6384937060),
/// and the events its exported plugins take in one process call whatever they are: a channel's
/// note stage's delivery bound (`rawdawg_audio_engine::note_stage::NoteStage::delivery_bound`,
/// ADR 0019) for the default event stage and the places it keeps for a panic of the whole graph
/// and for the 64 releases that can be owed from a block (review 6421030421) and the transport's
/// cancellation (review 6426295402): 2 x (4096 + 1 + 64 + 1) + 512 keys + 3 hold pedals on 16
/// MIDI channels. A test in the engine checks it.
pub const MAX_BLOCK_EVENTS: usize = 2 * (4096 + 1 + 64 + 1) + 512 + 3 * 16;

/// The exported plugins take releases (what ends a voice: note-offs, chokes, a pedal lifted, All
/// Notes Off) apart from other events: [`MAX_BLOCK_EVENTS`] other events and
/// [`RELEASE_ALLOWANCE`] releases in one process call (reviews 6318754212, 6324340546). A host
/// that sends more in a block loses events, never the end of a note that already sounds: past the
/// releases' allowance the block ends every note instead.
pub const RELEASE_RESERVE: usize = 512;

/// The releases the exported plugins take in one process call: what rawDAWg's host can send
/// (its allowance, all releases, and the note-offs of a panic it adds apart: 512 at most beyond
/// the notes passed on in the block), so they never refuse one of its events.
pub const RELEASE_ALLOWANCE: usize = MAX_BLOCK_EVENTS + RELEASE_RESERVE;

/// The most host events (and parameter points) the exported plugins look at in one process
/// call (review 6322210675): a host list longer than this is not read to its end. Since a
/// release past it would be missed, such a block ends with every note ended and every pedal
/// lifted (an all-notes-off of every source), so nothing is left sounding.
pub const MAX_INSPECTED_EVENTS: usize = 4 * MAX_BLOCK_EVENTS;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_valid() {
        assert!(EngineLimits::DEFAULT.is_valid());
        let mut l = EngineLimits::DEFAULT;
        l.max_block_frames = 1000;
        assert!(!l.is_valid());
    }
}
