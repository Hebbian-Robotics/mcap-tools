from __future__ import annotations

import json
import re
from dataclasses import replace
from fractions import Fraction
from pathlib import Path

import av
import numpy as np
import pytest
from av.video.codeccontext import VideoCodecContext
from hebbian_mcap import (
    COMPRESSED_VIDEO_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA_NAME,
    encode_compressed_video,
)
from hebbian_mcap.video import CameraExportLimits, McapMediaError, export_mcap_camera
from mcap.reader import make_reader
from mcap.writer import CompressionType, IndexType, Writer

CAMERA_START_NS = 1_700_000_000_000_000_000
BACK_CAMERA_START_NS = CAMERA_START_NS + 1_000_000_000
TWO_CAMERAS = (("/camera/front", CAMERA_START_NS), ("/camera/back", BACK_CAMERA_START_NS))
# Real MCAP capture can deliver adjacent frames in bursts without exceeding
# the supported average frame rate.
FRAME_TIMES_NS = (0, 147_400, 5_000_147_800, 5_500_147_800)
SOURCE_DURATION_MILLIS = 6001
LIMITS = CameraExportLimits(maximum_frame_pixels=256, maximum_frames_per_second=60)


def _h264_packets(width: int = 16) -> list[bytes]:
    encoder = av.CodecContext.create("libx264", "w")
    encoder.width = encoder.height = width
    encoder.pix_fmt = "yuv420p"
    encoder.time_base = Fraction(1, 30)
    encoder.thread_count = 1
    encoder.options = {
        "preset": "ultrafast",
        "tune": "zerolatency",
        "x264-params": "keyint=2:min-keyint=2:scenecut=0:repeat-headers=1:aud=1:bframes=0",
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


def _read_timed_frames(path: Path) -> list[av.VideoFrame]:
    with av.open(path) as video:
        frames = list(video.decode(video=0))
    # Rounding each interval separately would lose a microsecond by the third frame.
    for frame, timestamp_us in zip(frames, (0, 147, 5_000_148, 5_500_148), strict=True):
        assert frame.pts is not None
        assert frame.time_base is not None
        assert frame.pts * frame.time_base == Fraction(timestamp_us, 1_000_000)
    return frames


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


@pytest.mark.parametrize("image_format", ["rgb8", "png", "jpeg"])
def test_selected_image_camera_respects_pixel_limits_and_preserves_timing(
    tmp_path: Path, image_format: str
) -> None:
    source = tmp_path / "images.mcap"
    pixels = np.arange(16 * 16 * 3, dtype=np.uint8).reshape(16, 16, 3)
    if image_format == "rgb8":
        schema_name = "foxglove.RawImage"
        payload = {
            "width": 16,
            "height": 16,
            "step": 48,
            "encoding": "rgb8",
            "data": list(pixels.tobytes()),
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
    from types import SimpleNamespace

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
    import subprocess
    import sys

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
