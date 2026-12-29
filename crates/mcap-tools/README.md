# Reading and writing MCAP in Rust

Write standard, indexed MCAP recordings with independently buffered channel
groups. Keep camera video separate from robot state and other telemetry so
indexed readers can select the data they need. Built on the official Rust
`mcap` writer, which owns compression, CRCs, indexes and format serialization.

- `GroupedWriter` and `WriterOptions`: per-group chunk targets, optional
  age-based flushing, zstd or uncompressed chunks, metadata and attachments.
- `messages`: ROS 2 `sensor_msgs/msg/JointState` CDR encoding and batch decoding, `CompressedVideo`
  encoding as Foxglove protobuf or ROS 2 CDR, and `CompressedVideoCodec` for
  reading and rewriting a channel's video messages through its schema.
  Use `decode_view()` to borrow the video bytes or `inspect_h264()` to
  inspect a single picture and repair a missing delimiter.
- `h264::access_units` splits Annex B streams at delimiters and inspects
  single pictures. The returned slices borrow the original bytes. Prepend
  `repair_prefix()` to the picture to supply a missing delimiter.
- `video_timing::FrameClock` accepts capture times and duration limits in
  `Nanoseconds`. Call `advance` with each timestamp after the first and `finish`
  for the final frame. Each interval's `mp4_timing()` returns `Mp4Timing`
  with `pts` and `duration` in `Mp4Ticks` and `elapsed` in `Milliseconds`.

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
indexes, the reader scans the data section for record positions. The ordering
buffer charges each message's payload, header, vector handle and ordering key
against the chunk byte limit, including messages with empty payloads.

For log times alone, use `Recording::timestamp_index()` and call
`log_times(id)` on the returned index. This reads
[message indexes](../../docs/behavior.md#read-indexed-timestamps)
without decompressing or validating payloads.

For multiple channels, pass `reader::batches::BatchOptions` to
`Recording::batches`. A supported index returns a reader whose
`next_batch()?` yields per-channel log times, publish times and payloads.
Use `Recording::batches_with` and a `PayloadStorage` implementation to
copy payloads directly into another runtime's buffers.
The end time is exclusive. Use `reader::integrity::verify_integrity` for
a full check of indexed message records and stored chunk CRCs. The
[behavior reference](../../docs/behavior.md#read-indexed-batches)
describes the read limits.

For ROS 2 IMU and odometry, call `messages::telemetry::TelemetryBatch::for_schema`
with the recorded schema name and definition. Push the CDR payloads and use
`into_columns()` for fixed-width numeric fields in input order. Use
`TelemetryBatch::for_fields` to select paths while validating every row.
`push_with_child_frame_id()` also returns the borrowed Odometry child frame
identifier for that row.

For standard ROS 2 joint data, `Recording::joint_state_channel(id, start_ns, end_ns)`
uses an inclusive start and an optional exclusive end. It returns `Ok(None)`
for an unsupported layout. The snapshot retains timestamps and payloads until
dropped. Feed each payload to `messages::joint_state::JointStateBatch::push`
to collect native-endian numeric columns. For bounded streaming, use
`messages::joint_state::supports_schema` on a CDR channel's `ros2msg`
schema and feed `next_message()` payloads into batches of your chosen size.

For video export, construct `reader::camera::CameraLimits` with `from_seconds`.
Pass the limits to `CameraReader::new` to select a camera and read batches of
timed frames. Use `channel()` and `start_timestamp()` for the selected metadata.
Python converts its exclusive end time to the final included nanosecond.

Wrap the reader in `reader::camera::export::CameraExport` to prepare H.264,
JPEG, PNG or contiguous raw frames. When `adapter_schema()` returns a schema,
supply a decoder for that binary layout. Use the callback's `CameraKind` and
`CameraMessage::from_fields` to parse its result. Call `check_size` with the
codec's dimensions before writing each decoded picture or changed H.264
configuration.

A channel returns `Ok(None)` at the end of the range. Camera and export readers
return an empty batch. After a read, decode, or size check fails, subsequent
reads return `ReadError::Failed`. Reopen the recording to start again.

Maintained by Hebbian Robotics under Apache-2.0. This is an independent project,
not an official Foxglove product.
