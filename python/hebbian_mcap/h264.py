"""H.264 Annex B inspection and lossless access-unit delimiter repair."""

from dataclasses import dataclass
from typing import Self

from hebbian_mcap import _native
from hebbian_mcap._native import PictureCodingSnapshot as PictureCodingSnapshot
from hebbian_mcap._native import annex_b_nal_offsets_and_types as annex_b_nal_offsets_and_types

_ANNEX_B_START_CODE = b"\x00\x00\x01"


@dataclass(frozen=True)
class AccessUnit:
    """An Annex B unit with IDR and combined SPS/PPS presence flags."""

    data: bytes
    is_keyframe: bool
    has_parameter_sets: bool


def nal_header_offset(stream: bytes, nal_start_offset: int) -> int:
    if stream.startswith(b"\x00\x00\x00\x01", nal_start_offset):
        return nal_start_offset + 4
    if stream.startswith(_ANNEX_B_START_CODE, nal_start_offset):
        return nal_start_offset + 3
    raise ValueError(f"invalid Annex B start code at byte {nal_start_offset}")


def count_h264_pictures(stream: bytes) -> int:
    """Count coded pictures in one Annex B payload from validated slice headers."""
    return _native.count_h264_pictures(stream)


@dataclass(frozen=True)
class PictureCodingScan:
    """Count a picture as B if any slice is B. Reorder depth is the longest B run."""

    picture_count: int
    b_picture_count: int
    reorder_depth: int
    trailing_b_pictures: int


class PictureCodingScanner:
    """Accumulate complete Annex B access units without retaining their payloads."""

    def __init__(
        self,
        picture_count: int = 0,
        b_picture_count: int = 0,
        reorder_depth: int = 0,
        trailing_b_pictures: int = 0,
        *,
        _preceding_b_run: int | None = None,
    ) -> None:
        self._scanner = _native.NativePictureCodingScanner(
            picture_count, b_picture_count, reorder_depth, trailing_b_pictures, _preceding_b_run
        )

    def snapshot(self) -> PictureCodingSnapshot:
        """Save complete state, including the history needed by a continuation slice."""
        return self._scanner.snapshot()

    @classmethod
    def from_snapshot(cls, snapshot: PictureCodingSnapshot) -> Self:
        scanner = cls.__new__(cls)
        scanner._scanner = _native.NativePictureCodingScanner.from_snapshot(snapshot)
        return scanner

    def __copy__(self) -> Self:
        return self.from_snapshot(self.snapshot())

    @property
    def picture_count(self) -> int:
        return self.result().picture_count

    @property
    def b_picture_count(self) -> int:
        return self.result().b_picture_count

    @property
    def reorder_depth(self) -> int:
        return self.result().reorder_depth

    @property
    def trailing_b_pictures(self) -> int:
        return self.result().trailing_b_pictures

    def update(self, access_unit: bytes) -> None:
        self._scanner.update(access_unit)

    def result(self) -> PictureCodingScan:
        return PictureCodingScan(*self._scanner.result())


def scan_picture_coding_types(stream: bytes) -> PictureCodingScan:
    """Classify pictures from slice headers and measure runs of B-pictures."""
    scanner = PictureCodingScanner()
    scanner.update(stream)
    return scanner.result()


def ensure_access_unit_delimiter(access_unit: bytes) -> bytes:
    """Require one coded picture and prepend a missing AUD without re-encoding."""
    return inspect_and_delimit_access_unit(access_unit)[0]


def inspect_and_delimit_access_unit(access_unit: bytes) -> tuple[bytes, PictureCodingScan]:
    """Validate a single picture, report its coding, and prepend an AUD if needed."""
    picture = _native.inspect_access_unit(access_unit)
    return picture.data, PictureCodingScan(*picture.coding)


def split_annex_b_stream(stream: bytes) -> list[AccessUnit]:
    """Split at access-unit delimiters, keeping leading headers with the first unit."""
    return [AccessUnit(*unit) for unit in _native.split_annex_b_stream(stream)]
