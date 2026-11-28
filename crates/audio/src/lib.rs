//! Host audio for recompiled N64 games.
//!
//! On the console a game's audio library builds a list of 64-bit commands
//! each frame and hands it to the RSP, whose audio microcode decodes ADPCM
//! samples, resamples, applies volume envelopes and mixes into a stereo
//! buffer in RAM. The game then gives that buffer to the audio interface
//! (AI), which plays it at the frequency the game chose.
//!
//! This crate does both halves on the host:
//!
//! - [`AudioRsp::run`] interprets a command list against guest RAM. Call it
//!   where the game starts an audio task on the RSP. Make the interpreter
//!   with [`AudioRsp::new`] for games on the standard audio library, or
//!   [`AudioRsp::n_audio`] for games on the alternative `n_audio` library,
//!   whose microcode has its own command layout.
//! - The finished buffers the game queues on the audio interface go to a
//!   [`Wav`] file and, with the `speaker` feature, to the default output
//!   device through `Speaker`.
//!
//! Playback runs at the rate the game asks for; nothing here changes game
//! timing.

#![forbid(unsafe_code)]

mod out;
mod rsp;
mod synth;
mod wav;

#[cfg(feature = "speaker")]
pub use out::Speaker;
pub use rsp::AudioRsp;
pub use wav::Wav;
