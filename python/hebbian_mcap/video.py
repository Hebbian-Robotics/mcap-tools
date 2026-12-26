"""Stream one MCAP camera to MP4 while preserving irregular log-time intervals.

Requires the optional ``video`` extra. Decoding is synchronous; callers own
process isolation when a hard native-decoder deadline is required.
"""

from __future__ import annotations

import base64
import json
import math
import os
import tempfile
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass, field, replace
from enum import Enum, auto
from fractions import Fraction
from pathlib import Path
from struct import error as StructError
from typing import Literal

import av
import numpy as np
from av.container import OutputContainer
from av.stream import Stream
from av.video.codeccontext import VideoCodecContext
from av.video.stream import VideoStream
from mcap.exceptions import McapError
from mcap.records import Schema
from mcap_protobuf.decoder import DecoderFactory as ProtobufDecoderFactory
from mcap_ros2.decoder import DecoderFactory as Ros2DecoderFactory

from ._native import COMPRESSED_IMAGE_SCHEMAS as _COMPRESSED_IMAGES
from ._native import MAXIMUM_FRAME_BYTES as MAXIMUM_FRAME_BYTES
from ._native import MAXIMUM_VIDEO_INTERVAL_TICKS as MAXIMUM_VIDEO_INTERVAL_TICKS
from ._native import RAW_IMAGE_SCHEMAS as _RAW_IMAGES
from ._native import (
    VIDEO_SCHEMAS,
    VIDEO_TICKS_PER_SECOND,
    NativeCameraReader,
    NativeRemuxState,
    check_dimensions,
    compressed_layout,
    raw_layout,
)

PASSTHROUGH_VIDEO_SCHEMA_NAMES = frozenset(VIDEO_SCHEMAS)
# Fits one maximum frame as base64 JSON (4/3 of its bytes) plus the writer's
# default 1 MiB chunk target of neighboring messages.
DEFAULT_MAXIMUM_CHUNK_BYTES = MAXIMUM_FRAME_BYTES * 3 // 2
NANOSECONDS_PER_SECOND = 1_000_000_000
NANOSECONDS_PER_VIDEO_TICK = NANOSECONDS_PER_SECOND // VIDEO_TICKS_PER_SECOND
VIDEO_TIME_BASE = Fraction(1, VIDEO_TICKS_PER_SECOND)
COMPRESSED_IMAGE_SCHEMAS = frozenset(_COMPRESSED_IMAGES)
RAW_IMAGE_SCHEMAS = frozenset(_RAW_IMAGES)


@dataclass(frozen=True)
class CameraExportLimits:
    maximum_frame_pixels: int = 33554432
    maximum_frames_per_second: float = 240.0
    minimum_duration_seconds: float = 0.001
    maximum_duration_seconds: float = 86400.0
    maximum_chunk_bytes: int = DEFAULT_MAXIMUM_CHUNK_BYTES

    def __post_init__(self) -> None:
        if type(self.maximum_frame_pixels) is not int or self.maximum_frame_pixels <= 0:
            raise ValueError("maximum_frame_pixels must be a positive integer")
        if type(self.maximum_chunk_bytes) is not int or self.maximum_chunk_bytes <= 0:
            raise ValueError("maximum_chunk_bytes must be a positive integer")
        for value in (
            self.maximum_frames_per_second,
            self.minimum_duration_seconds,
            self.maximum_duration_seconds,
        ):
            if (
                isinstance(value, bool)
                or not isinstance(value, int | float)
                or not math.isfinite(value)
                or value <= 0
            ):
                raise ValueError("video limits must be finite and positive")
        if self.minimum_duration_seconds > self.maximum_duration_seconds:
            raise ValueError("video duration limits are reversed")


class _CameraKind(Enum):
    H264 = auto()
    COMPRESSED_IMAGE = auto()
    RAW_IMAGE = auto()


type _ImageCameraKind = Literal[_CameraKind.COMPRESSED_IMAGE, _CameraKind.RAW_IMAGE]


