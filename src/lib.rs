//! kiln: a small native USB / SD card image writer.
//!
//! The crate is split so that the parts that decide whether data gets destroyed are plain,
//! tested Rust: [`drive`] (selection policy), [`engine`] (write + verify against the
//! [`target::BlockTarget`] trait), [`source`] (streaming decompression) and [`bootcheck`].
//! [`platform`] holds the OS-specific code, [`job`] the elevated helper protocol, [`app`]
//! the egui interface and [`cli`] the command line.

pub mod app;
pub mod bootcheck;
pub mod cli;
pub mod drive;
pub mod engine;
pub mod hash;
pub mod icon;
pub mod job;
pub mod platform;
pub mod source;
pub mod target;
pub mod util;
