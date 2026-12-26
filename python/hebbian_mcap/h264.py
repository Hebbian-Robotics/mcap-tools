"""H.264 Annex B inspection and lossless access-unit delimiter repair."""

from dataclasses import dataclass
from typing import Self

from hebbian_mcap import _native
from hebbian_mcap._native import annex_b_nal_offsets_and_types as annex_b_nal_offsets_and_types

_ANNEX_B_START_CODE = b"\x00\x00\x01"


@dataclass(frozen=True)
class AccessUnit:
    """One decodable H.264 access unit (one video frame), Annex B format."""

    data: bytes
    is_keyframe: bool  # contains an IDR NAL (type 5)
    has_parameter_sets: bool  # contains SPS (type 7) and PPS (type 8) NALs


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
    """Picture coding-type evidence parsed from one Annex B payload's slice headers.

    A picture is B when any of its slices declares ``slice_type`` B (codes 1
    and 6, H.264 spec Table 7-6; 0/5 are P and 2/7 are I). Pictures group on
    ``first_mb_in_slice == 0``, exactly as :func:`count_h264_pictures` groups
    them.
    """

    picture_count: int
    b_picture_count: int
    # A B picture cannot be presented before the next non-B picture arrives,
    # so a run of D consecutive B pictures needs D frames of decoder reorder
    # buffering: the longest such run is the reorder depth this stream needs.
    reorder_depth: int
    # The B pictures after the last non-B picture. With no anchor behind them,
    # a ``-c:v copy`` MP4 remux drops exactly this tail at end of stream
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
        preceding = (
            max(0, trailing_b_pictures - 1) if _preceding_b_run is None else _preceding_b_run
        )
        self._scanner = _native.NativePictureCodingScanner(
            picture_count, b_picture_count, reorder_depth, trailing_b_pictures, preceding
        )

    def __copy__(self) -> Self:
        from copy import copy

        clone = type(self).__new__(type(self))
        clone._scanner = copy(self._scanner)
        return clone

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
    """Prepend an H.264 AUD when one access unit has none.

    The caller owns the access-unit boundary (for example, one
    ``foxglove.CompressedVideo`` message is one frame). This function does not
    re-encode: every existing byte is retained after the six-byte delimiter.
    Slice headers prove the message contains exactly one picture, including
    when that picture uses multiple slices. A payload without coded slice data
    or with several pictures is rejected instead of being made to look valid.

    """
    return inspect_and_delimit_access_unit(access_unit)[0]


def inspect_and_delimit_access_unit(access_unit: bytes) -> tuple[bytes, PictureCodingScan]:
    """Validate a single picture, report its coding, and prepend an AUD if needed."""
    picture = _native.inspect_access_unit(access_unit)
    return picture.data, PictureCodingScan(*picture.coding)


def split_annex_b_stream(stream: bytes) -> list[AccessUnit]:
    """Split a raw Annex B H.264 byte stream into access units.

    Requires the stream to contain access-unit delimiter NALs (type 9), as
    produced by ``aud=1``; splits on them. Each unit's ``is_keyframe`` /
    ``has_parameter_sets`` are derived from the NAL types present (5 = IDR,
    7 = SPS, 8 = PPS). NAL types are read from the byte after each start code
    (``00 00 01`` / ``00 00 00 01``); emulation-prevention bytes cannot
    produce false start codes mid-NAL for the type scan.
    """
    return [AccessUnit(*unit) for unit in _native.split_annex_b_stream(stream)]
