//! Hardware-independent core of wayofaiming.
//!
//! - [`detect`]: find the black aiming mark in a grayscale frame and turn it
//!   into an aim point in millimetres.
//! - [`shot`]: detect shots in microphone samples.
//! - [`session`]: merge aim trace and shots into scored shots with metrics.
//! - [`sound`]: learned trigger sound, to ignore other noises.
//! - [`series`]: series of shots and group statistics for the overview.
//! - [`target`]: target geometry and decimal scoring.
//! - [`storage`]: saving and loading sessions and settings as JSON.
//! - [`version`]: release version numbers for the update check.

pub mod detect;
pub mod series;
pub mod session;
pub mod shot;
pub mod sound;
pub mod storage;
pub mod target;
pub mod version;
