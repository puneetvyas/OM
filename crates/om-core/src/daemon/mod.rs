//! Assembling the daemon: settings, secrets, instruments, feeds and background jobs.
//!
//! Everything that reads the environment, the Keychain or a fixed path lives here, so the library
//! takes its inputs as arguments and can be tested without them.

pub mod background;
pub mod demo;
pub mod history;
pub mod instruments;
pub mod kite;
pub mod paper;
pub mod secrets;
pub mod settings;
