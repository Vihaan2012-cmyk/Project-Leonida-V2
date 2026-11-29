//! Improvements to the running game: frame-rate and widescreen changes applied as code patches.
#![allow(unsafe_code)]

pub mod camera;
pub mod camera_mouse;
pub mod clock_floor;
pub mod diagnostics;
pub mod frame_timers;
pub mod framerate;
pub mod game_limiter;
pub mod output_size;
pub mod patch;
pub mod widescreen;
