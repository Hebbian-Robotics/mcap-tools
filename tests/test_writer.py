"""Grouped output must be readable through both physical records and MCAP indexes."""

from __future__ import annotations

from collections import Counter
from io import BytesIO
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from hebbian_mcap import (
    DEFAULT_CHUNK_SIZE_BYTES,
    NO_SCHEMA_ID,
    ChannelId,
    GroupedMcapWriter,
    SchemaId,
)
from mcap.reader import make_reader
from mcap.records import Attachment, Chunk, Message, Metadata
from mcap.stream_reader import StreamReader, breakup_chunk

if TYPE_CHECKING:
    from collections.abc import Iterator

    from _typeshed import ReadableBuffer

CAMERA_GROUP = "cameras"
STATE_GROUP = "state"


def _assert_grouped_chunks(path: Path, group_by_channel: dict[int, str], compression: str) -> None:
    counts: Counter[str] = Counter()
    previous_end: dict[str, int] = {}
    with path.open("rb") as stream:
        for chunk in StreamReader(stream, emit_chunks=True).records:
            if not isinstance(chunk, Chunk):
                continue
            assert chunk.compression == compression
            if not compression:
                assert len(chunk.data) == chunk.uncompressed_size
            groups = {
                group_by_channel[record.channel_id]
                for record in breakup_chunk(chunk, validate_crc=True)
                if isinstance(record, Message)
            }
            if not groups:  # A chunk can contain just definitions.
                continue
            assert len(groups) == 1
            group = groups.pop()
            assert chunk.message_start_time >= previous_end.get(group, 0)
            previous_end[group] = chunk.message_end_time
            counts[group] += 1

    assert counts[CAMERA_GROUP] >= 2
    assert counts[STATE_GROUP] >= 2


@pytest.mark.parametrize(("compression", "wire_encoding"), [("zstd", "zstd"), ("none", "")])
def test_round_trip_two_groups(tmp_path: Path, compression: str, wire_encoding: str) -> None:
    path = tmp_path / "episode.mcap"
    expected: list[tuple[str, int, int, bytes]] = []
    group_by_channel: dict[int, str] = {}
    with GroupedMcapWriter(path, chunk_size=4096, compression=compression) as writer:
        camera = writer.register_schema("camera_schema", "protobuf", b"\x01\x02\x03")
        state = writer.register_schema("state_schema", "jsonschema", b"{}")
        channels: dict[str, ChannelId] = {}
        for topic, encoding, schema, group in (
            ("/cam/left", "protobuf", camera, CAMERA_GROUP),
            ("/cam/right", "protobuf", camera, CAMERA_GROUP),
            ("/state/joint", "json", state, STATE_GROUP),
            ("/state/gripper", "json", state, STATE_GROUP),
        ):
            channels[topic] = writer.register_channel(topic, encoding, schema, group=group)
            group_by_channel[channels[topic]] = group

        # Larger, less frequent camera messages force the groups to flush at different times.
        for tick in range(24):
            for offset, (topic, channel) in enumerate(channels.items(), start=1):
                is_camera = group_by_channel[channel] == CAMERA_GROUP
                if is_camera and tick % 3:
                    continue
                timestamp = tick * 10 + offset
                payload = f"{topic}:{tick}".encode() + b"\x00\xff" * (512 if is_camera else 90)
                writer.write_message(channel, timestamp, payload)
                expected.append((topic, timestamp, timestamp, payload))

    with path.open("rb") as stream:
        reader = make_reader(stream, validate_crcs=True)
        summary = reader.get_summary()
        assert summary is not None
        assert {channel.topic for channel in summary.channels.values()} == set(channels)
        assert {schema.name for schema in summary.schemas.values()} == {
            "camera_schema",
            "state_schema",
        }
        assert [
            (channel.topic, message.log_time, message.publish_time, message.data)
            for _, channel, message in reader.iter_messages(log_time_order=True)
        ] == expected

        # A reader can fall back to a scan if the writer omitted the indexes.
        assert any(
            channels["/cam/left"] in chunk.message_index_offsets for chunk in summary.chunk_indexes
        )
        selected = [
            (channel.topic, message.log_time, message.data)
            for _, channel, message in reader.iter_messages(
                topics=["/cam/left"], starting_at=61, ending_before=151
            )
        ]
        assert selected
        assert selected == [
            (topic, timestamp, data)
            for topic, timestamp, _, data in expected
            if topic == "/cam/left" and timestamp in (61, 91, 121)
        ]
    _assert_grouped_chunks(path, group_by_channel, wire_encoding)


