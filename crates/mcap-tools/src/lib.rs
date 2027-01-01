//! Generic grouped MCAP writing and standard message encodings.
#[cfg(feature = "messages")]
pub use framekit::{h264, video_timing};
#[cfg(feature = "messages")]
pub mod messages;
mod writer;
pub use mcap;
pub use writer::{GroupedWriter, WriterOptions};

#[cfg(feature = "reader")]
pub mod reader;

// Opcode, record length, channel ID, sequence, log time, and publish time.
const MESSAGE_RECORD_OVERHEAD: usize = 1 + 8 + 2 + 4 + 8 + 8;
