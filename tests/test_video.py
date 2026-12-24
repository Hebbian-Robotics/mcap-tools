from __future__ import annotations

import json
import math
import re
import subprocess
import sys
import zlib
from collections.abc import Callable
from dataclasses import replace
from fractions import Fraction
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

import av
import lz4.frame
import numpy as np
import pytest
import zstandard
from av.video.codeccontext import VideoCodecContext
from google.protobuf import descriptor_pb2, descriptor_pool, message_factory, timestamp_pb2
from google.protobuf.message import Message as ProtobufMessage
from hebbian_mcap import (
    COMPRESSED_VIDEO_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA_NAME,
    encode_compressed_video,
)
from hebbian_mcap.video import (
    MAXIMUM_FRAME_BYTES,
    CameraExportLimits,
    McapMediaError,
    export_mcap_camera,
)
from mcap.data_stream import RecordBuilder
from mcap.reader import make_reader
from mcap.records import Channel, Chunk, ChunkIndex, DataEnd, Footer, Header, Message, Schema
from mcap.writer import CompressionType, IndexType, Writer

_DESCRIPTOR_PB2 = cast(Any, descriptor_pb2)
_DESCRIPTOR_POOL = cast(Any, descriptor_pool)

CAMERA_START_NS = 1_700_000_000_000_000_000
BACK_CAMERA_START_NS = CAMERA_START_NS + 1_000_000_000
TWO_CAMERAS = (("/camera/front", CAMERA_START_NS), ("/camera/back", BACK_CAMERA_START_NS))
# Real MCAP capture can deliver adjacent frames in bursts without exceeding
# the supported average frame rate.
FRAME_TIMES_NS = (0, 147_400, 5_000_147_800, 5_500_147_800)
SOURCE_DURATION_MILLIS = 6001
LIMITS = CameraExportLimits(maximum_frame_pixels=256, maximum_frames_per_second=60)


def _h264_packets(width: int = 16, b_frames: int = 0) -> list[bytes]:
    encoder = av.CodecContext.create("libx264", "w")
    encoder.width = encoder.height = width
    encoder.pix_fmt = "yuv420p"
    encoder.time_base = Fraction(1, 30)
    encoder.thread_count = 1
    encoder.options = {
        "preset": "ultrafast",
        "tune": "zerolatency",
        "x264-params": (
            f"keyint={2 + b_frames}:min-keyint=2:scenecut=0:repeat-headers=1:aud=1"
            f":bframes={b_frames}:b-adapt=0"
        ),
    }
    packets = []
    for index in range(len(FRAME_TIMES_NS)):
        frame = av.VideoFrame.from_ndarray(np.full((width, width, 3), index * 40, dtype=np.uint8))
        frame.pts = index
        packets.extend(bytes(packet) for packet in encoder.encode(frame))
    packets.extend(bytes(packet) for packet in encoder.encode(None))
    return packets


def _omit_h264_headers(packet: bytes, nal_types: frozenset[int]) -> bytes:
    return b"".join(
        b"\x00\x00\x00\x01" + nal
        for nal in re.split(b"\x00\x00(?:\x00)?\x01", packet)
        if nal and nal[0] & 31 not in nal_types
    )


def _write_h264_mcap(
    path: Path,
    cameras: tuple[tuple[str, int], ...] = (("/camera/front", CAMERA_START_NS),),
    packets: list[bytes] | None = None,
    frame_times_ns: tuple[int, ...] = FRAME_TIMES_NS,
) -> None:
    packets = _h264_packets() if packets is None else packets
    with path.open("wb") as output:
        writer = Writer(output)
        writer.start()
        schema = writer.register_schema(
            "foxglove.CompressedVideo", "protobuf", COMPRESSED_VIDEO_SCHEMA
        )
        for topic, start_time in cameras:
            channel = writer.register_channel(topic, "protobuf", schema)
            for offset, packet in zip(frame_times_ns, packets, strict=True):
                timestamp = start_time + offset
                message = encode_compressed_video(timestamp, "", packet, "h264")
                writer.add_message(channel, timestamp, message, timestamp)
        writer.finish()


def _raw_image(value: int = 0, width: int = 16) -> dict[str, object]:
    return {
        "width": width,
        "height": 16,
        "step": width * 3,
        "encoding": "rgb8",
        "data": [value] * (width * 16 * 3),
    }


def _write_image_mcap(
    path: Path,
    messages: list[tuple[int, dict[str, object]]],
    *,
    schema_name: str = "foxglove.RawImage",
    chunk_size: int = 1024 * 1024,
    compression: CompressionType = CompressionType.ZSTD,
) -> None:
    with path.open("wb") as output:
        writer = Writer(output, chunk_size=chunk_size, compression=compression)
        writer.start()
        schema = writer.register_schema(schema_name, "jsonschema", b"{}")
        channel = writer.register_channel("/rgb", "json", schema)
        for offset, payload in messages:
            timestamp = CAMERA_START_NS + offset
            writer.add_message(channel, timestamp, json.dumps(payload).encode(), timestamp)
        writer.finish()