def _message_channels_by_chunk(stream: BytesIO) -> list[list[int]]:
    stream.seek(0)
    return [
        [record.channel_id for record in breakup_chunk(chunk) if isinstance(record, Message)]
        for chunk in StreamReader(stream, emit_chunks=True).records
        if isinstance(chunk, Chunk)
    ]


def test_finish_flushes_groups_in_registration_order() -> None:
    stream = BytesIO()
    with GroupedMcapWriter(stream) as writer:
        first = writer.register_channel("/first", "json", NO_SCHEMA_ID, group="first")
        second = writer.register_channel("/second", "json", NO_SCHEMA_ID, group="second")
        writer.write_message(second, 0, b"second")
        writer.write_message(first, 0, b"first")

    assert _message_channels_by_chunk(stream) == [[first], [second]]


def test_identical_channels_can_belong_to_distinct_groups() -> None:
    stream = BytesIO()
    metadata = {"same": "channel"}
    with GroupedMcapWriter(stream) as writer:
        first = writer.register_channel(
            "/same", "json", NO_SCHEMA_ID, group="first", metadata=metadata
        )
        second = writer.register_channel(
            "/same", "json", NO_SCHEMA_ID, group="second", metadata=metadata
        )
        writer.write_message(first, 0, b"first")
        writer.write_message(second, 0, b"second")

    assert first != second
    assert _message_channels_by_chunk(stream) == [[first], [second]]
    stream.seek(0)
    reader = make_reader(stream, validate_crcs=True)
    summary = reader.get_summary()
    assert summary is not None
    assert len(summary.channels) == 2
    assert [(message.channel_id, message.data) for _, _, message in reader.iter_messages()] == [
        (first, b"first"),
        (second, b"second"),
    ]


def test_metadata_and_attachment_round_trip(tmp_path: Path) -> None:
    mcap_path = tmp_path / "episode.mcap"
    episode_metadata = {"operator": "op-7", "success": "true"}
    attachment_data = b'{"camera_matrix": [1, 0, 0]}'

    with GroupedMcapWriter(mcap_path) as writer:
        schema_id = writer.register_schema("state_schema", "jsonschema", b"{}")
        channel_id = writer.register_channel("/state/joint", "json", schema_id, group=STATE_GROUP)
        writer.write_message(channel_id, 10, b"\x01")
        writer.add_metadata("episode/v1", episode_metadata)
        writer.write_message(channel_id, 20, b"\x02")
        writer.add_attachment(
            "calibration.json",
            "application/json",
            attachment_data,
            log_time=5,
            create_time=3,
        )

    with mcap_path.open("rb") as stream:
        reader = make_reader(stream, validate_crcs=True)
        metadata_records = list(reader.iter_metadata())
        attachments = list(reader.iter_attachments())
        summary = reader.get_summary()

    # Indexed reads hide whether each record flushed the messages preceding it.
    with mcap_path.open("rb") as stream:
        assert [
            type(record)
            for record in StreamReader(stream, validate_crcs=True).records
            if isinstance(record, Message | Metadata | Attachment)
        ] == [Message, Metadata, Message, Attachment]

    assert metadata_records == [Metadata("episode/v1", episode_metadata)]
    assert attachments == [
        Attachment(
            create_time=3,
            log_time=5,
            name="calibration.json",
            media_type="application/json",
            data=attachment_data,
        )
    ]

    assert summary is not None
    assert summary.statistics is not None
    assert summary.statistics.metadata_count == 1
    assert summary.statistics.attachment_count == 1
    assert len(summary.metadata_indexes) == 1
    assert len(summary.attachment_indexes) == 1
    assert summary.attachment_indexes[0].data_size == len(attachment_data)


def test_zero_message_file_is_readable() -> None:
    stream = BytesIO()
    with GroupedMcapWriter(stream) as writer:
        schema_id = writer.register_schema("state_schema", "jsonschema", b"{}")
        writer.register_channel("/state/joint", "json", schema_id, group=STATE_GROUP)

    stream.seek(0)
    reader = make_reader(stream, validate_crcs=True)
    summary = reader.get_summary()
    assert summary is not None
    assert all(not index.message_index_offsets for index in summary.chunk_indexes)
    assert summary.statistics is not None
    assert summary.statistics.message_count == 0
    assert summary.statistics.chunk_count == len(summary.chunk_indexes)
    assert summary.statistics.schema_count == 1
    assert summary.statistics.channel_count == 1
    assert list(reader.iter_messages()) == []


