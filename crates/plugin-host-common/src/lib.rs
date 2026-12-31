//! Shared offline rendering, WebRTC audio encoding, state storage, descriptor, preset, and dynamic `.soraotoui` helpers for external plugin hosts (AU / VST3).
pub mod audio;
pub mod descriptor;
pub mod notes;
pub mod outputs;
pub mod presets;
pub mod state;
pub mod tempo;
pub mod timeline;
pub mod ui;

pub use audio::encode_sound;
pub use state::{INLINE_STATE_LIMIT, StateStore};
pub use timeline::{BLOCK_SIZE, OfflineHost, RenderPlan, TimelineEvent, render_offline};