def _add_protobuf_field(
    message: _DESCRIPTOR_PB2.DescriptorProto,
    name: str,
    number: int,
    field_type: int,
    type_name: str | None = None,
) -> None:
    field = message.field.add()
    field.name = name
    field.number = number
    field.label = _DESCRIPTOR_PB2.FieldDescriptorProto.LABEL_OPTIONAL
    field.type = field_type
    if type_name is not None:
        field.type_name = type_name


def _foxglove_image_protobuf_schema(message_name: str) -> tuple[bytes, type[ProtobufMessage]]:
    field_types = _DESCRIPTOR_PB2.FieldDescriptorProto
    timestamp = ("timestamp", 1, field_types.TYPE_MESSAGE, ".google.protobuf.Timestamp")
    fields_by_message = {
        "RawImage": [
            timestamp,
            ("width", 2, field_types.TYPE_UINT32, None),
            ("height", 3, field_types.TYPE_UINT32, None),
            ("encoding", 4, field_types.TYPE_STRING, None),
            ("step", 5, field_types.TYPE_UINT32, None),
            ("data", 6, field_types.TYPE_BYTES, None),
            ("frame_id", 7, field_types.TYPE_STRING, None),
        ],
        "CompressedImage": [
            timestamp,
            ("data", 2, field_types.TYPE_BYTES, None),
            ("format", 3, field_types.TYPE_STRING, None),
            ("frame_id", 4, field_types.TYPE_STRING, None),
        ],
    }
    files = _DESCRIPTOR_PB2.FileDescriptorSet()
    timestamp_pb2.DESCRIPTOR.CopyToProto(files.file.add())
    image_file = files.file.add()
    image_file.name = f"foxglove/{message_name}.proto"
    image_file.package = "foxglove"
    image_file.syntax = "proto3"
    image_file.dependency.append("google/protobuf/timestamp.proto")
    message = image_file.message_type.add()
    message.name = message_name
    for name, number, field_type, type_name in fields_by_message[message_name]:
        _add_protobuf_field(message, name, number, field_type, type_name)

    schema_data = files.SerializeToString()
    pool = _DESCRIPTOR_POOL.DescriptorPool()
    for file in files.file:
        pool.Add(file)
    message_type = message_factory.GetMessageClass(
        pool.FindMessageTypeByName(f"foxglove.{message_name}")
    )
    return schema_data, message_type


def _write_protobuf_image_mcap(path: Path, *, compressed: bool) -> None:
    message_name = "CompressedImage" if compressed else "RawImage"
    schema_data, message_type = _foxglove_image_protobuf_schema(message_name)
    with path.open("wb") as output:
        writer = Writer(output)
        writer.start()
        schema = writer.register_schema(f"foxglove.{message_name}", "protobuf", schema_data)
        channel = writer.register_channel("/protobuf/image", "protobuf", schema)
        for frame_index, offset in enumerate(FRAME_TIMES_NS):
            if compressed:
                message = cast(Any, message_type)(data=_encode_image("png", 16), format="png")
            else:
                message = cast(Any, message_type)(
                    width=16,
                    height=16,
                    encoding="rgb8",
                    step=48,
                    data=bytes([frame_index * 40]) * (16 * 16 * 3),
                )
            timestamp = CAMERA_START_NS + offset
            writer.add_message(channel, timestamp, message.SerializeToString(), timestamp)
        writer.finish()


def _ros2_image_definition(*, compressed: bool) -> str:
    root_fields = (
        "std_msgs/Header header\nstring format\nuint8[] data\n"
        if compressed
        else "std_msgs/Header header\nuint32 height\nuint32 width\nstring encoding\n"
        "uint8 is_bigendian\nuint32 step\nuint8[] data\n"
    )
    return (
        root_fields
        + """================================================================================
MSG: std_msgs/Header
builtin_interfaces/Time stamp
string frame_id
================================================================================
MSG: builtin_interfaces/Time
int32 sec
uint32 nanosec
"""
    )


def _write_ros2_image_mcap(path: Path, *, compressed: bool) -> None:
    from mcap_ros2.writer import Writer as Ros2Writer

    schema_name = "sensor_msgs/msg/CompressedImage" if compressed else "sensor_msgs/msg/Image"
    writer = Ros2Writer(str(path))
    schema = writer.register_msgdef(schema_name, _ros2_image_definition(compressed=compressed))
    for frame_index, offset in enumerate(FRAME_TIMES_NS):
        header = SimpleNamespace(
            stamp=SimpleNamespace(sec=0, nanosec=0),
            frame_id="camera",
        )
        if compressed:
            message = SimpleNamespace(
                header=header,
                format="png",
                data=_encode_image("png", 16),
            )
        else:
            message = SimpleNamespace(
                header=header,
                height=16,
                width=16,
                encoding="rgb8",
                is_bigendian=0,
                step=48,
                data=bytes([frame_index * 40]) * (16 * 16 * 3),
            )
        timestamp = CAMERA_START_NS + offset
        writer.write_message(
            "/ros/image",
            schema,
            message,
            log_time=timestamp,
            publish_time=timestamp,
        )
    writer.finish()