def test_log_time_zero_and_explicit_publish_time_and_sequence() -> None:
    stream = BytesIO()
    with GroupedMcapWriter(stream) as writer:
        channel_id = writer.register_channel(
            "/state/joint", "json", NO_SCHEMA_ID, group=STATE_GROUP
        )
        writer.write_message(channel_id, 0, b"first", publish_time=7, sequence=42)
        writer.write_message(channel_id, 10, b"second")

    stream.seek(0)
    reader = make_reader(stream, validate_crcs=True)
    messages = [message for _, _, message in reader.iter_messages(log_time_order=True)]
    assert [(m.log_time, m.publish_time, m.sequence, m.data) for m in messages] == [
        (0, 7, 42, b"first"),
        (10, 10, 0, b"second"),
    ]
    summary = reader.get_summary()
    assert summary is not None
    assert summary.statistics is not None
    assert summary.statistics.message_start_time == 0
    assert summary.statistics.message_end_time == 10


def test_custom_library_identifier_is_recorded_in_the_header() -> None:
    stream = BytesIO()
    with GroupedMcapWriter(stream, library="example-recorder/2.0"):
        pass

    stream.seek(0)
    assert make_reader(stream).get_header().library == "example-recorder/2.0"


def test_write_to_unknown_channel_id_raises() -> None:
    with (
        GroupedMcapWriter(BytesIO()) as writer,
        pytest.raises(ValueError, match="unknown channel id 999"),
    ):
        writer.write_message(ChannelId(999), 0, b"")


def test_register_channel_with_unknown_schema_id_raises() -> None:
    with GroupedMcapWriter(BytesIO()) as writer:
        with pytest.raises(ValueError, match="unknown schema id 42"):
            writer.register_channel("/topic", "json", SchemaId(42), group=STATE_GROUP)
        # schema_id 0 is the MCAP spec's "no schema" sentinel and must be accepted.
        writer.register_channel("/schemaless", "json", NO_SCHEMA_ID, group=STATE_GROUP)


@pytest.mark.parametrize(
    ("chunk_size", "default_chunk_size", "error_pattern"),
    [
        (0, DEFAULT_CHUNK_SIZE_BYTES, "chunk_size must be >= 1"),
        ({STATE_GROUP: 0}, DEFAULT_CHUNK_SIZE_BYTES, "chunk size for group 'state' must be >= 1"),
        ({}, 0, "default_chunk_size must be >= 1"),
    ],
    ids=["chunk-size", "group-chunk-size", "mapping-fallback"],
)
def test_nonpositive_chunk_targets_are_rejected(
    chunk_size: int | dict[str, int], default_chunk_size: int, error_pattern: str
) -> None:
    with pytest.raises(ValueError, match=error_pattern):
        GroupedMcapWriter(BytesIO(), chunk_size=chunk_size, default_chunk_size=default_chunk_size)


def test_unknown_compression_is_rejected() -> None:
    with pytest.raises(ValueError, match="unknown compression"):
        GroupedMcapWriter(BytesIO(), compression="brotli")


def test_use_after_finish_raises() -> None:
    writer = GroupedMcapWriter(BytesIO())
    schema_id = writer.register_schema("state_schema", "jsonschema", b"{}")
    channel_id = writer.register_channel("/state/joint", "json", schema_id, group=STATE_GROUP)
    writer.finish()
    writer.finish()  # idempotent, so `with` blocks may also call finish() explicitly

    with pytest.raises(RuntimeError, match="finish"):
        writer.write_message(channel_id, 0, b"")
    with pytest.raises(RuntimeError, match="finish"):
        writer.register_schema("another", "jsonschema", b"{}")
    with pytest.raises(RuntimeError, match="finish"):
        writer.register_channel("/other", "json", schema_id, group=STATE_GROUP)
    with pytest.raises(RuntimeError, match="finish"):
        writer.add_metadata("episode/v1", {})
    with pytest.raises(RuntimeError, match="finish"):
        writer.add_attachment("a.bin", "application/octet-stream", b"")


def test_aborted_writer_cannot_be_finished_or_reused() -> None:
    writer = GroupedMcapWriter(BytesIO())
    writer.abort()
    writer.abort()  # Cleanup remains idempotent.

    with pytest.raises(RuntimeError, match="writer is aborted"):
        writer.finish()
    with pytest.raises(RuntimeError, match="writer is aborted"):
        writer.add_metadata("episode/v1", {})


