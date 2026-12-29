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
`encode_joint_state` requires a position for each joint. Velocities and
efforts can each be omitted or supplied once per joint.

`CompressedVideoCodec` reads and rewrites the video messages of one channel. Create
it from the channel's `message_encoding` and its schema's encoding, name and data.

- CDR channels need a `ros2msg` schema with a `uint8[] data` field and a
  `string format` field. `timestamp` and `frame_id` are read when the schema
  declares them. `wstring` fields and `ros2idl` schemas are not supported.
- CDR messages are read through the channel's schema, so fields a recorder
  added are located correctly. Little-endian and big-endian plain CDR are accepted.
- Protobuf messages are read by Foxglove field numbers. If the data field
  repeats, the last occurrence supplies the picture.
- Replacing a payload keeps the stored bytes of every other field, including
  fields outside the standard schema, and keeps a CDR message's byte order.
- A protobuf message without a timestamp decodes to no timestamp.

Use `codec.inspect_h264(message)` to inspect the video data without copying
the picture into Python. It expects `format == "h264"` and one coded picture.
Invalid messages, late or repeated access unit delimiters and other formats
raise `ValueError`. The returned `H264Picture` reports `is_keyframe`,
`has_parameter_sets` (both SPS and PPS) and `reorder_depth`. The caller
decides whether to accept B-pictures or missing parameter sets.

If the delimiter is missing, `picture.repaired_message` contains the complete
encoded message with a delimiter prepended to the video field. Otherwise
it is `None` and the original message can be reused.

## Read indexed batches

`open_batches(path, *, topics=None, channel_ids=None, start_ns=None, end_ns=None)`
returns an iterator over `(channel_id, topic, log_times, publish_times, payloads)`.
Both timestamps are native-endian unsigned 64-bit nanosecond buffers, and
`payloads` contains the original encoded messages as a list of bytes.
Log times ascend within each channel. Ties follow file order. Channels with
the same topic stay separate. The reader sorts selected messages within
each chunk and merges overlapping chunks by their next log time.

Each payload is copied directly from the chunk into immutable Python
`bytes` and stays valid after the reader advances or closes. The reader
borrows uncompressed chunk data from the record buffer. It releases the
GIL for file reads and decompression and holds it while placing a chunk's
selected messages into Python bytes.

Topic and channel selections intersect. Omit a filter to include everything,
or pass an empty list to select nothing. Time bounds select log times in
`[start_ns, end_ns)`. By default the reader uses the summary's definitions
and skips schema and channel records inside chunks.

The batch and single-channel readers skip unrelated chunks using the
channel IDs in the summary. If a channel appears in more indexed chunks
than it has messages, or a nonempty channel is absent from every index
in a fully indexed recording, they filter the records themselves instead.
This catches inconsistent counts. It cannot detect every incorrect index.