def _encode_image(codec_name: str, width: int) -> bytes:
    encoder = av.CodecContext.create(codec_name, "w")
    assert isinstance(encoder, VideoCodecContext)
    encoder.width = encoder.height = width
    encoder.pix_fmt = "yuvj420p" if codec_name == "mjpeg" else "rgb24"
    frame = av.VideoFrame.from_ndarray(np.zeros((width, width, 3), dtype=np.uint8))
    return bytes(encoder.encode(frame.reformat(format=encoder.pix_fmt))[0])


def _read_timed_frames(path: Path) -> list[av.VideoFrame]:
    with av.open(path) as video:
        frames = list(video.decode(video=0))
    # Rounding each interval separately would lose a microsecond by the third frame.
    for frame, timestamp_us in zip(frames, (0, 147, 5_000_148, 5_500_148), strict=True):
        assert frame.pts is not None
        assert frame.time_base is not None
        assert frame.pts * frame.time_base == Fraction(timestamp_us, 1_000_000)
    return frames


@pytest.mark.parametrize(
    ("field", "value"),
    [
        (field, value)
        for field in ("maximum_frame_pixels", "maximum_chunk_bytes")
        for value in (0, -1, 1.5, True)
    ],
)
def test_integer_export_limits_reject_nonpositive_or_noninteger_values(
    field: str, value: object
) -> None:
    with pytest.raises(ValueError, match="must be a positive integer"):
        cast(Any, CameraExportLimits)(**{field: value})


@pytest.mark.parametrize(
    ("field", "value"),
    [
        (field, value)
        for field in (
            "maximum_frames_per_second",
            "minimum_duration_seconds",
            "maximum_duration_seconds",
        )
        for value in (0, -1, math.nan, math.inf, True, "30")
    ],
)
def test_rate_and_duration_export_limits_are_finite_positive_numbers(
    field: str, value: object
) -> None:
    with pytest.raises(ValueError, match="finite and positive"):
        cast(Any, CameraExportLimits)(**{field: value})


def test_export_limits_reject_reversed_durations() -> None:
    with pytest.raises(ValueError, match="duration limits are reversed"):
        CameraExportLimits(minimum_duration_seconds=2, maximum_duration_seconds=1)


@pytest.mark.parametrize("repeat_parameter_sets", [True, False])
def test_mcap_h264_preserves_frames_gaps_timestamps_and_original_bytes(
    tmp_path: Path, repeat_parameter_sets: bool
) -> None:
    source = tmp_path / "source.mcap"
    packets = _h264_packets()
    if not repeat_parameter_sets:
        packets = [
            packets[0],
            *(_omit_h264_headers(packet, frozenset({7, 8})) for packet in packets[1:]),
        ]
    _write_h264_mcap(source, packets=packets)
    original_bytes = source.read_bytes()
    result = export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)

    assert result.camera_topic == "/camera/front"
    assert result.start_timestamp_ns == CAMERA_START_NS
    assert result.duration_millis == SOURCE_DURATION_MILLIS
    assert source.read_bytes() == original_bytes
    frames = _read_timed_frames(result.video_path)
    decoder = av.CodecContext.create("h264", "r")
    expected_frames = [frame for packet in packets for frame in decoder.decode(av.Packet(packet))]
    for actual, expected in zip(frames, expected_frames, strict=True):
        np.testing.assert_array_equal(
            actual.to_ndarray(format="rgb24"), expected.to_ndarray(format="rgb24")
        )
    assert set(tmp_path.iterdir()) == {source, tmp_path / "camera.mp4"}


def test_mcap_requires_initial_h264_codec_configuration(tmp_path: Path) -> None:
    source = tmp_path / "source.mcap"
    packets = _h264_packets()
    packets[0] = _omit_h264_headers(packets[0], frozenset({7, 8}))
    _write_h264_mcap(source, packets=packets)
    output = tmp_path / "camera.mp4"

    with pytest.raises(McapMediaError, match="missing its SPS or PPS"):
        export_mcap_camera(source, output, limits=LIMITS)

    assert not output.exists()


def test_multicamera_mcap_rejects_missing_or_inexact_topics(tmp_path: Path) -> None:
    source = tmp_path / "source.mcap"
    _write_h264_mcap(source, TWO_CAMERAS)
    output = tmp_path / "camera.mp4"
    for camera_topic in (None, "front", "/unknown"):
        with pytest.raises(McapMediaError, match="exactly one"):
            export_mcap_camera(source, output, camera_topic=camera_topic, limits=LIMITS)
        assert not output.exists()


@pytest.mark.parametrize("repeat_picture_parameter_set", [True, False])
def test_mcap_rejects_a_camera_resolution_change(
    tmp_path: Path, repeat_picture_parameter_set: bool
) -> None:
    source = tmp_path / "source.mcap"
    changed_packets = _h264_packets(32)[:2]
    if not repeat_picture_parameter_set:
        changed_packets[0] = _omit_h264_headers(changed_packets[0], frozenset({8}))
    _write_h264_mcap(source, packets=_h264_packets()[:2] + changed_packets)
    destination = tmp_path / "camera.mp4"

    with pytest.raises(McapMediaError, match="resolution changed"):
        export_mcap_camera(
            source, destination, limits=replace(LIMITS, maximum_frame_pixels=32 * 32)
        )

    assert not destination.exists()


