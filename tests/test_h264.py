"""H.264 picture boundaries, coding types and delimiter repair contracts."""

import pytest
from hebbian_mcap.h264 import (
    AccessUnit,
    PictureCodingScan,
    PictureCodingScanner,
    count_h264_pictures,
    ensure_access_unit_delimiter,
    scan_picture_coding_types,
    split_annex_b_stream,
)

_ANNEX_B_4_BYTE_START_CODE = b"\x00\x00\x00\x01"
_IDR_NAL_HEADER = b"\x65"


def _slice_header_rbsp(first_mb_in_slice: int, slice_type_code: int) -> bytes:
    """Pack first_mb_in_slice and slice_type as consecutive Exp-Golomb values."""

    def exp_golomb_bits(value: int) -> str:
        return "0" * ((value + 1).bit_length() - 1) + bin(value + 1)[2:]

    bits = exp_golomb_bits(first_mb_in_slice) + exp_golomb_bits(slice_type_code) + "1"
    bits += "0" * (-len(bits) % 8)
    return bytes(int(bits[index : index + 8], 2) for index in range(0, len(bits), 8))


def test_scan_measures_reorder_depth_and_trailing_tail() -> None:
    non_idr_nal = b"\x00\x00\x00\x01\x41"
    stream = b"".join(
        non_idr_nal + _slice_header_rbsp(0, slice_type_code)
        for slice_type_code in (0, 1, 1, 0, 1)  # P, B, B, P, B in decode order
    )

    scan = scan_picture_coding_types(stream)

    assert scan == PictureCodingScan(
        picture_count=5, b_picture_count=3, reorder_depth=2, trailing_b_pictures=1
    )


@pytest.mark.parametrize(
    ("slice_payload", "invalid_field"),
    [
        pytest.param(b"\x00", "first_mb_in_slice", id="missing-stop-bit"),
        pytest.param(b"\x04", "first_mb_in_slice", id="truncated-suffix"),
        # A complete code with 33 leading zeros isolates the width limit from truncation.
        pytest.param(_slice_header_rbsp(2**33 - 1, 2), "first_mb_in_slice", id="overlong-prefix"),
        pytest.param(b"\x80", "slice_type", id="truncated-slice-type"),
        pytest.param(_slice_header_rbsp(0, 10), "slice_type", id="unknown-slice-type"),
    ],
)
def test_malformed_slice_cannot_be_counted_classified_or_delimited(
    slice_payload: bytes, invalid_field: str
) -> None:
    access_unit = _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + slice_payload
    for inspect in (
        count_h264_pictures,
        scan_picture_coding_types,
        ensure_access_unit_delimiter,
    ):
        with pytest.raises(ValueError, match=invalid_field):
            inspect(access_unit)


@pytest.mark.parametrize(
    ("stream", "error_pattern"),
    [
        pytest.param(b"garbage", "no access-unit delimiter", id="missing-delimiter"),
        pytest.param(
            _ANNEX_B_4_BYTE_START_CODE
            + _IDR_NAL_HEADER
            + _slice_header_rbsp(0, 2)
            + b"\x00\x00\x01\x09\xf0",
            "precedes the first access-unit delimiter",
            id="picture-before-delimiter",
        ),
    ],
)
def test_split_rejects_streams_without_an_initial_picture_boundary(
    stream: bytes, error_pattern: str
) -> None:
    with pytest.raises(ValueError, match=error_pattern):
        split_annex_b_stream(stream)


def test_split_separates_pictures_and_reports_their_decoding_dependencies() -> None:
    delimiter = b"\x00\x00\x00\x01\x09\xf0"
    sequence_parameters = b"\x00\x00\x00\x01\x67sps"
    keyframe = _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + _slice_header_rbsp(0, 2)
    units = [
        AccessUnit(
            data=delimiter + sequence_parameters + b"\x00\x00\x00\x01\x68pps" + keyframe,
            is_keyframe=True,
            has_parameter_sets=True,
        ),
        AccessUnit(
            data=delimiter + b"\x00\x00\x01\x41" + _slice_header_rbsp(0, 0),
            is_keyframe=False,
            has_parameter_sets=False,
        ),
        # Decoding needs both kinds of parameter set, so an SPS alone does not count.
        AccessUnit(
            data=delimiter + sequence_parameters + keyframe,
            is_keyframe=True,
            has_parameter_sets=False,
        ),
    ]

    assert split_annex_b_stream(b"".join(unit.data for unit in units)) == units


