from collections.abc import Iterable
from pathlib import Path
from typing import IO, Literal, final

class NativeWriter:
    def __init__(
        self,
        output: IO[bytes],
        chunk_size: int,
        chunk_size_by_group: dict[str, int],
        compression: str,
        library: str,
    ) -> None: ...
    def register_schema(self, name: str, encoding: str, data: bytes) -> int: ...
    def register_channel(
        self,
        topic: str,
        message_encoding: str,
        schema_id: int,
        group: str,
        metadata: dict[str, str],
    ) -> int: ...
    def write_message(
        self, channel_id: int, log_time: int, data: bytes, publish_time: int, sequence: int
    ) -> None: ...
    def write_merged(self, messages: Iterable[tuple[int, int, bytes, int, int]]) -> None: ...
    def add_metadata(self, name: str, metadata: dict[str, str]) -> None: ...
    def add_attachment(
        self, name: str, media_type: str, data: bytes, log_time: int, create_time: int
    ) -> None: ...
    def finish(self) -> None: ...
    def abort(self) -> None: ...

COMPRESSED_VIDEO_SCHEMA: bytes
COMPRESSED_VIDEO_SCHEMA_NAME: str
DEFAULT_CHUNK_SIZE_BYTES: int
DEFAULT_LIBRARY_IDENTIFIER: str
ROS2_COMPRESSED_VIDEO_SCHEMA: bytes
ROS2_COMPRESSED_VIDEO_SCHEMA_NAME: str
JOINT_STATE_SCHEMA: bytes

@final
class CompressedVideo:
    @property
    def timestamp_nanoseconds(self) -> int | None: ...
    @property
    def frame_id(self) -> str: ...
    @property
    def data(self) -> bytes: ...
    @property
    def format(self) -> str: ...

@final
class CompressedVideoCodec:
    def __init__(
        self, message_encoding: str, schema_encoding: str, schema_name: str, schema_data: bytes
    ) -> None: ...
    def decode(self, message: bytes) -> CompressedVideo: ...
    def replace_data(self, message: bytes, data: bytes) -> bytes: ...

def encode_compressed_video(
    timestamp_nanoseconds: int,
    frame_id: str,
    data: bytes,
    format: str,
    message_encoding: str = "protobuf",
) -> bytes: ...
def encode_joint_state(
    timestamp_nanoseconds: int,
    frame_id: str,
    names: list[str],
    positions: list[float],
    velocities: list[float] = [],
    efforts: list[float] = [],
) -> bytes: ...

class NativePictureCodingScanner:
    def update(self, access_unit: bytes) -> None: ...
    def result(self) -> tuple[int, int, int, int]: ...

def annex_b_nal_offsets_and_types(stream: bytes) -> list[tuple[int, int]]: ...
def count_h264_pictures(stream: bytes) -> int: ...

VIDEO_TICKS_PER_SECOND: int
MAXIMUM_VIDEO_INTERVAL_TICKS: int

class InspectedPicture:
    data: bytes
    coding: tuple[int, int, int, int]
    is_keyframe: bool
    sequence_parameters: bytes | None
    picture_parameters: bytes | None

class NativeFrameClock:
    def __init__(self, start_ns: int, maximum_duration_ns: int) -> None: ...
    def advance(self, timestamp_ns: int) -> tuple[int, int]: ...
    def finish(self, minimum_duration_ns: int, maximum_fps: float) -> tuple[int, int]: ...

def inspect_access_unit(access_unit: bytes, *, for_remux: bool = False) -> InspectedPicture: ...
def split_annex_b_stream(stream: bytes) -> list[tuple[bytes, bool, bool]]: ...
def mp4_timing(timestamp_ns: int, duration_ns: int) -> tuple[int, int, int]: ...

MAXIMUM_FRAME_BYTES: int

class NativeCameraReader:
    def __init__(
        self,
        path: Path,
        topic: str | None,
        start_ns: int,
        last_ns: int,
        maximum_chunk_bytes: int,
        maximum_frames: int,
        minimum_duration_ns: int,
        maximum_duration_ns: int,
        maximum_fps: float,
    ) -> None: ...
    topic: str
    start_timestamp_ns: int
    elementary_video: bool
    message_encoding: str
    schema: tuple[int, str, str, bytes]
    def next_batch(self) -> list[tuple[int, int, int, bytes]]: ...

def compressed_layout(
    data: bytes, format: str, maximum_pixels: int
) -> tuple[Literal["mjpeg", "png"], int]: ...
def raw_layout(
    encoding: str, width: int, height: int, step: int, size: int, maximum_pixels: int
) -> tuple[str, int]: ...
def check_dimensions(width: int, height: int, maximum_pixels: int) -> None: ...

class NativeRemuxState:
    def prepare(self, access_unit: bytes) -> tuple[bytes, bool, bytes | None]: ...

VIDEO_SCHEMAS: list[str]
COMPRESSED_IMAGE_SCHEMAS: list[str]
RAW_IMAGE_SCHEMAS: list[str]
