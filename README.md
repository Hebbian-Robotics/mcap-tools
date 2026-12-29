# MCAP Tools for Rust and Python

[![CI](https://github.com/Hebbian-Robotics/mcap-tools/actions/workflows/ci.yml/badge.svg)](https://github.com/Hebbian-Robotics/mcap-tools/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/hebbian-mcap)](https://pypi.org/project/hebbian-mcap/)

Read indexed MCAP batches, write separate chunk groups for video and telemetry,
encode and decode ROS 2/Foxglove messages, and export camera topics from MCAP to MP4.
The Rust core handles grouped writing, time-windowed reading and frame timing.
Python calls it through PyO3 and uses PyAV to produce MP4 files. Maintained by Hebbian Robotics; this is an independent Foxglove-compatible
project, not an official Foxglove product.

## Install

```sh
uv add 'hebbian-mcap==0.2.3'
```

Prebuilt CPython 3.12+ wheels support Linux (glibc 2.17+, x86_64/aarch64),
macOS (x86_64/aarch64) and Windows (x86_64), without a Rust installation.
Source builds require Rust 1.98+. The Rust crate is available through a pinned
Git dependency and is not published to crates.io; see the
[Rust crate guide](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/crates/mcap-tools/README.md).

## Write grouped MCAP recordings

```python
from hebbian_mcap import GroupedMcapWriter, NO_SCHEMA_ID

with GroupedMcapWriter("recording.mcap") as writer:
    channel = writer.register_channel("/state", "json", NO_SCHEMA_ID, group="telemetry")
    writer.write_message(channel, 123, b'{"position": 1}')
```

Groups buffer independently, so indexed readers can select camera data without
fetching telemetry chunks, or vice versa. Standard MCAP compression, indexes,
metadata and attachments are preserved. Python path outputs are published
atomically; caller-owned streams stay open.

See the [writer behavior reference](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#grouped-writer) for timestamps,
flush rules and lifecycle.

## Read and verify indexed recordings

```python
from hebbian_mcap import open_batches

batches = open_batches("recording.mcap", topics=["/state"], validate_crcs=True)
if batches is None:
    print("Use a sequential reader for this recording.")
else:
    for channel_id, topic, log_times, publish_times, payloads in batches:
        print(topic, channel_id, memoryview(log_times).cast("Q").tolist(), len(payloads))
```

The [batch reader](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#read-indexed-batches) filters by topic,
channel ID and time. With `validate_crcs=True` it checks stored chunk CRCs
and parses embedded schema and channel definitions in the selected chunks.
If the index is unusable or a read exceeds the configured limit, opening
returns `None`. Install the separate [Python MCAP reader](https://mcap.dev/docs/python/mcap-apidoc/mcap.reader)
with `uv add mcap` for sequential reads.

To check all indexed chunks without collecting messages, run a separate
[integrity scan](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#verify-indexed-chunks). It raises
`NotImplementedError` for recordings without a usable chunk index.

```python
from hebbian_mcap import verify_integrity

verify_integrity("recording.mcap")
```

For timing queries, call [`open_timestamp_index(path)`](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#read-indexed-timestamps)
once per recording. Use `index.log_times(channel_id)` to get sorted nanoseconds
without decompressing chunks. If either call returns `None`, read the messages
instead.

## Read numeric ROS 2 data

Use [decode_telemetry](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#decode-imu-and-odometry-payloads)
for standard `Imu` and `Odometry` CDR payloads. Each numeric field has a
name, a fixed width and a buffer of doubles. Pass `numeric_fields` to
select just the paths you need. Set `include_child_frame_id=True`
to also get the Odometry child frame strings as Arrow-compatible buffers.

For `JointState`, use `read_joint_state_channel`.
Pass an MCAP channel ID and an optional log-time window. Read the
[position, velocity and effort buffers](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#read-numeric-jointstate-data)
using Python's `memoryview`, NumPy or Arrow. The base package requires
neither NumPy nor Arrow.

## Read and rewrite video messages

Read a channel's `CompressedVideo` messages, or replace a payload and keep
every other field:

```python
from hebbian_mcap import CompressedVideoCodec

codec = CompressedVideoCodec(channel.message_encoding, schema.encoding, schema.name, schema.data)
video = codec.decode(message.data)
repaired = codec.replace_data(message.data, new_payload)
```

For one H.264 picture, `codec.inspect_h264(message.data)` reports keyframe
status, parameter sets and reorder depth. Its `repaired_message` field holds
the full encoded replacement only when the picture needs a delimiter.

Foxglove protobuf and ROS 2 CDR channels are supported. CDR messages are read
through the channel's schema, so fields a recorder added are preserved. See
[standard messages](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#standard-messages).

## Export MCAP camera video to MP4

Install the video extra, then select a camera topic:

```sh
uv add 'hebbian-mcap[video]==0.2.3'
mcap-export recording.mcap front.mp4 --topic /cameras/front/video
```

The equivalent Python API is:

```python
from pathlib import Path
from hebbian_mcap.video import export_mcap_camera

result = export_mcap_camera(
    Path("recording.mcap"), Path("front.mp4"), camera_topic="/cameras/front/video"
)
```

Export requires at least two frames and fixed dimensions. It preserves log-time
gaps, leaves the source unchanged and refuses to overwrite an existing output.
See [video export behavior](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/docs/behavior.md#video-export) for supported formats,
timing and limits.

Only the video extra installs PyAV, NumPy and message decoders. The base Python
writer and Rust crate do not need video codecs. `hebbian_mcap.h264` provides
Annex B inspection and delimiter repair through [Framekit](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/crates/framekit/README.md),
a standalone Rust crate in this workspace.

Select a camera segment by passing `start_ns` and
`end_ns` to `export_mcap_camera`, or `--start-ns` and `--end-ns` to
`mcap-export`. These are absolute MCAP log timestamps in nanoseconds. The
start is included and the end excluded. Choose a configured keyframe as
the first frame and export each resolution separately.

## References and development

- [MCAP specification](https://mcap.dev/spec): the standard file format.
- [Foxglove CompressedVideo schema](https://docs.foxglove.dev/docs/sdk/schemas/compressed-video): video message layout and codec requirements.
- [Contributing](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/CONTRIBUTING.md): validation, dependency updates and releases.
- [LiveKit Cameras](https://github.com/Hebbian-Robotics/livekit-cameras): browser/native camera streaming and H.264 recording primitives.

Rust/Python code uses [Apache-2.0](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/LICENSE), with MIT exceptions described in
[NOTICE](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/NOTICE). Browser utilities use [MIT](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/LICENSE-MIT).

## Browser playback

The [TypeScript library](https://github.com/Hebbian-Robotics/mcap-tools/blob/main/typescript/README.md) provides HTTP byte-range reading
for MCAP, H.264 remuxing to MP4 and a shared playback clock for multiple cameras.
It is independent of the Rust/Python writer and any robot application.
