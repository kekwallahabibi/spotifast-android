//! Spotifast UI: a sleek, Spotify-inspired dark interface built entirely from
//! safe Rust with zero external crates.
//!
//! The crate is organized around a platform-agnostic draw list:
//!
//! * [`draw_list`] - batched quad primitives shared by every renderer.
//! * [`font`] - embedded Figtree (Regular & Bold) baked from TrueType
//!   outlines into one anti-aliased glyph atlas.
//! * [`ttf`] - pure-Rust TrueType outline parser and scanline rasterizer.
//! * [`app`] - screen state, input handling, kinetic scrolling, audio playback
//!   and the virtualized 10,000-track library.
//! * [`sw_render`] - CPU rasterizer used for headless verification and PNG
//!   screenshots on Linux (the Android backend consumes the same draw list
//!   through GLES 3.0).

#![forbid(unsafe_code)]

pub mod app;
pub mod draw_list;
pub mod font;
pub mod sw_render;
pub mod ttf;
pub mod worker;

pub use app::{InputEvent, PerfSummary, PlatformAction, Screen, SpotifastApp};
pub use draw_list::{ClipRect, DrawCmd, DrawKind, DrawList};
pub use sw_render::SoftwareRenderer;
pub use worker::{DataWorker, WorkError, WorkKind, WorkResult};
