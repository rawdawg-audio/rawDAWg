//! MIDI input (IO-01). Each device's callback thread parses its messages, assigns note
//! identities and offers every event to a tap (the direct route to the audio engine) before
//! queueing it for the coordinator thread, which displays it and maps controllers. A device's
//! velocity setting is applied there first (ADR 0023).

#[cfg(target_os = "linux")]
mod alsa_port;
pub mod input;
pub mod parser;
mod velocity;
mod velocity_book;

#[cfg(any(test, feature = "test-util"))]
pub use input::TestDevice;
pub use input::{LiveTap, MidiClock, MidiDeviceInfo, MidiEvent, MidiInputManager, MidiTime, TapFactory};
pub use parser::{MidiParser, NoteRegistry};
pub use velocity::VelocityAdjust;
pub use velocity_book::{KeptId, SavedVelocity};