@pytest.mark.parametrize("image_format", ["rgb8", "bgr8", "png", "jpeg"])
def test_selected_image_camera_respects_pixel_limits_and_preserves_timing(
    tmp_path: Path, image_format: str
) -> None:
    source = tmp_path / "images.mcap"
    pixels = np.arange(16 * 16 * 3, dtype=np.uint8).reshape(16, 16, 3)
    if image_format in ("rgb8", "bgr8"):
        stored_pixels = pixels if image_format == "rgb8" else pixels[..., ::-1]
        schema_name = "foxglove.RawImage"
        payload = {
            "width": 16,
            "height": 16,
            "step": 48,
            "encoding": image_format,
            "data": list(stored_pixels.tobytes()),
        }
    else:
        schema_name = "foxglove.CompressedImage"
        encoder = av.CodecContext.create("mjpeg" if image_format == "jpeg" else "png", "w")
        assert isinstance(encoder, VideoCodecContext)
        encoder.width = encoder.height = 16
        encoder.pix_fmt = "yuvj420p" if image_format == "jpeg" else "rgb24"
        frame = av.VideoFrame.from_ndarray(pixels, format="rgb24")
        encoded = encoder.encode(frame.reformat(format=encoder.pix_fmt))[0]
        payload = {"format": image_format, "data": list(bytes(encoded))}

    with source.open("wb") as output:
        writer = Writer(output)
        writer.start()
        schema = writer.register_schema(schema_name, "jsonschema", b"{}")
        selected = writer.register_channel("/rgb", "json", schema)
        other = writer.register_channel("/unused", "json", schema)
        writer.add_message(other, CAMERA_START_NS, b'{"data":"unsupported"}', CAMERA_START_NS)
        message = json.dumps(payload).encode()
        for offset in FRAME_TIMES_NS:
            timestamp = CAMERA_START_NS + offset
            writer.add_message(selected, timestamp, message, timestamp)
        writer.finish()

    destination = tmp_path / "camera.mp4"
    with pytest.raises(McapMediaError, match="frame dimensions 16x16 are outside"):
        export_mcap_camera(
            source,
            destination,
            camera_topic="/rgb",
            limits=replace(LIMITS, maximum_frame_pixels=255),
        )
    assert not destination.exists()

    result = export_mcap_camera(source, destination, camera_topic="/rgb", limits=LIMITS)
    assert result.camera_topic == "/rgb"
    assert result.duration_millis == SOURCE_DURATION_MILLIS
    assert result.start_timestamp_ns == CAMERA_START_NS
    for frame in _read_timed_frames(result.video_path):
        assert (frame.width, frame.height) == (16, 16)
        if image_format != "jpeg":
            np.testing.assert_array_equal(frame.to_ndarray(format="rgb24"), pixels)


@pytest.mark.parametrize("compressed", [False, True], ids=["raw", "compressed"])
def test_ros2_cdr_image_camera_exports_with_log_timing(tmp_path: Path, compressed: bool) -> None:
    source = tmp_path / "ros2-image.mcap"
    _write_ros2_image_mcap(source, compressed=compressed)

    result = export_mcap_camera(source, tmp_path / "ros2-image.mp4", limits=LIMITS)

    assert result.camera_topic == "/ros/image"
    assert result.start_timestamp_ns == CAMERA_START_NS
    frames = _read_timed_frames(result.video_path)
    if compressed:
        assert len(frames) == len(FRAME_TIMES_NS)
    else:
        assert [int(frame.to_ndarray(format="rgb24")[0, 0, 0]) for frame in frames] == [
            0,
            40,
            80,
            120,
        ]


@pytest.mark.parametrize("compressed", [False, True], ids=["raw", "compressed"])
def test_protobuf_image_camera_exports_with_log_timing(tmp_path: Path, compressed: bool) -> None:
    source = tmp_path / "protobuf-image.mcap"
    _write_protobuf_image_mcap(source, compressed=compressed)

    result = export_mcap_camera(source, tmp_path / "protobuf-image.mp4", limits=LIMITS)

    assert result.camera_topic == "/protobuf/image"
    assert result.start_timestamp_ns == CAMERA_START_NS
    frames = _read_timed_frames(result.video_path)
    if compressed:
        assert len(frames) == len(FRAME_TIMES_NS)
    else:
        assert [int(frame.to_ndarray(format="rgb24")[0, 0, 0]) for frame in frames] == [
            0,
            40,
            80,
            120,
        ]


@pytest.mark.parametrize("encoding", ["rgba8", "bgra8", "mono8"])
def test_additional_raw_pixel_formats_preserve_color_channel_order(
    tmp_path: Path, encoding: str
) -> None:
    source = tmp_path / f"{encoding}.mcap"
    rgb = np.arange(16 * 16 * 3, dtype=np.uint8).reshape(16, 16, 3)
    alpha = np.full((16, 16, 1), 255, dtype=np.uint8)
    if encoding == "rgba8":
        stored = np.concatenate((rgb, alpha), axis=2)
        expected = rgb
    elif encoding == "bgra8":
        stored = np.concatenate((rgb[..., ::-1], alpha), axis=2)
        expected = rgb
    else:
        stored = rgb[:, :, 0]
        expected = np.repeat(stored[:, :, None], 3, axis=2)
    channels = 1 if encoding == "mono8" else 4
    payload: dict[str, object] = {
        "width": 16,
        "height": 16,
        "step": 16 * channels,
        "encoding": encoding,
        "data": list(stored.tobytes()),
    }
    _write_image_mcap(source, [(offset, payload) for offset in FRAME_TIMES_NS])

    result = export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)

    with av.open(result.video_path) as video:
        frame = next(video.decode(video=0))
    np.testing.assert_array_equal(frame.to_ndarray(format="rgb24"), expected)


