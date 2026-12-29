//! Shared offline rendering, WebRTC audio encoding, state storage, and descriptor helpers for external plugin hosts (AU / VST3).
pub mod audio;
pub mod descriptor;
pub mod state;
pub mod timeline;

pub use audio::encode_sound;
pub use state::{INLINE_STATE_LIMIT, StateStore};
pub use timeline::{BLOCK_SIZE, OfflineHost, RenderPlan, TimelineEvent, render_offline};
