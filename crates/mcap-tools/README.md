# Reading and writing MCAP in Rust

Write standard, indexed MCAP recordings with independently buffered channel
groups. Keep camera video separate from robot state and other telemetry so
indexed readers can select the data they need. Built on the official Rust
`mcap` writer, which owns compression, CRCs, indexes and format serialization.

- `GroupedWriter` and `WriterOptions`: per-group chunk targets, optional
  age-based flushing, zstd or uncompressed chunks, metadata and attachments.
- `messages`: ROS 2 `sensor_msgs/msg/JointState` CDR encoding, `CompressedVideo`
  encoding as Foxglove protobuf or ROS 2 CDR, and `CompressedVideoCodec` for
  reading and rewriting a channel's video messages through its schema.
- `h264::access_units` splits Annex B streams at delimiters and inspects
  single pictures. The returned slices borrow the original bytes. Prepend
  `repair_prefix()` to the picture to supply a missing delimiter.
- `video_timing::FrameClock` converts nanosecond capture times to intervals.
  Call `advance` with each timestamp after the first and `finish` for the
  final frame. Each interval provides `mp4_timing()` for microsecond tracks.

The crate is available through a pinned Git dependency and is not yet published
to crates.io. See the [repository documentation](https://github.com/Hebbian-Robotics/mcap-tools#readme)
for usage and source, the `hebbian-mcap` Python package on
[PyPI](https://pypi.org/project/hebbian-mcap/), and optional MCAP-to-MP4 video export.
Python and Rust share this writer implementation; the Rust crate does not
require the Python video-export dependencies.

The default Cargo features are `messages` for message codecs, H.264 inspection
and frame timing, and `lz4` for LZ4 compression in the re-exported `mcap` API.
For a writer-only
dependency, set `default-features = false`. Zstd and uncompressed output remain
available. Enable `messages` or `lz4` individually if you need those capabilities.

## Read a channel in log-time order

Enable the optional `reader` feature for bounded, seekable reads. It enables
`messages` and supports uncompressed, LZ4 and Zstd chunks. Open a file with
`reader::Recording::open(path, maximum_chunk_bytes)` and select a channel ID
from `summary().channels`. Call `channel(id, first_ns..=last_ns)` with inclusive
log times. Each `next_message()?` returns the original message header and payload
until the selected range ends. The file must have a summary. If it has no chunk
indexes, the reader scans the data section for record positions.

For video export, `reader::camera::CameraReader` selects a camera topic and
returns batches of frames with MP4 timestamps and durations. Wrap the reader in
`reader::camera::export::CameraExport` to prepare H.264, JPEG, PNG or contiguous
raw frames. Supply a decoder for custom binary layouts and call `check_size`
with the codec's dimensions before writing each decoded picture or changed
H.264 configuration. Python converts its exclusive end time to the final
included nanosecond.

Maintained by Hebbian Robotics under Apache-2.0. This is an independent project,
not an official Foxglove product.
