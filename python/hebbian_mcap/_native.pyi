from collections.abc import Callable, Iterable
from pathlib import Path
from types import TracebackType
from typing import IO, Literal, Never, Self, final, overload

from ._writer import ChannelId, SchemaId

@final
class TimestampIndex:
    def log_times(self, channel_id: int) -> bytes | None: ...

def open_timestamp_index(path: str | Path) -> TimestampIndex | None: ...

@final
class BatchReader:
    @property
    def validates_definitions(self) -> bool: ...
    def __iter__(self) -> Self: ...
    def __next__(self) -> tuple[int, str, bytes, bytes, list[bytes]]: ...

def open_batches(
    path: str | Path,
    *,
    channel_ids: list[int] | None = None,
    topics: list[str] | None = None,
    start_ns: int | None = None,
    end_ns: int | None = None,
    max_messages: int = ...,
    max_bytes: int = ...,
    validate_crcs: bool = False,
    maximum_chunk_bytes: int = ...,
) -> BatchReader | None: ...
@overload
def decode_telemetry(
    schema_name: str,
    schema_data: bytes,
    payloads: list[bytes],
    *,
    include_child_frame_id: Literal[False] = False,
    numeric_fields: list[str] | None = None,
) -> dict[str, tuple[int, bytes]] | None: ...
@overload
def decode_telemetry(
    schema_name: str,
    schema_data: bytes,
    payloads: list[bytes],
    *,
    include_child_frame_id: Literal[True],
    numeric_fields: list[str] | None = None,
) -> tuple[dict[str, tuple[int, bytes]], tuple[bytes, bytes] | None] | None: ...
def verify_integrity(path: str | Path) -> None: ...

class NativeWriter:
    def __new__(
        cls,
        output: str | IO[bytes],
        chunk_size: int,
        chunk_size_by_group: dict[str, int],
        compression: str,
        library: str,
    ) -> Self: ...
    def register_schema(self, name: str, encoding: str, data: bytes) -> SchemaId: ...
    def register_channel(
        self,
        topic: str,
        message_encoding: str,
        schema_id: SchemaId,
        *,
        group: str,
        metadata: dict[str, str] | None = None,
    ) -> ChannelId: ...
    def write_message(
        self,
        channel_id: ChannelId,
        log_time: int,
        data: bytes,
        publish_time: int | None = None,
        sequence: int = 0,
    ) -> None: ...
    def write_merged(self, messages: Iterable[tuple[ChannelId, int, bytes, int, int]]) -> None: ...
    def add_metadata(self, name: str, data: dict[str, str]) -> None: ...
    def add_attachment(
        self, name: str, media_type: str, data: bytes, *, log_time: int = 0, create_time: int = 0
    ) -> None: ...
    def finish(self) -> None: ...
    def abort(self) -> None: ...
    def __enter__(self) -> Self: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None: ...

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
class H264Picture:
    @property
    def is_keyframe(self) -> bool: ...
    @property
    def has_parameter_sets(self) -> bool: ...
    @property
    def reorder_depth(self) -> int: ...
    @property
    def repaired_message(self) -> bytes | None: ...

@final
class CompressedVideoCodec:
    def __init__(
        self, message_encoding: str, schema_encoding: str, schema_name: str, schema_data: bytes
    ) -> None: ...
    def decode(self, message: bytes) -> CompressedVideo: ...
    def inspect_h264(self, message: bytes) -> H264Picture: ...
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
    velocities: list[float] = ...,
    efforts: list[float] = ...,
) -> bytes: ...

@final
class PictureCodingSnapshot:
    def __new__(cls, state: Never, /) -> Self: ...

class NativePictureCodingScanner:
    def __init__(
        self,
        picture_count: int = 0,
        b_picture_count: int = 0,
        reorder_depth: int = 0,
        trailing_b_pictures: int = 0,
        preceding_b_run: int | None = None,
    ) -> None: ...
    def snapshot(self) -> PictureCodingSnapshot: ...
    @staticmethod
    def from_snapshot(snapshot: PictureCodingSnapshot) -> NativePictureCodingScanner: ...
    def update(self, access_unit: bytes) -> None: ...
    def result(self) -> tuple[int, int, int, int]: ...

def annex_b_nal_offsets_and_types(stream: bytes) -> list[tuple[int, int]]: ...
def count_h264_pictures(stream: bytes) -> int: ...

VIDEO_TICKS_PER_SECOND: int
MAXIMUM_VIDEO_INTERVAL_TICKS: int

@final
class InspectedPicture:
    @property
    def data(self) -> bytes: ...
    @property
    def coding(self) -> tuple[int, int, int, int]: ...
    @property
    def is_keyframe(self) -> bool: ...
    @property
    def sequence_parameters(self) -> bytes | None: ...
    @property
    def picture_parameters(self) -> bytes | None: ...

class NativeFrameClock:
    def __init__(self, start_ns: int, maximum_duration_ns: int) -> None: ...
    def advance(self, timestamp_ns: int) -> tuple[int, int]: ...
    def finish(self, minimum_duration_ns: int, maximum_fps: float) -> tuple[int, int]: ...

def inspect_access_unit(access_unit: bytes, *, for_remux: bool = False) -> InspectedPicture: ...
def split_annex_b_stream(stream: bytes) -> list[tuple[bytes, bool, bool]]: ...
def mp4_timing(timestamp_ns: int, duration_ns: int) -> tuple[int, int, int]: ...

MAXIMUM_FRAME_BYTES: int

def export_camera(
    source: Path,
    output: Path,
    topic: str | None,
    start_ns: int,
    last_ns: int,
    maximum_chunk_bytes: int,
    maximum_pixels: int,
    minimum_seconds: float,
    maximum_seconds: float,
    maximum_fps: float,
    backend_factory: Callable[[Path, tuple[str, int, str, str, bytes] | None], object],
) -> tuple[int, str, int]: ...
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

@final
class JointStateColumn:
    @property
    def offsets(self) -> bytes: ...
    @property
    def values(self) -> bytes: ...

@final
class JointStateBatch:
    @property
    def position(self) -> JointStateColumn: ...
    @property
    def velocity(self) -> JointStateColumn: ...
    @property
    def effort(self) -> JointStateColumn: ...

@final
class JointStateChannel:
    def __len__(self) -> int: ...
    @property
    def log_times(self) -> bytes: ...
    @property
    def publish_times(self) -> bytes: ...
    def raw(self) -> list[bytes]: ...
    def decode(self) -> JointStateBatch: ...

def read_joint_state_channel(
    path: Path | str,
    channel_id: int,
    *,
    start_ns: int = 0,
    end_ns: int | None = None,
    maximum_chunk_bytes: int = ...,
) -> JointStateChannel | None: ...
def decode_joint_states(payloads: list[bytes]) -> JointStateBatch: ...
