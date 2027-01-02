//! Audio engine: compiles a project into a prepared, bounded render plan and
//! renders it either in real time (behind `RenderSource`) or offline to a file.
//! The same `Engine::render_block` is used by both paths.

pub mod assets;
pub mod commands;
pub mod engine;
pub mod externals;
mod left_out;
mod monitor;
pub mod note_stage;
pub mod offline;
pub mod plan;
mod publish_lock;
pub mod record;
pub mod schedule;
pub mod stream;
pub mod timing;

pub use assets::{AssetResolver, NoAssets, ProjectAssetCache};
pub use commands::{EngineCommand, LiveInput, Recorded, RecordedEvent, TransportMode};
pub use engine::{BlockStamp, Engine, EngineHandle, EngineStatus, LiveInputSender, Playhead};
pub use externals::{ExternalPlugins, NoExternals, PluginRole, PreparedExternals};
pub use offline::{OfflineOptions, RenderStats, render_project, render_project_to_wav};
pub use plan::{CompileError, CompileOutput, Plan, compile, compile_with, fingerprint_state};
pub use record::Take;
