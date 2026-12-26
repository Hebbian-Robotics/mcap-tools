# MCAP tool behavior

This page documents the buffering and export behavior added by this project.
The upstream writer owns format serialization; use the
[MCAP specification](https://mcap.dev/spec) for record layouts and indexes.

## Grouped writer

- Message times are Unix nanoseconds. Publish time defaults to log time;
  sequence numbers and supplied timestamps are preserved.
- Each group has its own chunk target. Groups flush in registration order at
  finish, or when they exceed their size target. Rust callers can set a maximum
  buffer age, checked on writes rather than by a background timer.
- Metadata and attachments flush pending messages before they are written.
- Grouping changes physical message order. Use indexed, log-time-ordered reads
  when time order is required. Schema/channel-only chunks may contain no messages.
- For path outputs Rust creates a temporary file beside the destination,
  writes directly to it and atomically replaces the destination on success.
  Successful finish writes and flushes the footer. Caller-owned Python streams
  remain open. Dropping a writer abandons buffered messages. A partial write
  failure prevents the writer from finalizing the archive.

`GroupedWriter` and `WriterOptions` are the Rust entry points;
`GroupedMcapWriter` is the Python adapter.

## Standard messages

Message helpers encode ROS 2 `JointState` CDR and `CompressedVideo` as Foxglove
protobuf or ROS 2 `foxglove_msgs/msg/CompressedVideo` CDR.
A `JointState` always carries positions; velocities and efforts are each either
omitted or given once per joint.

`CompressedVideoCodec` reads and rewrites the video messages of one channel. Create
it from the channel's `message_encoding` and its schema's encoding, name and data.

- CDR channels need a `ros2msg` schema with a `uint8[] data` field and a
  `string format` field. `timestamp` and `frame_id` are read when the schema
  declares them. `wstring` fields and `ros2idl` schemas are not supported.
- CDR messages are read through the channel's schema, so fields a recorder
  added are located correctly. Little-endian and big-endian plain CDR are accepted.
- Protobuf messages are read by Foxglove field numbers.
- Replacing a payload keeps the stored bytes of every other field, including
  fields outside the standard schema, and keeps a CDR message's byte order.
- A protobuf message without a timestamp decodes to no timestamp.

## H.264 picture inspection

Use `hebbian_mcap.h264.PictureCodingScanner.update(access_unit)` once per
complete Annex B access unit, in decode order. Call `result()` at any time
for a snapshot of picture count, B-picture count, longest B-picture run and
trailing B-picture count. Start a new scanner for each independent stream.

The Rust scanner retains counters only. It groups slices by
`first_mb_in_slice == 0` and counts a picture as B if any slice is B.
It reads just the first two slice fields and does not validate the full
bitstream. Invalid slice headers raise `ValueError` and leave the previous
result intact. Arbitrary byte chunks that split NAL units are unsupported.

Use `split_annex_b_stream` when a stream already has access-unit delimiters.
Leading parameter sets stay with the first picture. Use
`inspect_and_delimit_access_unit` when the caller knows the picture boundary.
It returns the original bytes with a missing delimiter prepended, plus the
coding scan. Neither operation re-encodes video.

## Video export

The exporter reads Foxglove video/image and ROS 2 camera messages encoded as JSON,
protobuf or CDR. Choose an exact topic when the file declares multiple cameras.
For the two bundled `CompressedVideo` schemas, it uses `CompressedVideoCodec`.
Rust orders messages, reads JSON byte arrays and base64 payloads, validates
frame layouts, removes row padding and prepares H.264 packets. PyO3 releases
the GIL during batch preparation and reacquires it for dynamic protobuf and
ROS 2 decoders. PyAV handles codec and MP4 operations. Rust closes the muxer
before publishing the staged video with a hard link. Publication fails if a
destination already exists, including a dangling symlink.

| Input | Output behavior |
| --- | --- |
| H.264 without B-frames | Remux to MP4, repairing access-unit delimiters when needed |
| Supported raw RGB/gray or JPEG/PNG images | Encode lossless RGB H.264 |
| Resolution changes or fewer than two frames | Reject the export |

Optional `start_ns` and `end_ns` select a half-open range of absolute MCAP
log times. The reader skips unrelated indexed chunks and filters messages
inside overlapping chunks before decoding or counting frames. No implicit
keyframe preroll is added. The first selected H.264 frame must carry an IDR
and SPS/PPS. A range with no frames or just one frame cannot be exported.

The Rust clock rounds timestamps relative to the first capture to the nearest
microsecond. Each frame ends at the next rounded timestamp, so rounding errors
do not accumulate. The final frame repeats the preceding nanosecond interval.
The exporter rejects non-increasing timestamps and gaps that round to zero
or exceed 2,147,483,647 ticks. Failed exports preserve the source and existing output.

`CameraExportLimits` bounds dimensions, duration and average frame rate.
JPEG and PNG dimensions are read from their headers and checked before decoding,
and the decoder cannot allocate a larger picture than the checked header.

Individual camera payloads are limited to 32 MiB before decoding.
`maximum_chunk_bytes`, 48 MiB by default, bounds each MCAP record the exporter
reads, each chunk's decompressed size and the camera messages buffered across
overlapping chunks. The ordering buffer counts payloads and the storage for
each message's header, ordering key and vector handle. Empty messages also
consume space. The limit excludes allocator and tree overhead. Chunks whose
compression frame and MCAP header disagree on size are rejected before
decompression. Raise the limit for recordings written
with larger chunk targets. Recordings without chunk indexes are scanned once for
record positions, then read in log-time order.

`PreparedMcapVideo` reports the selected topic, first log timestamp, duration and
output path. Native decoding is synchronous; applications needing a hard deadline
must provide process isolation.

For schema fields and H.264 packet requirements, see the official
[Foxglove video schema](https://docs.foxglove.dev/docs/sdk/schemas/compressed-video).

## Merge messages from several streams

`GroupedMcapWriter.write_merged` takes one iterable of
`(channel_id, log_time, data, publish_time, sequence)` entries. Register
destination channels and align clocks before calling it. Rust buffers one
call, orders messages by log time and topic, and keeps input order for
ties. Chunks remain grouped by channel group. Multiple calls sort their
own batches independently. The method preserves gaps and repeated samples.