@pytest.mark.parametrize(
    ("data", "error_pattern"),
    [
        ([], "empty or exceeds the byte limit"),
        (None, "has no byte payload"),
        ([True] * (16 * 16 * 3), "must contain integer bytes"),
    ],
    ids=["empty", "missing", "noninteger"],
)
def test_invalid_image_payloads_are_rejected_before_decoding(
    tmp_path: Path, data: object, error_pattern: str
) -> None:
    source = tmp_path / "invalid-payload.mcap"
    payload = {**_raw_image(), "data": data}
    _write_image_mcap(source, [(0, payload), (1_000_000_000, payload)])

    with pytest.raises(McapMediaError, match=error_pattern):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)

    assert list(tmp_path.iterdir()) == [source]


def test_oversized_video_payload_is_rejected_before_decoding(tmp_path: Path) -> None:
    source = tmp_path / "oversized-payload.mcap"
    packets = [bytes(MAXIMUM_FRAME_BYTES + 1), *_h264_packets()[1:]]
    _write_h264_mcap(source, packets=packets)

    with pytest.raises(McapMediaError, match="empty or exceeds the byte limit"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)

    assert list(tmp_path.iterdir()) == [source]


@pytest.mark.parametrize(
    ("use_chunking", "compression"),
    [(True, CompressionType.ZSTD), (True, CompressionType.LZ4), (False, CompressionType.NONE)],
)
def test_unindexed_image_mcap_exports_frames_written_out_of_log_time_order(
    tmp_path: Path, use_chunking: bool, compression: CompressionType
) -> None:
    source = tmp_path / "unordered.mcap"
    with source.open("wb") as output:
        writer = Writer(
            output,
            chunk_size=1,
            compression=compression,
            index_types=IndexType.ALL & ~IndexType.CHUNK,
            use_chunking=use_chunking,
        )
        writer.start()
        schema_id = writer.register_schema("foxglove.RawImage", "jsonschema", b"{}")
        channel_id = writer.register_channel("/rgb", "json", schema_id)
        for frame_index in (3, 1, 2, 0):
            timestamp = CAMERA_START_NS + FRAME_TIMES_NS[frame_index]
            pixels = np.full((16, 16, 3), frame_index * 40, dtype=np.uint8)
            payload = {"width": 16, "height": 16, "step": 48, "encoding": "rgb8"}
            message = json.dumps({**payload, "data": list(pixels.tobytes())}).encode()
            writer.add_message(channel_id, timestamp, message, timestamp)
        writer.finish()
    with source.open("rb") as recording:
        summary = make_reader(recording).get_summary()
    assert summary is not None
    assert summary.chunk_indexes == []

    result = export_mcap_camera(source, tmp_path / "unordered.mp4", limits=LIMITS)

    assert result.start_timestamp_ns == CAMERA_START_NS
    assert result.duration_millis == SOURCE_DURATION_MILLIS
    with av.open(result.video_path) as video:
        frames = list(video.decode(video=0))
    assert [int(frame.to_ndarray(format="rgb24")[0, 0, 0]) for frame in frames] == [0, 40, 80, 120]


@pytest.mark.parametrize(
    ("limits", "frame_times_ns", "error_pattern"),
    (
        (
            replace(LIMITS, maximum_chunk_bytes=768),
            FRAME_TIMES_NS,
            "chunk byte limit|CHUNK record has length",
        ),
        (CameraExportLimits(maximum_frame_pixels=1), FRAME_TIMES_NS, "frame dimensions"),
        (CameraExportLimits(maximum_duration_seconds=2), FRAME_TIMES_NS, "duration exceeds"),
        (
            CameraExportLimits(maximum_frames_per_second=0.5),
            FRAME_TIMES_NS,
            "average camera frame rate",
        ),
        (LIMITS, (0, 100, 1_000_000_000, 2_000_000_000), "MP4 timing range"),
        (LIMITS, (0, 2_147_483_648_000, 2_148_483_648_000, 2_149_483_648_000), "MP4 timing range"),
        (LIMITS, (0, 0, 1_000_000_000, 2_000_000_000), "strictly increasing"),
        (replace(LIMITS, minimum_duration_seconds=7), FRAME_TIMES_NS, "outside the export limits"),
        (
            CameraExportLimits(
                maximum_frame_pixels=256,
                maximum_duration_seconds=1,
                maximum_frames_per_second=3,
            ),
            (0, 10_000_000, 20_000_000, 1_000_000_000),
            "frame count exceeds",
        ),
    ),
)
def test_rejected_mcap_leaves_original_without_publishing_output(
    tmp_path: Path, limits: CameraExportLimits, frame_times_ns: tuple[int, ...], error_pattern: str
) -> None:
    source = tmp_path / "source.mcap"
    _write_h264_mcap(source, frame_times_ns=frame_times_ns)
    original_bytes = source.read_bytes()
    with pytest.raises(McapMediaError, match=error_pattern):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=limits)

    assert list(tmp_path.iterdir()) == [source]
    assert source.read_bytes() == original_bytes


