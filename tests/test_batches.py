"""Streaming reads over chunks written by an independent MCAP writer."""

from pathlib import Path
from struct import pack

import pytest
from hebbian_mcap import open_batches, open_timestamp_index
from mcap.writer import CompressionType, IndexType, Writer


def test_overlapping_chunks_break_ties_in_file_order_and_flush_channels_independently(
    tmp_path: Path,
) -> None:
    path = tmp_path / "overlapping.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream)
        writer.start()
        first = writer.register_channel("/shared", "raw", 0)
        second = writer.register_channel("/shared", "raw", 0)
        writer.add_message(first, 10, b"first", 20)
        writer.flush()
        # The second chunk starts earlier but its tied row must come second.
        writer.add_message(first, 11, b"last", 23)
        writer.add_message(first, 10, b"later", 21)
        writer.add_message(second, 10, b"other", 22)
        writer.add_message(second, 2, b"start", 12)
        writer.finish()

    batches = open_batches(path, max_messages=2)
    assert batches is not None
    tied = (first, "/shared", pack("=2Q", 10, 10), pack("=2Q", 20, 21), [b"first", b"later"])
    assert list(batches) == [
        tied,
        (second, "/shared", pack("=2Q", 2, 10), pack("=2Q", 12, 22), [b"start", b"other"]),
        (first, "/shared", pack("=Q", 11), pack("=Q", 23), [b"last"]),
    ]

    selected = open_batches(
        path, channel_ids=[first, first, 999], topics=["/shared"], start_ns=10, end_ns=11
    )
    assert selected is not None
    assert list(selected) == [tied]
    empty = open_batches(path, channel_ids=[])
    assert empty is not None
    assert list(empty) == []
    no_topics = open_batches(path, topics=[])
    assert no_topics is not None
    assert list(no_topics) == []


def test_byte_limit_keeps_crossing_message_and_drains_partial_batches_in_arrival_order(
    tmp_path: Path,
) -> None:
    path = tmp_path / "bytes.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream, index_types=IndexType.CHUNK, compression=CompressionType.LZ4)
        writer.start()
        left = writer.register_channel("/left", "raw", 0)
        right = writer.register_channel("/right", "raw", 0)
        writer.add_message(left, 1, b"abc", 1)
        writer.add_message(right, 2, b"xy", 2)
        writer.add_message(left, 3, b"de", 3)
        writer.add_message(left, 4, b"oversized", 4)
        writer.add_message(left, 5, b"", 5)
        writer.finish()

    batches = open_batches(path, channel_ids=[left, right], max_bytes=4)
    assert batches is not None
    assert [(channel, payloads) for channel, _, _, _, payloads in batches] == [
        (left, [b"abc", b"de"]),
        (left, [b"oversized"]),
        (right, [b"xy"]),
        (left, [b""]),
    ]


@pytest.mark.parametrize(("chunked", "repeat_channels"), [(False, True), (True, False)])
def test_incomplete_index_declines_before_iteration(
    tmp_path: Path, chunked: bool, repeat_channels: bool
) -> None:
    path = tmp_path / "partial.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream, use_chunking=chunked, repeat_channels=repeat_channels)
        writer.start()
        channel = writer.register_channel("/state", "raw", 0)
        writer.add_message(channel, 1, b"state", 1)
        writer.finish()

    assert open_batches(path) is None
    assert open_timestamp_index(path) is None


def test_only_selected_overlapping_chunks_count_toward_the_limit(tmp_path: Path) -> None:
    path = tmp_path / "limited.mcap"
    with path.open("wb") as stream:
        writer = Writer(stream, chunk_size=1)
        writer.start()
        left = writer.register_channel("/left", "raw", 0)
        right = writer.register_channel("/right", "raw", 0)
        writer.add_message(left, 1, b"a" * 1500, 1)
        writer.add_message(right, 1, b"b" * 1500, 1)
        writer.add_message(left, 2, b"c" * 1500, 2)
        writer.finish()

    assert open_batches(path, maximum_chunk_bytes=2048) is None
    batches = open_batches(path, topics=["/left"], maximum_chunk_bytes=2048)
    assert batches is not None
    assert [payloads for _, _, _, _, payloads in batches] == [[b"a" * 1500, b"c" * 1500]]
    disjoint = open_batches(path, channel_ids=[right], topics=["/left"])
    assert disjoint is not None
    assert list(disjoint) == []


def test_crc_failure_preserves_the_earlier_batch_at_the_same_timestamp(tmp_path: Path) -> None:
    path = tmp_path / "damaged.mcap"
    with path.open("wb") as stream:
        writer = Writer(
            stream, compression=CompressionType.NONE, chunk_size=1, index_types=IndexType.CHUNK
        )
        writer.start()
        channel = writer.register_channel("/camera", "raw", 0)
        writer.add_message(channel, 1, b"frame1", 1)
        writer.add_message(channel, 1, b"frame2", 2)
        writer.finish()
    path.write_bytes(path.read_bytes().replace(b"frame2", b"broken"))

    absent = open_batches(path, channel_ids=[9999], validate_crcs=True)
    assert absent is not None
    assert list(absent) == []

    unchecked = open_batches(path)
    assert unchecked is not None
    assert next(unchecked)[4] == [b"frame1", b"broken"]
    checked = open_batches(path, max_messages=1, validate_crcs=True)
    assert checked is not None
    assert next(checked)[4] == [b"frame1"]
    with pytest.raises(ValueError, match="CRC"):
        next(checked)
    with pytest.raises(ValueError, match="cannot resume"):
        next(checked)