_CAMERA_KIND_BY_SCHEMA = {
    **dict.fromkeys(PASSTHROUGH_VIDEO_SCHEMA_NAMES, _CameraKind.H264),
    **dict.fromkeys(COMPRESSED_IMAGE_SCHEMAS, _CameraKind.COMPRESSED_IMAGE),
    **dict.fromkeys(RAW_IMAGE_SCHEMAS, _CameraKind.RAW_IMAGE),
}


class McapMediaError(RuntimeError):
    """The selected camera could not be prepared within the supported profile."""


@dataclass(frozen=True, slots=True)
class PreparedMcapVideo:
    video_path: Path = field(repr=False)
    duration_millis: int
    camera_topic: str = field(repr=False)
    start_timestamp_ns: int


def _field(message: object, name: str) -> object:
    return message.get(name) if isinstance(message, Mapping) else getattr(message, name, None)


def _frame_bytes(message: object) -> bytes:
    payload = _field(message, "data")
    if isinstance(payload, str):
        if len(payload) > MAXIMUM_FRAME_BYTES * 2:
            raise McapMediaError("camera payload exceeds the byte limit")
        payload = base64.b64decode(payload, validate=True)
    if isinstance(payload, np.ndarray) and (payload.ndim != 1 or payload.dtype != np.uint8):
        raise McapMediaError("camera payload must be a one-dimensional byte array")
    if not isinstance(payload, bytes | bytearray | memoryview | list | np.ndarray):
        raise McapMediaError("camera message has no byte payload")
    byte_count = payload.nbytes if isinstance(payload, memoryview | np.ndarray) else len(payload)
    if not 0 < byte_count <= MAXIMUM_FRAME_BYTES:
        raise McapMediaError("camera payload is empty or exceeds the byte limit")
    if isinstance(payload, list) and any(type(byte) is not int for byte in payload):
        raise McapMediaError("camera payload array must contain integer bytes")
    return bytes(payload)


def _camera_decoder(reader: NativeCameraReader, schema: Schema) -> Callable[[bytes], object]:
    if reader.elementary_video:
        return bytes
    if reader.message_encoding == "json":
        return json.loads
    for factory in (Ros2DecoderFactory(), ProtobufDecoderFactory()):
        decoder = factory.decoder_for(reader.message_encoding, schema)
        if decoder is not None:
            return decoder
    raise McapMediaError("unsupported camera message encoding")


def _frames(
    reader: NativeCameraReader, decoder: Callable[[bytes], object]
) -> Iterator[tuple[int, int, int, object]]:
    while batch := reader.next_batch():
        for timestamp, duration, elapsed, data in batch:
            yield timestamp, duration, elapsed, decoder(data)


@dataclass(frozen=True, slots=True)
class _Window:
    start_ns: int
    end_ns: int

    def __post_init__(self) -> None:
        if (
            type(self.start_ns) is not int
            or type(self.end_ns) is not int
            or not 0 <= self.start_ns < self.end_ns <= 2**64
        ):
            raise ValueError(
                "expected a nonempty log-time window within unsigned 64-bit nanoseconds"
            )