def test_empty_source_is_rejected_before_exporting(tmp_path: Path) -> None:
    source = tmp_path / "empty.mcap"
    source.write_bytes(b"")

    with pytest.raises(McapMediaError, match="nonempty local file"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)

    assert list(tmp_path.iterdir()) == [source]


def test_camera_export_requires_two_frames(tmp_path: Path) -> None:
    source = tmp_path / "one-frame.mcap"
    _write_h264_mcap(source, packets=_h264_packets()[:1], frame_times_ns=(0,))
    with pytest.raises(McapMediaError, match="requires at least two frames"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)
    assert list(tmp_path.iterdir()) == [source]


def test_camera_export_rejects_a_recording_without_camera_frames(tmp_path: Path) -> None:
    source = tmp_path / "empty.mcap"
    _write_h264_mcap(source, packets=[], frame_times_ns=())
    with pytest.raises(McapMediaError, match="has no frames"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)
    assert list(tmp_path.iterdir()) == [source]


def test_h264_starting_with_a_configured_delta_frame_is_rejected(tmp_path: Path) -> None:
    source = tmp_path / "delta-start.mcap"
    packets = _h264_packets()
    delta_first = packets[0].replace(b"\x00\x00\x01\x65", b"\x00\x00\x01\x41", 1)
    assert delta_first != packets[0]
    _write_h264_mcap(source, packets=[delta_first, *packets[1:]])
    with pytest.raises(McapMediaError, match="must start with a configured keyframe"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)
    assert list(tmp_path.iterdir()) == [source]


def test_h264_with_b_frames_is_rejected(tmp_path: Path) -> None:
    source = tmp_path / "b-frames.mcap"
    _write_h264_mcap(source, packets=_h264_packets(b_frames=2))
    with pytest.raises(McapMediaError, match="without B-frames"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)
    assert list(tmp_path.iterdir()) == [source]


def test_image_camera_resolution_change_is_rejected(tmp_path: Path) -> None:
    source = tmp_path / "resized.mcap"
    _write_image_mcap(source, [(0, _raw_image()), (1_000_000_000, _raw_image(width=8))])
    with pytest.raises(McapMediaError, match="resolution changed"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)
    assert list(tmp_path.iterdir()) == [source]


@pytest.mark.parametrize(
    ("image_format", "encoded"),
    [
        # Neither header is followed by image data, so decoding would fail differently.
        pytest.param(
            "png",
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR" + (9000).to_bytes(4, "big") * 2,
            id="png",
        ),
        pytest.param(
            "jpeg",
            b"\xff\xd8\xff\xc0\x00\x0b\x08"
            + (9000).to_bytes(2, "big") * 2
            + b"\x01\x01\x11\x00\xff\xd9",
            id="jpeg",
        ),
    ],
)
def test_oversized_image_header_is_rejected_before_decoding(
    tmp_path: Path, image_format: str, encoded: bytes
) -> None:
    source = tmp_path / "oversized.mcap"
    payload: dict[str, object] = {"format": image_format, "data": list(encoded)}
    _write_image_mcap(
        source,
        [(0, payload), (1_000_000_000, payload)],
        schema_name="foxglove.CompressedImage",
    )
    with pytest.raises(McapMediaError, match="frame dimensions 9000x9000 are outside"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)


def test_decoder_refuses_a_picture_larger_than_the_checked_header(tmp_path: Path) -> None:
    # Without the first picture's end marker, FFmpeg decodes the larger second picture
    # even though the first header is within the limit.
    encoded = _encode_image("mjpeg", 16).removesuffix(b"\xff\xd9") + _encode_image("mjpeg", 256)
    decoded = av.CodecContext.create("mjpeg", "r").decode(av.Packet(encoded))
    assert [(frame.width, frame.height) for frame in decoded] == [(256, 256)]

    source = tmp_path / "hidden-picture.mcap"
    payload: dict[str, object] = {"format": "jpeg", "data": list(encoded)}
    _write_image_mcap(
        source,
        [(0, payload), (1_000_000_000, payload)],
        schema_name="foxglove.CompressedImage",
    )
    # A dimension error would mean that the larger picture had already been allocated.
    with pytest.raises(McapMediaError, match="cannot be exported with the requested profile"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)


@pytest.mark.parametrize("compression", [CompressionType.ZSTD, CompressionType.LZ4])
def test_chunk_limit_applies_to_decompressed_bytes(
    tmp_path: Path, compression: CompressionType
) -> None:
    source = tmp_path / "compressed.mcap"
    _write_image_mcap(
        source, [(0, _raw_image()), (1_000_000_000, _raw_image())], compression=compression
    )
    limits = replace(LIMITS, maximum_chunk_bytes=2000)
    # The stored chunk must fit, or the record length limit would reject it first.
    with source.open("rb") as recording:
        summary = make_reader(recording).get_summary()
    assert summary is not None
    (chunk,) = summary.chunk_indexes
    assert chunk.chunk_length < limits.maximum_chunk_bytes < chunk.uncompressed_size

    with pytest.raises(McapMediaError, match="MCAP chunk exceeds the chunk byte limit"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=limits)