def test_ensure_aud_repairs_a_multi_slice_keyframe_without_changing_its_bytes() -> None:
    keyframe = b"".join(
        (
            b"\x00\x00\x00\x01\x67sps",
            b"\x00\x00\x00\x01\x68pps",
            _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + _slice_header_rbsp(0, 2),
            _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + _slice_header_rbsp(1, 2),
        )
    )

    repaired = ensure_access_unit_delimiter(keyframe)

    assert repaired[6:] == keyframe
    assert ensure_access_unit_delimiter(repaired) == repaired
    assert split_annex_b_stream(repaired) == [
        AccessUnit(data=repaired, is_keyframe=True, has_parameter_sets=True)
    ]


def test_ensure_aud_rejects_multiple_pictures_without_auds() -> None:
    two_pictures = b"".join(
        [
            _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + _slice_header_rbsp(0, 2),
            b"\x00\x00\x00\x01\x41" + _slice_header_rbsp(0, 0),
        ]
    )

    with pytest.raises(ValueError, match="message contains 2 pictures"):
        ensure_access_unit_delimiter(two_pictures)


def test_ensure_aud_rejects_payload_without_coded_slice_data() -> None:
    parameter_sets_only = b"".join(
        b"\x00\x00\x00\x01" + bytes([nal_type]) + b"payload" for nal_type in (0x67, 0x68)
    )
    with pytest.raises(ValueError, match="no VCL NAL"):
        ensure_access_unit_delimiter(parameter_sets_only)


def test_scan_counts_a_b_slice_with_emulation_prevention_as_part_of_its_picture() -> None:
    non_idr_nal = b"\x00\x00\x00\x01\x41"
    # A continuation slice with a large macroblock index has a 00 00 03
    # escape in its header. Only this slice classifies the picture as B.
    continuation = _slice_header_rbsp(2**23 - 1, 1)
    escaped_continuation = b"\x00\x00\x03" + continuation[2:]
    stream = b"".join(
        non_idr_nal + header
        for header in (
            _slice_header_rbsp(0, 1),
            _slice_header_rbsp(0, 0),
            escaped_continuation,
            _slice_header_rbsp(0, 0),
        )
    )

    assert scan_picture_coding_types(stream) == PictureCodingScan(
        picture_count=3, b_picture_count=2, reorder_depth=2, trailing_b_pictures=0
    )


def test_incremental_scan_preserves_reorder_depth_across_access_units() -> None:
    scanner = PictureCodingScanner()
    prefix = b"\x00\x00\x01\x41"
    scanner.update(prefix + _slice_header_rbsp(0, 1))
    first = scanner.result()
    scanner.update(prefix + _slice_header_rbsp(0, 0) + prefix + _slice_header_rbsp(1, 6))
    assert scanner.result() == PictureCodingScan(2, 2, 2, 2)
    scanner.update(prefix + _slice_header_rbsp(0, 0))
    assert scanner.result() == PictureCodingScan(3, 2, 2, 0)
    assert first == PictureCodingScan(1, 1, 1, 1)


def test_excerpt_can_count_picture_starts_without_classifying_an_orphan_slice() -> None:
    prefix = b"\x00\x00\x01\x41"
    excerpt = prefix + _slice_header_rbsp(3, 0) + prefix + _slice_header_rbsp(0, 2)
    assert count_h264_pictures(excerpt) == 1
    with pytest.raises(ValueError, match="before any picture starts"):
        scan_picture_coding_types(excerpt)


def test_scanner_snapshots_resume_independently_mid_picture() -> None:
    import copy
    import pickle

    scanner = PictureCodingScanner()
    prefix = b"\x00\x00\x01\x41"
    scanner.update(prefix + _slice_header_rbsp(0, 1) + prefix + _slice_header_rbsp(0, 0))
    for restored in (
        copy.copy(scanner),
        copy.deepcopy(scanner),
        pickle.loads(pickle.dumps(scanner)),
    ):
        restored.update(prefix + _slice_header_rbsp(1, 6))
        assert restored.result() == PictureCodingScan(2, 2, 2, 2)
        assert scanner.result() == PictureCodingScan(2, 1, 1, 0)