def _decode_image(
    message: object, kind: _ImageCameraKind, limits: CameraExportLimits
) -> av.VideoFrame:
    payload = _frame_bytes(message)
    if kind is _CameraKind.COMPRESSED_IMAGE:
        encoding = _field(message, "format")
        if not isinstance(encoding, str):
            raise McapMediaError("compressed image is missing its format")
        codec_name, decoder_pixel_limit = compressed_layout(
            payload, encoding, limits.maximum_frame_pixels
        )
        decoder = av.CodecContext.create(codec_name, "r")
        decoder.thread_count = 1
        decoder.options = {"max_pixels": str(decoder_pixel_limit)}
        decoder.open()
        if "max_pixels" in decoder.options:
            raise McapMediaError("image decoder does not support a pixel limit")
        frames = decoder.decode(av.Packet(payload))
        if len(frames) != 1 or not isinstance(frames[0], av.VideoFrame):
            raise McapMediaError("compressed image must decode to one video frame")
        frame = frames[0]
        check_dimensions(frame.width, frame.height, limits.maximum_frame_pixels)
        return frame.reformat(format="rgb24")
    encoding = _field(message, "encoding")
    width, height, step = (_field(message, name) for name in ("width", "height", "step"))
    if (
        not isinstance(encoding, str)
        or type(width) is not int
        or type(height) is not int
        or type(step) is not int
    ):
        raise McapMediaError("unsupported raw image pixel format or dimensions")
    pixel_format, channels = raw_layout(
        encoding, width, height, step, len(payload), limits.maximum_frame_pixels
    )
    pixels = np.frombuffer(payload, dtype=np.uint8).reshape(height, step)[:, : width * channels]
    shape = (height, width) if channels == 1 else (height, width, channels)
    return av.VideoFrame.from_ndarray(
        np.ascontiguousarray(pixels.reshape(shape)), format=pixel_format
    ).reformat(format="rgb24")


def _h264_packet(
    message: object, limits: CameraExportLimits, state: NativeRemuxState
) -> tuple[av.Packet, tuple[int, int] | None]:
    if isinstance(message, bytes):
        data = message
    else:
        if _field(message, "format") != "h264":
            raise McapMediaError("compressed video must use the h264 format")
        data = _frame_bytes(message)
    payload, keyframe, configuration = state.prepare(data)
    dimensions = None
    if configuration is not None:
        parser = av.CodecContext.create("h264", "r")
        parser.parse(configuration + payload)
        parser.parse(None)
        check_dimensions(parser.width, parser.height, limits.maximum_frame_pixels)
        dimensions = (parser.width, parser.height)
    packet = av.Packet(payload)
    packet.is_keyframe = keyframe
    return packet, dimensions


def _write_camera_video(
    output: OutputContainer,
    reader: NativeCameraReader,
    limits: CameraExportLimits,
) -> int:
    stream: Stream | None = None
    remux = NativeRemuxState()
    source_dimensions: tuple[int, int] | None = None
    duration_millis = 0
    schema_id, name, encoding, data = reader.schema
    schema = Schema(id=schema_id, name=name, encoding=encoding, data=data)
    camera_kind = _CAMERA_KIND_BY_SCHEMA[name]
    for timestamp_ticks, duration_ticks, elapsed_millis, message in _frames(
        reader, _camera_decoder(reader, schema)
    ):
        if camera_kind is _CameraKind.H264:
            packet, dimensions = _h264_packet(message, limits, remux)
            if stream is None:
                if not packet.is_keyframe or dimensions is None:
                    raise McapMediaError("H.264 recording must start with a configured keyframe")
                source_dimensions = dimensions
                stream = output.add_mux_stream(
                    "h264",
                    width=dimensions[0],
                    height=dimensions[1],
                    time_base=VIDEO_TIME_BASE,
                )
            elif dimensions is not None and dimensions != source_dimensions:
                raise McapMediaError("camera resolution changed during export")
            packet.pts = packet.dts = timestamp_ticks
            packet.time_base = VIDEO_TIME_BASE
            packet.stream = stream
        else:
            frame = _decode_image(message, camera_kind, limits)
            if stream is None:
                stream = output.add_stream(
                    "libx264rgb",
                    rate=30,
                    width=frame.width,
                    height=frame.height,
                    pix_fmt="rgb24",
                    time_base=VIDEO_TIME_BASE,
                    options={
                        "crf": "0",
                        "preset": "ultrafast",
                        "tune": "zerolatency",
                        "x264-params": "bframes=0:repeat-headers=1:aud=1",
                    },
                )
                stream.codec_context.thread_count = 1
            if not isinstance(stream, VideoStream) or (frame.width, frame.height) != (
                stream.width,
                stream.height,
            ):
                raise McapMediaError("camera resolution changed during export")
            frame.pts, frame.time_base = timestamp_ticks, VIDEO_TIME_BASE
            packets = stream.encode(frame)
            if len(packets) != 1:
                raise McapMediaError("image encoder did not return one packet per frame")
            packet = packets[0]
        packet.duration = duration_ticks
        output.mux(packet)
        duration_millis = elapsed_millis
    if (
        isinstance(stream, VideoStream)
        and isinstance(stream.codec_context, VideoCodecContext)
        and stream.encode(None)
    ):
        raise McapMediaError("image encoder returned unexpected delayed frames")
    return duration_millis