def test_overlapping_chunks_share_the_chunk_byte_limit(tmp_path: Path) -> None:
    source = tmp_path / "overlapping.mcap"
    second = 1_000_000_000
    # Two messages fill each chunk. Every chunk ends after all the others begin.
    offsets = [0, 10 * second, second, 11 * second, 2 * second, 12 * second]
    _write_image_mcap(source, [(offset, _raw_image()) for offset in offsets], chunk_size=3000)
    with source.open("rb") as recording:
        summary = make_reader(recording).get_summary()
    assert summary is not None
    chunk_sizes = [chunk.uncompressed_size for chunk in summary.chunk_indexes]
    assert len(chunk_sizes) == 3

    with pytest.raises(McapMediaError, match="overlapping camera chunks exceed"):
        export_mcap_camera(
            source,
            tmp_path / "camera.mp4",
            limits=replace(LIMITS, maximum_chunk_bytes=max(chunk_sizes)),
        )


def _write_single_chunk_mcap(
    path: Path,
    compression: str,
    compress: Callable[[bytes], bytes],
    *,
    chunk_index_count: int = 1,
) -> None:
    """Write a chunk whose stored bytes can disagree with its declared size."""
    schema = Schema(id=1, name="foxglove.RawImage", encoding="jsonschema", data=b"{}")
    channel = Channel(id=1, topic="/rgb", message_encoding="json", metadata={}, schema_id=1)
    messages = RecordBuilder()
    end_time = CAMERA_START_NS + 1_000_000_000
    for sequence, timestamp in enumerate((CAMERA_START_NS, end_time)):
        Message(
            channel_id=1,
            log_time=timestamp,
            publish_time=timestamp,
            sequence=sequence,
            data=json.dumps(_raw_image()).encode(),
        ).write(messages)
    records = bytes(messages.end())
    stored = compress(records)

    magic = b"\x89MCAP0\r\n"
    data_section = RecordBuilder()
    for record in (Header(profile="", library=""), schema, channel):
        record.write(data_section)
    contents = magic + bytes(data_section.end())
    chunk_offset = len(contents)
    chunk = RecordBuilder()
    Chunk(
        compression=compression,
        data=stored,
        message_start_time=CAMERA_START_NS,
        message_end_time=end_time,
        uncompressed_crc=zlib.crc32(records),
        uncompressed_size=len(records),
    ).write(chunk)
    chunk_bytes = bytes(chunk.end())
    data_end = RecordBuilder()
    DataEnd(data_section_crc=0).write(data_end)
    contents += chunk_bytes + bytes(data_end.end())

    summary = RecordBuilder()
    schema.write(summary)
    channel.write(summary)
    for _ in range(chunk_index_count):
        ChunkIndex(
            chunk_start_offset=chunk_offset,
            chunk_length=len(chunk_bytes),
            compression=compression,
            compressed_size=len(stored),
            uncompressed_size=len(records),
            message_start_time=CAMERA_START_NS,
            message_end_time=end_time,
            message_index_length=0,
            message_index_offsets={},
        ).write(summary)
    Footer(summary_start=len(contents), summary_offset_start=0, summary_crc=0).write(summary)
    path.write_bytes(contents + bytes(summary.end()) + magic)


@pytest.mark.parametrize(
    ("compression", "compress", "error_pattern"),
    [
        pytest.param(
            "zstd",
            lambda records: zstandard.ZstdCompressor().compress(records + bytes(64)),
            "zstd frame size does not match",
            id="zstd-declared-size",
        ),
        pytest.param(
            "zstd",
            lambda records: zstandard.ZstdCompressor(write_content_size=False).compress(
                records + bytes(64)
            ),
            "zstd chunk expands beyond",
            id="zstd-undeclared-expansion",
        ),
        pytest.param(
            "lz4",
            lambda records: lz4.frame.compress(records + bytes(64), store_size=True),
            "lz4 frame size does not match",
            id="lz4-declared-size",
        ),
        pytest.param(
            "lz4",
            lambda records: lz4.frame.compress(records + bytes(64), store_size=False),
            "lz4 chunk is truncated or expands",
            id="lz4-undeclared-expansion",
        ),
    ],
)
def test_chunk_that_expands_beyond_its_declared_size_is_rejected(
    tmp_path: Path, compression: str, compress: Callable[[bytes], bytes], error_pattern: str
) -> None:
    source = tmp_path / "expanding.mcap"
    _write_single_chunk_mcap(source, compression, compress)
    with pytest.raises(McapMediaError, match=error_pattern):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)


def test_chunk_listed_twice_in_the_index_is_rejected(tmp_path: Path) -> None:
    valid_source = tmp_path / "valid.mcap"
    _write_single_chunk_mcap(valid_source, "", bytes)
    result = export_mcap_camera(valid_source, tmp_path / "valid.mp4", limits=LIMITS)
    assert result.duration_millis == 2000

    source = tmp_path / "duplicate-index.mcap"
    _write_single_chunk_mcap(source, "", bytes, chunk_index_count=2)
    with pytest.raises(McapMediaError, match="lists a chunk more than once"):
        export_mcap_camera(source, tmp_path / "camera.mp4", limits=LIMITS)