def test_failed_finish_cannot_later_appear_successful() -> None:
    stream = BytesIO()
    writer = GroupedMcapWriter(stream)
    channel_id = writer.register_channel("/state/joint", "json", NO_SCHEMA_ID, group=STATE_GROUP)
    writer.write_message(channel_id, 0, b"{}")
    stream.close()

    with pytest.raises(ValueError, match="closed file"):
        writer.finish()
    with pytest.raises(RuntimeError, match="writer is failed"):
        writer.finish()


def test_failed_metadata_write_cannot_finalize_a_partial_record() -> None:
    class FailingStream(BytesIO):
        fail_next_write = False

        def write(self, data: ReadableBuffer, /) -> int:
            if self.fail_next_write:
                self.fail_next_write = False
                super().write(memoryview(data)[:1])
                raise OSError("stream stopped mid-record")
            return super().write(data)

    stream = FailingStream()
    writer = GroupedMcapWriter(stream)
    stream.fail_next_write = True
    with pytest.raises(OSError, match="stopped mid-record"):
        writer.add_metadata("capture", {"location": "test"})
    with pytest.raises(RuntimeError, match="writer is failed"):
        writer.finish()
    assert not stream.getvalue().endswith(b"MCAP0\r\n")


def test_failed_writer_leaves_the_next_batch_for_another_writer() -> None:
    stream = BytesIO()
    writer = GroupedMcapWriter(stream, chunk_size=1)
    channel = writer.register_channel("/state", "binary", NO_SCHEMA_ID, group=STATE_GROUP)
    stream.close()
    with pytest.raises(ValueError, match="closed file"):
        writer.write_message(channel, 0, b"first")

    pending = (channel, 1, b"next", 1, 0)
    messages = iter([pending])
    with pytest.raises(RuntimeError, match="writer is failed"):
        writer.write_merged(messages)
    assert next(messages, None) == pending


def test_each_group_splits_at_its_own_or_default_chunk_target() -> None:
    stream = BytesIO()
    targets = {CAMERA_GROUP: 128 * 1024, STATE_GROUP: 512 * 1024}
    # Including record headers, one, two and four writes exceed 128 KiB, 512 KiB and 1 MiB.
    payload = bytes(256 * 1024)
    with GroupedMcapWriter(stream, chunk_size=targets) as writer:
        channels = [
            writer.register_channel(
                f"/{group}", "binary", NO_SCHEMA_ID, group=group, metadata={"group": group}
            )
            for group in (*targets, "other")
        ]
        for timestamp in range(7):
            for channel in channels:
                writer.write_message(channel, timestamp, payload)

    stream.seek(0)
    summary = make_reader(stream).get_summary()
    assert summary is not None
    chunks_by_group: Counter[str] = Counter()
    for chunk in summary.chunk_indexes:
        if chunk.message_index_offsets:
            # Each group has one channel. Definitions-only chunks have no message indexes.
            (channel_id,) = chunk.message_index_offsets
            chunks_by_group[summary.channels[channel_id].metadata["group"]] += 1

    assert chunks_by_group == {CAMERA_GROUP: 7, STATE_GROUP: 4, "other": 2}


@pytest.mark.parametrize("previous_contents", [None, b"previous recording"])
def test_aborting_a_path_write_leaves_the_destination_as_it_was(
    tmp_path: Path, previous_contents: bytes | None
) -> None:
    path = tmp_path / "capture.mcap"
    if previous_contents is not None:
        path.write_bytes(previous_contents)

    with pytest.raises(RuntimeError, match="capture failed"):  # noqa: PT012, SIM117 -- Fail inside the writer context.
        with GroupedMcapWriter(path) as writer:
            channel = writer.register_channel("/state", "json", NO_SCHEMA_ID, group=STATE_GROUP)
            writer.write_message(channel, 0, b"{}")
            raise RuntimeError("capture failed")

    assert (path.read_bytes() if path.exists() else None) == previous_contents
    assert list(tmp_path.iterdir()) == ([] if previous_contents is None else [path])


def test_failed_publication_removes_the_temporary_file(tmp_path: Path) -> None:
    # A file cannot replace a directory, so only the final rename fails.
    destination = tmp_path / "capture.mcap"
    destination.mkdir()
    writer = GroupedMcapWriter(destination)

    with pytest.raises(OSError, match="capture"):
        writer.finish()
    with pytest.raises(RuntimeError, match="writer is failed"):
        writer.finish()

    assert list(tmp_path.iterdir()) == [destination]
    assert list(destination.iterdir()) == []


