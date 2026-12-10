//! Speech-to-text: upstream cloud providers and command providers (`speech/transcription/*`),
//! plus the Rust-own local transcribe.cpp backend (installer, loader, `stt transcribe`).

pub mod audio;
pub mod chunking;
pub mod cloud;
pub mod command;
pub mod local;
pub mod settings;
pub mod template;
pub mod transcriber;

pub use local::{QUANTS, SUPPORTED_LANGUAGES};
pub use settings::SttResult;
pub use transcriber::transcribe_audio;
