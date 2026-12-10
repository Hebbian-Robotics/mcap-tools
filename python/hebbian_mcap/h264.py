"""H.264 Annex B inspection and lossless access-unit delimiter repair."""

from collections.abc import Iterator
from dataclasses import dataclass
from enum import StrEnum
from typing import NamedTuple

_ANNEX_B_START_CODE = b"\x00\x00\x01"

# NAL unit types (H.264 spec, table 7-1).
_NAL_TYPE_IDR_SLICE = 5
_NAL_TYPE_SPS = 7
_NAL_TYPE_PPS = 8
_NAL_TYPE_ACCESS_UNIT_DELIMITER = 9
# VCL NAL types (coded slice data); an access unit must be delimited before these.
_VCL_NAL_TYPES = frozenset({1, 2, 3, 4, 5})
# Types whose RBSP starts with a slice header. Data partitions B/C (3/4) are
# VCL data but carry no ``first_mb_in_slice`` of their own.
_SLICE_HEADER_NAL_TYPES = frozenset({1, 2, 5})
# Two Exp-Golomb fields of at most 65 bits each need at most 17 RBSP bytes.
# Even with an emulation-prevention byte after every pair, 32 EBSP bytes suffice.
_SLICE_HEADER_PREFIX_BYTES = 32
_MAX_EXP_GOLOMB_LEADING_ZEROS = 32
# Annex B AUD with primary_pic_type 7 (any I/P/B picture), followed by the
# required RBSP stop bit. x264 writes the narrower ``09 10`` for the streams
# encoders produce; repair deliberately uses the permissive value because it must
# not guess a source picture type. Both spellings are legal, and neither
# changes any slice data.
_ACCESS_UNIT_DELIMITER_NAL = b"\x00\x00\x00\x01\x09\xf0"


@dataclass(frozen=True)
class AccessUnit:
    """One decodable H.264 access unit (one video frame), Annex B format."""

    data: bytes
    is_keyframe: bool  # contains an IDR NAL (type 5)
    has_parameter_sets: bool  # contains SPS (type 7) and PPS (type 8) NALs


def annex_b_nal_offsets_and_types(stream: bytes) -> list[tuple[int, int]]:
    """Return ``(start offset, NAL type)`` pairs from an Annex B stream."""
    # Every (start_offset_including_start_code, nal_type) in stream order.
    # This naive byte scan is sound: inside a NAL payload the encoder inserts
    # an emulation-prevention byte (0x03) after any 00 00 pair that would
    # otherwise be followed by 00/01/02/03, so the sequence 00 00 01 can only
    # ever appear as a genuine start code.
    nal_offsets_and_types: list[tuple[int, int]] = []
    search_offset = 0
    while True:
        code_offset = stream.find(_ANNEX_B_START_CODE, search_offset)
        if code_offset == -1:
            break
        type_byte_offset = code_offset + len(_ANNEX_B_START_CODE)
        if type_byte_offset >= len(stream):
            break
        # A preceding zero byte makes this the 4-byte form 00 00 00 01; the
        # zero belongs to the start code and thus to this NAL's slice.
        has_four_byte_start_code = code_offset > 0 and stream[code_offset - 1] == 0
        nal_start_offset = code_offset - 1 if has_four_byte_start_code else code_offset
        nal_offsets_and_types.append((nal_start_offset, stream[type_byte_offset] & 0x1F))
        search_offset = type_byte_offset
    return nal_offsets_and_types


def nal_header_offset(stream: bytes, nal_start_offset: int) -> int:
    if stream.startswith(b"\x00\x00\x00\x01", nal_start_offset):
        return nal_start_offset + 4
    if stream.startswith(_ANNEX_B_START_CODE, nal_start_offset):
        return nal_start_offset + 3
    raise ValueError(f"invalid Annex B start code at byte {nal_start_offset}")


def _slice_header_rbsp(payload: memoryview) -> bytes:
    rbsp = bytearray()
    consecutive_zeros = 0
    for byte in payload[:_SLICE_HEADER_PREFIX_BYTES]:
        if consecutive_zeros >= 2 and byte == 0x03:
            consecutive_zeros = 0
            continue
        rbsp.append(byte)
        consecutive_zeros = consecutive_zeros + 1 if byte == 0 else 0
    return bytes(rbsp)