def test_relative_output_path_stays_in_the_original_directory(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    original_directory = tmp_path / "capture"
    other_directory = tmp_path / "other"
    original_directory.mkdir()
    other_directory.mkdir()
    monkeypatch.chdir(original_directory)
    with GroupedMcapWriter("recording.mcap") as writer:
        channel = writer.register_channel("/state", "json", NO_SCHEMA_ID, group=STATE_GROUP)
        writer.write_message(channel, 0, b'{"position": 1}')
        monkeypatch.chdir(other_directory)

    with (original_directory / "recording.mcap").open("rb") as stream:
        assert [message.data for _, _, message in make_reader(stream).iter_messages()] == [
            b'{"position": 1}'
        ]
    assert not (other_directory / "recording.mcap").exists()


def test_merge_preserves_payloads_sequences_and_stable_topic_order(tmp_path: Path) -> None:
    output = tmp_path / "combined.mcap"
    with GroupedMcapWriter(output) as writer:
        later = writer.register_channel("/z", "binary", NO_SCHEMA_ID, group=STATE_GROUP)
        earlier = writer.register_channel("/a", "binary", NO_SCHEMA_ID, group=STATE_GROUP)
        writer.write_merged(
            iter(
                [
                    (later, 8, b"end", 7, 12),
                    (later, 5, b"last", 4, 4),
                    (earlier, 5, b"first", 3, 9),
                    (earlier, 5, b"second", 4, 1),
                ]
            )
        )
    with output.open("rb") as stream:
        assert [
            (channel.topic, message.log_time, message.data, message.publish_time, message.sequence)
            for _, channel, message in make_reader(stream).iter_messages(log_time_order=False)
        ] == [
            ("/a", 5, b"first", 3, 9),
            ("/a", 5, b"second", 4, 1),
            ("/z", 5, b"last", 4, 4),
            ("/z", 8, b"end", 7, 12),
        ]


def test_merge_iterator_cannot_publish_an_incomplete_batch(tmp_path: Path) -> None:
    output = tmp_path / "combined.mcap"
    with GroupedMcapWriter(output) as writer:
        channel = writer.register_channel("/state", "binary", NO_SCHEMA_ID, group=STATE_GROUP)

        def messages() -> Iterator[tuple[ChannelId, int, bytes, int, int]]:
            yield channel, 1, b"first", 1, 0
            with pytest.raises(RuntimeError, match="busy"):
                writer.finish()
            yield channel, 2, b"second", 2, 1

        writer.write_merged(messages())
        assert not output.exists()
    with output.open("rb") as stream:
        assert [
            message.data
            for _, _, message in make_reader(stream, validate_crcs=True).iter_messages()
        ] == [b"first", b"second"]


def test_replacement_is_visible_only_after_successful_finish(tmp_path: Path) -> None:
    path = tmp_path / "capture.mcap"
    path.write_bytes(b"previous capture")
    writer = GroupedMcapWriter(path, chunk_size=1)
    channel = writer.register_channel("/state", "binary", NO_SCHEMA_ID, group=STATE_GROUP)
    writer.write_message(channel, 0, b"replacement")
    assert path.read_bytes() == b"previous capture"
    writer.finish()
    with path.open("rb") as stream:
        assert [
            message.data
            for _, _, message in make_reader(stream, validate_crcs=True).iter_messages()
        ] == [b"replacement"]
    assert list(tmp_path.iterdir()) == [path]


def test_dropping_unfinished_writer_discards_staging_file(tmp_path: Path) -> None:
    path = tmp_path / "capture.mcap"
    writer = GroupedMcapWriter(path)
    writer.add_metadata("test", {"source": "capture"})
    del writer
    assert not list(tmp_path.iterdir())


def test_stream_callback_cannot_abort_its_own_finalization() -> None:
    class ReentrantStream(BytesIO):
        abort_on_flush: GroupedMcapWriter | None = None

        def flush(self) -> None:
            if self.abort_on_flush is not None:
                writer, self.abort_on_flush = self.abort_on_flush, None
                with pytest.raises(RuntimeError, match="writer is finalizing"):
                    writer.abort()
            super().flush()

    stream = ReentrantStream()
    with GroupedMcapWriter(stream) as writer:
        writer.add_metadata("capture", {"source": "test"})
        stream.abort_on_flush = writer
    assert stream.abort_on_flush is None
    stream.seek(0)
    assert list(make_reader(stream, validate_crcs=True).iter_metadata()) == [
        Metadata("capture", {"source": "test"})
    ]