def test_camera_export_preserves_an_existing_destination(tmp_path: Path) -> None:
    source = tmp_path / "source.mcap"
    _write_h264_mcap(source)
    destination = tmp_path / "existing.mp4"
    destination.write_bytes(b"existing result")
    with pytest.raises(FileExistsError):
        export_mcap_camera(source, destination, limits=LIMITS)
    assert destination.read_bytes() == b"existing result"


def test_invalid_mcap_is_reported_as_a_camera_export_error(tmp_path: Path) -> None:
    source = tmp_path / "invalid.mcap"
    source.write_bytes(b"invalid recording" * 10)
    destination = tmp_path / "video.mp4"
    with pytest.raises(McapMediaError, match="Invalid MCAP"):
        export_mcap_camera(source, destination)
    assert not destination.exists()


@pytest.mark.parametrize("data_field_type", ["uint8", "byte"])
def test_ros2_cdr_video_preserves_log_timing(tmp_path: Path, data_field_type: str) -> None:
    from mcap_ros2.writer import Writer as Ros2Writer

    source = tmp_path / "cdr.mcap"
    writer = Ros2Writer(str(source))
    schema = writer.register_msgdef(
        ROS2_COMPRESSED_VIDEO_SCHEMA_NAME,
        ROS2_COMPRESSED_VIDEO_SCHEMA.decode().replace("uint8[] data", f"{data_field_type}[] data"),
    )
    for timestamp, packet in zip(FRAME_TIMES_NS, _h264_packets(), strict=True):
        log_time = CAMERA_START_NS + timestamp
        writer.write_message(
            "/ros/camera",
            schema,
            SimpleNamespace(
                timestamp=SimpleNamespace(sec=1, nanosec=0),
                frame_id="camera",
                data=packet,
                format="h264",
            ),
            log_time=log_time,
            publish_time=log_time,
        )
    writer.finish()
    result = export_mcap_camera(source, tmp_path / "cdr.mp4", limits=LIMITS)
    assert result.camera_topic == "/ros/camera"
    assert result.start_timestamp_ns == CAMERA_START_NS
    assert result.duration_millis == SOURCE_DURATION_MILLIS
    _read_timed_frames(result.video_path)


def test_cli_exports_the_exact_requested_topic(tmp_path: Path) -> None:
    source = tmp_path / "two-cameras.mcap"
    _write_h264_mcap(source, TWO_CAMERAS)
    destination = tmp_path / "back.mp4"
    completed = subprocess.run(
        [
            sys.executable,
            "-m",
            "hebbian_mcap.cli",
            str(source),
            str(destination),
            "--topic",
            "/camera/back",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert destination.is_file()
    metadata = json.loads(completed.stdout)
    assert metadata["camera_topic"] == "/camera/back"
    assert metadata["start_timestamp_ns"] == BACK_CAMERA_START_NS
    assert metadata["duration_millis"] == SOURCE_DURATION_MILLIS


def test_cli_reports_a_failed_export(tmp_path: Path) -> None:
    source = tmp_path / "two-cameras.mcap"
    _write_h264_mcap(source, TWO_CAMERAS)
    destination = tmp_path / "camera.mp4"
    completed = subprocess.run(
        [sys.executable, "-m", "hebbian_mcap.cli", str(source), str(destination)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 2
    assert "select exactly one camera topic" in completed.stderr
    assert completed.stdout == ""
    assert not destination.exists()


def test_exports_a_rust_written_recording_with_separate_telemetry(tmp_path: Path) -> None:
    from hebbian_mcap import NO_SCHEMA_ID, GroupedMcapWriter

    source = tmp_path / "native-recording.mcap"
    with GroupedMcapWriter(source) as writer:
        schema_id = writer.register_schema(
            "foxglove.CompressedVideo", "protobuf", COMPRESSED_VIDEO_SCHEMA
        )
        video_channel = writer.register_channel(
            "/cameras/front/video", "protobuf", schema_id, group="video"
        )
        telemetry_channel = writer.register_channel(
            "/state", "json", NO_SCHEMA_ID, group="telemetry"
        )
        for timestamp, packet in zip(FRAME_TIMES_NS, _h264_packets(), strict=True):
            log_time = CAMERA_START_NS + timestamp
            # The wire timestamp can exceed signed 64-bit nanoseconds.
            message_timestamp = 2**63 + timestamp
            writer.write_message(telemetry_channel, log_time, b'{"position": 0.5}')
            writer.write_message(
                video_channel,
                log_time,
                encode_compressed_video(message_timestamp, "front", packet, "h264"),
            )
    result = export_mcap_camera(source, tmp_path / "native.mp4", limits=LIMITS)
    assert result.camera_topic == "/cameras/front/video"
    assert result.start_timestamp_ns == CAMERA_START_NS
    assert result.duration_millis == SOURCE_DURATION_MILLIS
    with av.open(result.video_path) as output:
        assert len(list(output.decode(video=0))) == len(FRAME_TIMES_NS)
