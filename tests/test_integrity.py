"""Verify indexed message streams written by an independent MCAP writer."""

from pathlib import Path
from struct import pack_into

import pytest
from hebbian_mcap import open_batches, verify_integrity
from mcap.reader import make_reader
from mcap.records import ChunkIndex
from mcap.writer import CompressionType, Writer


def _write_chunks(path: Path, compression: CompressionType, *, crcs: bool = True) -> ChunkIndex:
    with path.open("wb") as stream:
        writer = Writer(stream, compression=compression, chunk_size=1, enable_crcs=crcs)
        writer.start()
        schema = writer.register_schema("State", "jsonschema", b"{}")
        state = writer.register_channel("/state", "json", schema)
        camera = writer.register_channel("/camera", "bytes", 0)
        writer.add_message(state, 2, b"{}", 2)
        writer.add_message(camera, 1, b"frame", 1)
        writer.finish()
    with path.open("rb") as stream:
        summary = make_reader(stream).get_summary()
        assert summary is not None
        assert len(summary.chunk_indexes) == 2
        return summary.chunk_indexes[-1]


@pytest.mark.parametrize("compression", list(CompressionType))
def test_checks_the_original_crc_even_on_the_last_channel(
    tmp_path: Path, compression: CompressionType
) -> None:
    path = tmp_path / "indexed.mcap"
    last = _write_chunks(path, compression)
    verify_integrity(path)

    contents = bytearray(path.read_bytes())
    # The record prefix, start time, end time and uncompressed size precede the CRC.
    contents[last.chunk_start_offset + 9 + 3 * 8] ^= 1
    path.write_bytes(contents)
    with pytest.raises(ValueError, match="CRC"):
        verify_integrity(path)


def test_bad_zstd_is_invalid_even_without_a_chunk_crc(tmp_path: Path) -> None:
    path = tmp_path / "compressed.mcap"
    last = _write_chunks(path, CompressionType.ZSTD, crcs=False)
    verify_integrity(path)
    contents = bytearray(path.read_bytes())
    contents[last.chunk_start_offset + last.chunk_length - last.compressed_size] ^= 1
    path.write_bytes(contents)
    with pytest.raises(ValueError, match="zstd"):
        verify_integrity(path)


def test_a_valid_crc_does_not_hide_an_unknown_message_channel(tmp_path: Path) -> None:
    path = tmp_path / "unknown.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream)
        writer.start()
        writer.add_message(42, 1, b"missing channel", 1)
        writer.finish()
    with pytest.raises(ValueError, match="unknown channel 42"):
        verify_integrity(path)


@pytest.mark.parametrize("definition", [b"State", b"/camera"], ids=["schema", "channel"])
def test_checked_reads_parse_definitions_in_selected_chunks(
    tmp_path: Path, definition: bytes
) -> None:
    path = tmp_path / "malformed-definition.mcap"
    _write_chunks(path, CompressionType.NONE, crcs=False)
    # Corrupt UTF-8 in the first chunk, leaving its summary copy intact.
    contents = path.read_bytes()
    path.write_bytes(contents.replace(definition, b"\xff" + definition[1:], 1))

    camera = open_batches(path, topics=["/camera"], validate_crcs=True)
    assert camera is not None
    assert [payloads for *_, payloads in camera] == [[b"frame"]]
    unchecked = open_batches(path, topics=["/state"])
    assert unchecked is not None
    assert not unchecked.validates_definitions
    assert [payloads for *_, payloads in unchecked] == [[b"{}"]]

    state = open_batches(path, topics=["/state"], validate_crcs=True)
    assert state is not None
    assert state.validates_definitions
    with pytest.raises(ValueError, match="parse"):
        next(state)
    with pytest.raises(ValueError, match="parse"):
        verify_integrity(path)


def test_malformed_record_in_a_chunk_without_crc_is_still_rejected(tmp_path: Path) -> None:
    path = tmp_path / "truncated.mcap"
    last = _write_chunks(path, CompressionType.NONE, crcs=False)
    contents = bytearray(path.read_bytes())
    # Only the message length is damaged. Its payload now extends beyond the chunk.
    message_start = last.chunk_start_offset + last.chunk_length - last.compressed_size
    pack_into("<Q", contents, message_start + 1, last.uncompressed_size)
    path.write_bytes(contents)
    with pytest.raises(ValueError, match="truncated record"):
        verify_integrity(path)


def test_unindexed_messages_require_a_sequential_reader(tmp_path: Path) -> None:
    path = tmp_path / "unindexed.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream, use_chunking=False, enable_data_crcs=True)
        writer.start()
        channel = writer.register_channel("/state", "json", 0)
        writer.add_message(channel, 1, b"{}", 1)
        writer.finish()
    with pytest.raises(NotImplementedError, match="indexed"):
        verify_integrity(path)


def test_missing_recording_is_a_filesystem_failure(tmp_path: Path) -> None:
    with pytest.raises(FileNotFoundError):
        verify_integrity(tmp_path / "missing.mcap")
