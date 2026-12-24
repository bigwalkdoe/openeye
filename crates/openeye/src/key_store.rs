//! The API key the app keeps for itself.
//!
//! The key is read through the Secret Service API with a 0600 file fallback under
//! `$XDG_CONFIG_HOME/openeye` (or `~/.config/openeye`).

mod linux;

pub use linux::load;
