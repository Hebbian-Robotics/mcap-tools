#![doc = include_str!("../README.md")]
//! Inspect Annex B camera packets and preserve capture timestamps through remuxing.
//! No container reader, video decoder or Python runtime is required.
#![forbid(unsafe_code)]
pub mod h264;
pub mod image;
pub mod video_timing;