def _export_camera(
    source_path: Path,
    output_path: Path,
    camera_topic: str | None,
    limits: CameraExportLimits,
    window: _Window,
) -> PreparedMcapVideo:
    maximum_ns = int(min(limits.maximum_duration_seconds * NANOSECONDS_PER_SECOND, 2**64 - 1))
    minimum_ns = limits.minimum_duration_seconds * NANOSECONDS_PER_SECOND
    if minimum_ns > maximum_ns:
        raise McapMediaError("camera duration is outside the export limits")
    reader = NativeCameraReader(
        source_path,
        camera_topic,
        window.start_ns,
        window.end_ns - 1,
        min(limits.maximum_chunk_bytes, 2**63 - 1),
        math.ceil(
            min(limits.maximum_duration_seconds * limits.maximum_frames_per_second, 2**64 - 1)
        ),
        math.ceil(minimum_ns),
        maximum_ns,
        limits.maximum_frames_per_second,
    )
    with av.open(
        output_path,
        "w",
        format="mp4",
        options={"video_track_timescale": str(VIDEO_TICKS_PER_SECOND)},
    ) as output:
        duration_millis = _write_camera_video(output, reader, limits)
    return PreparedMcapVideo(output_path, duration_millis, reader.topic, reader.start_timestamp_ns)


_DEFAULT_EXPORT_LIMITS = CameraExportLimits()


def export_mcap_camera(
    source_path: Path,
    output_path: Path,
    *,
    camera_topic: str | None = None,
    limits: CameraExportLimits = _DEFAULT_EXPORT_LIMITS,
    start_ns: int = 0,
    end_ns: int = 2**64,
) -> PreparedMcapVideo:
    """Export a selected camera without modifying source or existing destination.

    Select MCAP log times in [start_ns, end_ns). The first selected H.264 frame
    must be a configured keyframe. No frames outside the window are included.
    PTS are MCAP log times relative to the first selected frame, rounded to the
    nearest microsecond. The last frame repeats the preceding positive interval.
    Requires at least two frames with distinct rounded times and gaps no larger
    than 2,147.483647 seconds. H.264 without B-frames is remuxed with lossless AUD
    repair. JPEG/PNG and supported 8-bit raw images are encoded as lossless RGB
    H.264. The returned :class:`PreparedMcapVideo` reports the selected topic and
    original first log timestamp.
    """
    window = _Window(start_ns, end_ns)
    source_path = source_path.resolve(strict=True)
    if not source_path.is_file() or source_path.stat().st_size == 0:
        raise McapMediaError("MCAP source must be a nonempty local file")
    if output_path.exists() or output_path.is_symlink():
        raise FileExistsError(output_path)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent, prefix=".camera-export-") as directory:
        staged_path = Path(directory) / "video.mp4"
        try:
            result = _export_camera(source_path, staged_path, camera_topic, limits, window)
        except (McapError, StructError) as error:
            raise McapMediaError(f"Invalid MCAP recording: {error}") from error
        except McapMediaError:
            raise
        except (RuntimeError, ValueError, OverflowError) as error:
            raise McapMediaError(
                f"MCAP camera cannot be exported with the requested profile: {error}"
            ) from error
        os.link(staged_path, output_path)
        return replace(result, video_path=output_path)
