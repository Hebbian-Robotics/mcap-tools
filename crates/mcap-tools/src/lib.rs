//! Generic grouped MCAP writing and standard message encodings.
#[cfg(feature = "messages")]
pub mod messages;
mod writer;
pub use mcap;
pub use writer::{GroupedWriter, WriterOptions};
