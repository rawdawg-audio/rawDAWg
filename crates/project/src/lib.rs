//! Editable project model (PROJECT_FORMAT.md). Pure data: no DSP objects,
//! no runtime pointers, no device or GUI dependencies.

pub mod arrangement;
pub mod assets;
pub mod commands;
pub mod compare;
pub mod lock;
pub mod model;
pub mod persist;
pub mod plugin_state;
pub mod preset;
pub mod replace;
pub mod routing;
pub mod smf;
pub mod validate;

pub use commands::{Command, CommandError, GestureOwner, History};
pub use model::*;
pub use persist::{PersistError, autosave, load_project_dir, recovery_candidates, save_as, save_as_locked, save_project_dir, save_project_in_place};
pub use validate::{ValidationError, validate};

/// Current schema version written by this build.
pub const SCHEMA_VERSION: u32 = 1;
/// Maximum accepted `project.json` size in bytes.
pub const MAX_PROJECT_JSON_BYTES: usize = 64 * 1024 * 1024;