Set `validate_crcs=True` to check stored chunk CRCs and parse the embedded
schemas and channels while streaming. This applies to every record of those
types in each selected chunk, including records outside the requested time
window. Message channel IDs and nonzero channel schema IDs must resolve in
the summary. `BatchReader.validates_definitions` reports whether these
definition checks are enabled. To check all indexed chunks without
collecting batches, call [`verify_integrity`](#verify-indexed-chunks).

The reader flushes each channel after adding the message that reaches either
`max_messages` (default 1,024) or `max_bytes` (default 32 MiB of payloads).
An individual message can exceed the byte target. The final partial batches
follow the order of their first pending messages. Each channel can have
one pending batch, so total memory also depends on the number of channels.

`maximum_chunk_bytes` (default 256 MiB) limits record bodies, decompressed
chunks and the combined uncompressed size of chunks that overlap in time.
The reader returns `None` before iteration when the summary, statistics or
chunk index cannot support the request within these limits. An error after
iteration starts terminates the stream. Discard the iterator on failure.

## Read indexed timestamps

Open `index = open_timestamp_index(path)` once per recording. For each channel,
`index.log_times(channel_id)` returns a sorted buffer of native-endian unsigned
64-bit nanoseconds. Equal times stay in the result. Use
`memoryview(buffer).cast("Q")` to access the values. The index holds the file
open until you release it. Buffers remain usable independently.

Opening returns `None` for incomplete summaries, summary records over
256 MiB or missing message indexes.
A lookup returns `None` for an absent or empty channel, inconsistent counts,
invalid record lengths, offsets or time bounds, or a size limit. Each message
index can occupy up to 1 MiB and one timestamp column up to 32 MiB. In those
cases, read the messages to obtain the times.

This operation trusts the recorded index. It skips payloads and chunk CRCs,
so it can return timestamps even if a payload is damaged. Use
[validated batches](#read-indexed-batches) when you need the message contents
and CRC checks.

## Verify indexed chunks

`verify_integrity(path)` decompresses the chunks referenced by the summary,
checks each nonzero chunk CRC and parses schema, channel and message
records. Message channel IDs and nonzero channel schema IDs must resolve
in the summary. The scan does not compare individual message-index entries
with message headers, decode payloads, or verify attachments, unindexed
data or the data section CRC. It returns `None` on success. Invalid records
raise `ValueError`, and filesystem failures raise `OSError`. A missing chunk
index, unsupported compression or a record or chunk above 256 MiB requires
another reader and raises `NotImplementedError`.

## Decode Imu and Odometry payloads

For a ROS 2 CDR channel with a `ros2msg` schema, call
`decode_telemetry(schema.name, schema.data, payloads)`. The decoder compares
the recorded definition, including nested types, with standard
`sensor_msgs/msg/Imu` or `nav_msgs/msg/Odometry`. Other layouts return
`None`. Invalid CDR raises `ValueError` with the message index.

The result maps field paths to `(width, values)`. The native-endian
`float64` values follow payload order. Scalars such as
`linear_acceleration.x` have width 1. Each `pose.covariance` row contains
36 consecutive doubles. The default projection excludes the header and
frame identifiers.

Set `numeric_fields` to a list of exact paths to build only those columns.
An omitted list selects all numeric fields. The decoder ignores unknown paths
and returns each matching field once in schema order. It validates every
complete CDR message even with `numeric_fields=[]`. Use that empty list with
`include_child_frame_id=True` to read just the Odometry frame IDs.

Pass `include_child_frame_id=True` to receive `(columns, child_frame_ids)`
for a supported schema. For Odometry, `child_frame_ids` is a pair of buffers
in Arrow string layout. The first contains native-endian signed 32-bit byte
offsets starting at zero, one more offset than messages. The second contains
the concatenated UTF-8 bytes in input order. Empty strings repeat the
preceding offset. For Imu or strings exceeding the offset range in total,
`child_frame_ids` is `None` and the numeric columns remain available.

```python
from hebbian_mcap import decode_telemetry

columns = decode_telemetry(
    schema.name, schema.data, payloads, numeric_fields=["linear_acceleration.x"]
)
if columns is not None and "linear_acceleration.x" in columns:
    width, values = columns["linear_acceleration.x"]
    acceleration_x = memoryview(values).cast("d")
```

## Read numeric JointState data

Use `hebbian_mcap.read_joint_state_channel(path, channel_id)` to read one
ROS 2 channel by its numeric MCAP ID. The MCAP summary must list the
channel. The reader expects CDR messages and a standard
`sensor_msgs/msg/JointState` or `sensor_msgs/JointState` definition
in a `ros2msg` schema. It returns `None` for other encodings or layouts so
you can choose a different decoder. An unknown channel ID or a corrupt
MCAP record raises `ValueError`.

Optional `start_ns` and `end_ns` select MCAP log times in the half-open
interval `[start_ns, end_ns)`. The returned `JointStateChannel` holds the
selected messages in log-time order. Equal timestamps retain file order.
If a message in a loaded chunk falls outside its advertised time range,
the reader raises `ValueError`. Chunks excluded by the index are not inspected.
`len(channel)` is zero if no messages match. The `maximum_chunk_bytes`
limit (256 MiB by default) bounds individual records, decompressed chunks,
and the ordering buffer. Exceeding this limit raises `BufferError`. Use a
time window to limit the total data retained.

`channel.log_times` and `channel.publish_times` are native-endian `uint64`
byte buffers in nanoseconds. `channel.raw()` returns the CDR payloads as
`list[bytes]`. Both timestamps and raw payloads remain available if
`channel.decode()` raises `ValueError` for malformed CDR. If you already
have standard JointState payloads, `hebbian_mcap.decode_joint_states(payloads)`
decodes them in the order supplied.

Both decoders return a `JointStateBatch` with `position`, `velocity`, and
`effort` columns. Each column stores native-endian `float64` values and
`int32` offsets measured in elements. Offsets begin at zero and include one
end offset per message. Equal adjacent offsets represent an empty array.
For example, to read positions for each selected message without NumPy,
use Python's `memoryview`.

```python
positions = channel.decode().position
offsets = memoryview(positions.offsets).cast("i")
values = memoryview(positions.values).cast("d")
for index in range(len(channel)):
    print(values[offsets[index] : offsets[index + 1]].tolist())
```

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