class _ExpGolombFailure(StrEnum):
    INCOMPLETE = "incomplete Exp-Golomb value"
    TOO_WIDE = "Exp-Golomb value exceeds the slice-header limit"


def _decode_unsigned_exp_golomb_at(
    rbsp: bytes, bit_offset: int
) -> tuple[int, int] | _ExpGolombFailure:
    """Read a value and its next bit offset, or describe where decoding stopped."""
    bit_count = len(rbsp) * 8
    leading_zero_bits = 0
    while True:
        if leading_zero_bits > _MAX_EXP_GOLOMB_LEADING_ZEROS:
            return _ExpGolombFailure.TOO_WIDE
        if bit_offset + leading_zero_bits >= bit_count:
            return _ExpGolombFailure.INCOMPLETE
        byte = rbsp[(bit_offset + leading_zero_bits) // 8]
        if (byte >> (7 - (bit_offset + leading_zero_bits) % 8)) & 1:
            break
        leading_zero_bits += 1
    suffix_start = bit_offset + leading_zero_bits + 1
    suffix_end = suffix_start + leading_zero_bits
    if suffix_end > bit_count:
        return _ExpGolombFailure.INCOMPLETE
    suffix = 0
    for bit_position in range(suffix_start, suffix_end):
        byte = rbsp[bit_position // 8]
        suffix = (suffix << 1) | ((byte >> (7 - bit_position % 8)) & 1)
    return (1 << leading_zero_bits) - 1 + suffix, suffix_end


class _SliceHeader(NamedTuple):
    first_mb_in_slice: int
    is_b_slice: bool


def _parse_slice_header(rbsp: bytes) -> _SliceHeader:
    first_field = _decode_unsigned_exp_golomb_at(rbsp, 0)
    if isinstance(first_field, _ExpGolombFailure):
        raise ValueError(f"invalid H.264 first_mb_in_slice: {first_field}")
    first_mb_in_slice, next_bit_offset = first_field
    slice_type_field = _decode_unsigned_exp_golomb_at(rbsp, next_bit_offset)
    if isinstance(slice_type_field, _ExpGolombFailure):
        raise ValueError(f"invalid H.264 slice_type: {slice_type_field}")
    slice_type, _ = slice_type_field
    if not 0 <= slice_type <= 9:
        raise ValueError(f"invalid H.264 slice_type: {slice_type}")
    return _SliceHeader(first_mb_in_slice, slice_type % 5 == 1)


def _iter_slice_headers(stream: bytes) -> Iterator[_SliceHeader]:
    stream_view = memoryview(stream)
    nal_offsets_and_types = annex_b_nal_offsets_and_types(stream)
    for nal_index, (nal_start_offset, nal_type) in enumerate(nal_offsets_and_types):
        if nal_type not in _SLICE_HEADER_NAL_TYPES:
            continue
        nal_end_offset = (
            nal_offsets_and_types[nal_index + 1][0]
            if nal_index + 1 < len(nal_offsets_and_types)
            else len(stream)
        )
        header_offset = nal_header_offset(stream, nal_start_offset)
        slice_payload = stream_view[header_offset + 1 : nal_end_offset]
        yield _parse_slice_header(_slice_header_rbsp(slice_payload))


def count_h264_pictures(stream: bytes) -> int:
    """Count coded pictures in one Annex B payload from validated slice headers."""
    return scan_picture_coding_types(stream).picture_count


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


@dataclass(frozen=True, slots=True)
class _CurrentPicture:
    preceding_b_run: int
    is_b_picture: bool


@dataclass(frozen=True, slots=True)
class _PictureScanState:
    scan: PictureCodingScan
    current_picture: _CurrentPicture | None = None

    def advance(self, header: _SliceHeader) -> "_PictureScanState":
        scan = self.scan
        if header.first_mb_in_slice == 0:
            current_picture = _CurrentPicture(scan.trailing_b_pictures, header.is_b_slice)
            picture_count = scan.picture_count + 1
            added_b_picture = header.is_b_slice
            trailing_b_pictures = scan.trailing_b_pictures + 1 if added_b_picture else 0
        else:
            current_picture = self.current_picture
            if current_picture is None:
                raise ValueError("H.264 continuation slice precedes the first picture")
            if current_picture.is_b_picture or not header.is_b_slice:
                return self
            picture_count = scan.picture_count
            added_b_picture = True
            trailing_b_pictures = current_picture.preceding_b_run + 1
            current_picture = _CurrentPicture(current_picture.preceding_b_run, True)
        return _PictureScanState(
            PictureCodingScan(
                picture_count=picture_count,
                b_picture_count=scan.b_picture_count + added_b_picture,
                reorder_depth=max(scan.reorder_depth, trailing_b_pictures),
                trailing_b_pictures=trailing_b_pictures,
            ),
            current_picture,
        )


def scan_picture_coding_types(stream: bytes) -> PictureCodingScan:
    """Classify pictures from slice headers and measure runs of B-pictures."""
    state = _PictureScanState(PictureCodingScan(0, 0, 0, 0))
    for header in _iter_slice_headers(stream):
        state = state.advance(header)
    return state.scan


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
    nal_types = {nal_type for _, nal_type in annex_b_nal_offsets_and_types(access_unit)}
    if not any(nal_type in _VCL_NAL_TYPES for nal_type in nal_types):
        raise ValueError("cannot insert an access-unit delimiter: no VCL NAL found")
    scan = scan_picture_coding_types(access_unit)
    if scan.picture_count != 1:
        raise ValueError(
            "cannot insert an access-unit delimiter: "
            f"message contains {scan.picture_count} pictures; exactly one is required"
        )
    if _NAL_TYPE_ACCESS_UNIT_DELIMITER in nal_types:
        return access_unit, scan
    return _ACCESS_UNIT_DELIMITER_NAL + access_unit, scan


def split_annex_b_stream(stream: bytes) -> list[AccessUnit]:
    """Split a raw Annex B H.264 byte stream into access units.

    Requires the stream to contain access-unit delimiter NALs (type 9), as
    produced by ``aud=1``; splits on them. Each unit's ``is_keyframe`` /
    ``has_parameter_sets`` are derived from the NAL types present (5 = IDR,
    7 = SPS, 8 = PPS). NAL types are read from the byte after each start code
    (``00 00 01`` / ``00 00 00 01``); emulation-prevention bytes cannot
    produce false start codes mid-NAL for the type scan.
    """
    nal_offsets_and_types = annex_b_nal_offsets_and_types(stream)

    aud_nal_indices = [
        nal_index
        for nal_index, (_, nal_type) in enumerate(nal_offsets_and_types)
        if nal_type == _NAL_TYPE_ACCESS_UNIT_DELIMITER
    ]
    if not aud_nal_indices:
        raise ValueError(
            "no access-unit delimiter (AUD, NAL type 9) found; splitting requires "
            "a stream encoded with aud=1"
        )
    first_aud_nal_index = aud_nal_indices[0]
    vcl_nal_precedes_first_aud = any(
        nal_type in _VCL_NAL_TYPES for _, nal_type in nal_offsets_and_types[:first_aud_nal_index]
    )
    if vcl_nal_precedes_first_aud:
        raise ValueError(
            "a VCL NAL precedes the first access-unit delimiter; splitting requires "
            "a stream encoded with aud=1"
        )

    # A new access unit begins at each AUD (the AUD stays part of its unit);
    # any leading non-VCL NALs attach to the first unit.
    unit_start_offsets = [nal_offsets_and_types[i][0] for i in aud_nal_indices]
    unit_start_offsets[0] = 0
    unit_end_offsets = [*unit_start_offsets[1:], len(stream)]

    access_units: list[AccessUnit] = []
    # Both the NAL list and the unit boundaries are ascending in offset, so a
    # single pointer walk classifies every unit in O(total NALs) -- a per-unit
    # rescan would be quadratic and takes minutes on hour-long streams.
    nal_walk_index = 0
    for unit_start, unit_end in zip(unit_start_offsets, unit_end_offsets, strict=True):
        nal_types_in_unit: set[int] = set()
        while (
            nal_walk_index < len(nal_offsets_and_types)
            and nal_offsets_and_types[nal_walk_index][0] < unit_end
        ):
            nal_types_in_unit.add(nal_offsets_and_types[nal_walk_index][1])
            nal_walk_index += 1
        access_units.append(
            AccessUnit(
                data=stream[unit_start:unit_end],
                is_keyframe=_NAL_TYPE_IDR_SLICE in nal_types_in_unit,
                has_parameter_sets=(
                    _NAL_TYPE_SPS in nal_types_in_unit and _NAL_TYPE_PPS in nal_types_in_unit
                ),
            )
        )
    return access_units
