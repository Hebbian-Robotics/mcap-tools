"""Timestamp indexes serve independent channels without decompressing payloads."""

from pathlib import Path
from struct import pack

import pytest
from hebbian_mcap import open_timestamp_index
from mcap.data_stream import RecordBuilder
from mcap.reader import make_reader
from mcap.writer import Writer


def test_timestamp_index_orders_each_channel_without_reading_chunks(tmp_path: Path) -> None:
    path = tmp_path / "overlapping.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream)
        writer.start()
        first = writer.register_channel("/shared", "raw", 0)
        second = writer.register_channel("/shared", "raw", 0)
        writer.add_message(first, 10, b"a", 1)
        writer.flush()
        writer.add_message(first, 11, b"b", 2)
        writer.add_message(first, 10, b"c", 3)
        writer.add_message(second, 8, b"d", 4)
        writer.add_message(second, 2, b"e", 5)
        writer.finish()
    with path.open("r+b") as stream:
        summary = make_reader(stream).get_summary()
        assert summary is not None
        chunk = summary.chunk_indexes[0]
        stream.seek(chunk.chunk_start_offset + chunk.chunk_length - chunk.compressed_size)
        stream.write(b"broken")

    index = open_timestamp_index(path)
    assert index is not None
    assert index.log_times(second) == pack("=2Q", 2, 8)
    assert index.log_times(first) == pack("=3Q", 10, 10, 11)
    assert index.log_times(999) is None


@pytest.mark.parametrize(
    ("relative_offset", "replacement"),
    [
        pytest.param(1, pack("<Q", 55), id="wrong-record-size"),
        pytest.param(11, pack("<I", 47), id="partial-pair"),
        pytest.param(15, pack("<Q", 15), id="wrong-minimum"),
        pytest.param(39, pack("<Q", 0), id="overlapping-messages"),
    ],
)
def test_bad_message_index_declines_the_entire_column(
    tmp_path: Path, relative_offset: int, replacement: bytes
) -> None:
    path = tmp_path / "bad-index.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream)
        writer.start()
        channel = writer.register_channel("/sensor", "raw", 0)
        writer.add_message(channel, 1, b"ok", 1)
        writer.flush()
        for timestamp in (10, 20, 30):
            writer.add_message(channel, timestamp, b"reading", timestamp)
        writer.finish()
    with path.open("r+b") as stream:
        summary = make_reader(stream).get_summary()
        assert summary is not None
        stream.seek(summary.chunk_indexes[-1].message_index_offsets[channel] + relative_offset)
        stream.write(replacement)
    index = open_timestamp_index(path)
    assert index is not None
    assert index.log_times(channel) is None


def test_two_channels_cannot_share_one_message_index(tmp_path: Path) -> None:
    path = tmp_path / "duplicate-offset.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream, enable_crcs=False)
        writer.start()
        first = writer.register_channel("/left", "raw", 0)
        second = writer.register_channel("/right", "raw", 0)
        writer.add_message(first, 10, b"left", 10)
        writer.add_message(second, 20, b"right", 20)
        writer.finish()
    with path.open("rb") as stream:
        summary = make_reader(stream).get_summary()
        assert summary is not None
        chunk = summary.chunk_indexes[0]
    original = RecordBuilder()
    chunk.write(original)
    chunk.message_index_offsets[second] = chunk.message_index_offsets[first]
    damaged = RecordBuilder()
    chunk.write(damaged)
    path.write_bytes(path.read_bytes().replace(original.end(), damaged.end(), 1))
    assert open_timestamp_index(path) is None
