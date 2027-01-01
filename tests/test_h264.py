from collections.abc import Callable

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


@pytest.mark.parametrize(
    ("inspect_slice", "payload", "reason"),
    [
        (scan_picture_coding_types, b"\x00", "no complete first_mb_in_slice"),
        (scan_picture_coding_types, b"\x04", "truncates its first_mb_in_slice"),
        (
            scan_picture_coding_types,
            _slice_header_rbsp(2**33 - 1, 2),
            "exceeds the slice-header limit",
        ),
        (ensure_access_unit_delimiter, b"\x80", "no complete slice_type"),
        (count_h264_pictures, _slice_header_rbsp(0, 10), "invalid H.264 slice_type"),
    ],
)
def test_malformed_slice_header_is_rejected(
    inspect_slice: Callable[[bytes], object], payload: bytes, reason: str
) -> None:
    with pytest.raises(ValueError, match=reason):
        inspect_slice(_ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + payload)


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


_DELIMITER = _ANNEX_B_4_BYTE_START_CODE + b"\x09\xf0"
_SEQUENCE_PARAMETERS = _ANNEX_B_4_BYTE_START_CODE + b"\x67sps"
_PARAMETER_SETS = _SEQUENCE_PARAMETERS + _ANNEX_B_4_BYTE_START_CODE + b"\x68pps"
_MULTI_SLICE_KEYFRAME = b"".join(
    _ANNEX_B_4_BYTE_START_CODE + _IDR_NAL_HEADER + _slice_header_rbsp(first_macroblock, 2)
    for first_macroblock in (0, 1)
)


def test_split_separates_pictures_and_reports_their_decoding_dependencies() -> None:
    units = [
        AccessUnit(
            data=_DELIMITER + _PARAMETER_SETS + _MULTI_SLICE_KEYFRAME,
            is_keyframe=True,
            has_parameter_sets=True,
        ),
        AccessUnit(
            data=_DELIMITER + b"\x00\x00\x01\x41" + _slice_header_rbsp(0, 0),
            is_keyframe=False,
            has_parameter_sets=False,
        ),
        AccessUnit(
            data=_DELIMITER + _SEQUENCE_PARAMETERS + _MULTI_SLICE_KEYFRAME,
            is_keyframe=True,
            has_parameter_sets=False,
        ),
    ]

    assert split_annex_b_stream(b"".join(unit.data for unit in units)) == units


def test_ensure_aud_repairs_a_multi_slice_keyframe_without_changing_its_bytes() -> None:
    keyframe = _PARAMETER_SETS + _MULTI_SLICE_KEYFRAME
    repaired = ensure_access_unit_delimiter(keyframe)
    assert repaired == _DELIMITER + keyframe
    assert ensure_access_unit_delimiter(repaired) == repaired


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
    with pytest.raises(ValueError, match="no VCL NAL"):
        ensure_access_unit_delimiter(_PARAMETER_SETS)


def test_escaped_b_continuation_extends_the_longest_run_before_a_shorter_tail() -> None:
    non_idr_nal = b"\x00\x00\x00\x01\x41"
    p_slice = _slice_header_rbsp(0, 0)
    b_slice = _slice_header_rbsp(0, 1)
    continuation = _slice_header_rbsp(2**23 - 1, 1)
    escaped_b_continuation = b"\x00\x00\x03" + continuation[2:]
    stream = b"".join(
        non_idr_nal + header
        for header in (p_slice, b_slice, p_slice, escaped_b_continuation, p_slice, b_slice)
    )

    assert scan_picture_coding_types(stream) == PictureCodingScan(
        picture_count=5, b_picture_count=3, reorder_depth=2, trailing_b_pictures=1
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

    prefix = b"\x00\x00\x01\x41"
    continuation = prefix + _slice_header_rbsp(1, 6)
    resumed = PictureCodingScanner(2, 1, 1, 0)
    resumed.update(continuation)
    assert resumed.result() == PictureCodingScan(2, 2, 2, 2)

    with pytest.raises(ValueError, match="snapshot"):
        PictureCodingScanner(3, 1, 1, 0)

    for history, expected_run in [((0, 1, 0), 2), ((1, 0, 0), 1)]:
        scanner = PictureCodingScanner()
        for slice_type in history:
            scanner.update(prefix + _slice_header_rbsp(0, slice_type))
        assert scanner.result() == PictureCodingScan(3, 1, 1, 0)
        snapshot = scanner.snapshot()
        branches = (
            copy.copy(scanner),
            copy.deepcopy(scanner),
            pickle.loads(pickle.dumps(scanner)),
        )
        scanner.update(prefix + _slice_header_rbsp(0, 0))
        for restored in (
            *branches,
            PictureCodingScanner.from_snapshot(snapshot),
            PictureCodingScanner.from_snapshot(pickle.loads(pickle.dumps(snapshot))),
        ):
            restored.update(continuation)
            assert restored.result() == PictureCodingScan(3, 2, expected_run, expected_run)
        assert scanner.result() == PictureCodingScan(4, 1, 1, 0)
