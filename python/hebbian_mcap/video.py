"""Stream one MCAP camera to MP4 while preserving irregular log-time intervals.

Requires the optional ``video`` extra. Decoding is synchronous; callers own
process isolation when a hard native-decoder deadline is required.
"""

from __future__ import annotations

import base64
import math
from collections.abc import Callable
from dataclasses import dataclass, field
from fractions import Fraction
from pathlib import Path
from struct import error as StructError
from typing import Any, Literal

import av
import numpy as np
from av.stream import Stream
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
    export_camera,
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


class McapMediaError(RuntimeError):
    """The selected camera could not be prepared within the supported profile."""


@dataclass(frozen=True, slots=True)
class PreparedMcapVideo:
    video_path: Path = field(repr=False)
    duration_millis: int
    camera_topic: str = field(repr=False)
    start_timestamp_ns: int


type _Schema = tuple[str, int, str, str, bytes]
type _Timing = tuple[int, int]


def _decoder(identity: _Schema) -> Callable[[bytes], Any]:
    message_encoding, schema_id, name, encoding, data = identity
    schema = Schema(id=schema_id, name=name, encoding=encoding, data=data)
    for factory in (Ros2DecoderFactory(), ProtobufDecoderFactory()):
        decoder = factory.decoder_for(message_encoding, schema)
        if decoder is not None:
            return decoder
    raise McapMediaError("unsupported camera message encoding")


class _PyAV:
    """Codec and container calls for the Rust export loop."""

    def __init__(self, path: Path, schema: _Schema | None) -> None:
        self.decoder = _decoder(schema) if schema is not None else None
        self.output = av.open(
            path, "w", format="mp4", options={"video_track_timescale": str(VIDEO_TICKS_PER_SECOND)}
        )
        self.video: Stream | None = None
        self.encoder: VideoStream | None = None

    def decode_message(
        self, data: bytes, raw: bool
    ) -> tuple[bytes, str, tuple[int, int, int] | None]:
        if self.decoder is None:
            raise McapMediaError("missing camera decoder")
        message = self.decoder(data)
        payload = getattr(message, "data", None)
        if isinstance(payload, str):
            if len(payload) > MAXIMUM_FRAME_BYTES * 2:
                raise McapMediaError("camera payload exceeds the byte limit")
            payload = base64.b64decode(payload, validate=True)
        if isinstance(payload, np.ndarray) and (payload.ndim != 1 or payload.dtype != np.uint8):
            raise McapMediaError("camera payload must be a one-dimensional byte array")
        if not isinstance(payload, bytes | bytearray | memoryview | np.ndarray | list):
            raise McapMediaError("camera message has no byte payload")
        size = payload.nbytes if isinstance(payload, memoryview | np.ndarray) else len(payload)
        if size > MAXIMUM_FRAME_BYTES:
            raise McapMediaError("camera payload exceeds the byte limit")
        if isinstance(payload, list) and any(type(item) is not int for item in payload):
            raise McapMediaError("camera payload array must contain integer bytes")
        if raw:
            width, height, step = (
                getattr(message, field_name, None) for field_name in ("width", "height", "step")
            )
            encoding = getattr(message, "encoding", None)
            if (
                not isinstance(encoding, str)
                or type(width) is not int
                or type(height) is not int
                or type(step) is not int
            ):
                raise McapMediaError("unsupported raw image pixel format or dimensions")
            return bytes(payload), encoding, (width, height, step)
        encoding = getattr(message, "format", None)
        if not isinstance(encoding, str):
            raise McapMediaError("compressed message is missing its format")
        return bytes(payload), encoding, None

    @staticmethod
    def probe(configuration: bytes, data: bytes) -> tuple[int, int]:
        parser = av.CodecContext.create("h264", "r")
        parser.parse(configuration + data)
        parser.parse(None)
        return parser.width, parser.height

    def remux(
        self, data: bytes, keyframe: bool, dimensions: tuple[int, int] | None, timing: _Timing
    ) -> None:
        if self.video is None:
            if dimensions is None:
                raise McapMediaError("missing H.264 configuration")
            self.video = self.output.add_mux_stream(
                "h264", width=dimensions[0], height=dimensions[1], time_base=VIDEO_TIME_BASE
            )
        packet = av.Packet(data)
        packet.is_keyframe = keyframe
        packet.stream = self.video
        packet.time_base = VIDEO_TIME_BASE
        packet.pts = packet.dts = timing[0]
        packet.duration = timing[1]
        self.output.mux(packet)

    @staticmethod
    def decode_image(
        data: bytes, codec: Literal["mjpeg", "png"], maximum_pixels: int
    ) -> av.VideoFrame:
        decoder = av.CodecContext.create(codec, "r")
        decoder.thread_count = 1
        decoder.options = {"max_pixels": str(maximum_pixels)}
        decoder.open()
        if "max_pixels" in decoder.options:
            raise McapMediaError("image decoder does not support a pixel limit")
        frames = decoder.decode(av.Packet(data))
        if len(frames) != 1 or not isinstance(frames[0], av.VideoFrame):
            raise McapMediaError("compressed image must decode to one video frame")
        return frames[0]

    def encode_raw(
        self,
        data: bytes,
        pixel_format: str,
        width: int,
        height: int,
        channels: int,
        timing: _Timing,
    ) -> None:
        shape = (height, width) if channels == 1 else (height, width, channels)
        pixels = np.frombuffer(data, dtype=np.uint8).reshape(shape)
        self.encode(av.VideoFrame.from_ndarray(pixels, format=pixel_format), timing)

    def encode(self, frame: av.VideoFrame, timing: _Timing) -> None:
        if self.encoder is None:
            self.encoder = self.output.add_stream(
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
            self.encoder.codec_context.thread_count = 1
        frame = frame.reformat(format="rgb24")
        frame.pts, frame.time_base = timing[0], VIDEO_TIME_BASE
        packets = self.encoder.encode(frame)
        if len(packets) != 1:
            raise McapMediaError("image encoder did not return one packet per frame")
        packets[0].duration = timing[1]
        self.output.mux(packets[0])

    def finish(self) -> None:
        if self.encoder is not None and self.encoder.encode(None):
            raise McapMediaError("image encoder returned unexpected delayed frames")

    def close(self) -> None:
        self.output.close()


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
    if type(start_ns) is not int or type(end_ns) is not int or not 0 <= start_ns < end_ns <= 2**64:
        raise ValueError("expected a nonempty log-time window within unsigned 64-bit nanoseconds")
    try:
        elapsed, topic, timestamp = export_camera(
            source_path,
            output_path,
            camera_topic,
            start_ns,
            end_ns - 1,
            min(limits.maximum_chunk_bytes, 2**63 - 1),
            min(limits.maximum_frame_pixels, 2**64 - 1),
            limits.minimum_duration_seconds,
            limits.maximum_duration_seconds,
            limits.maximum_frames_per_second,
            _PyAV,
        )
    except (McapError, StructError) as error:
        raise McapMediaError(f"Invalid MCAP recording: {error}") from error
    except McapMediaError:
        raise
    except (RuntimeError, ValueError, OverflowError) as error:
        raise McapMediaError(
            f"MCAP camera cannot be exported with the requested profile: {error}"
        ) from error
    return PreparedMcapVideo(output_path, elapsed, topic, timestamp)
