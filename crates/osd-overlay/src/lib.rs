//! The on-screen overlay: annotations the model draws and the agent cursor.
//!
//! [`Scene`] is the platform-independent bookkeeping. On Linux, [`install`] creates the
//! click-through window and returns an [`OverlayHandle`] that any thread can use to draw.

pub mod cursor;
mod scene;
mod linux;

pub use cursor::Mood;
pub use scene::{Scene, SceneChange, ShapeKey};
pub use linux::{OverlayHandle, install};
