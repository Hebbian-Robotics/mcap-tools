"""Read ROS 2 JointState channels written with independent MCAP and CDR encoders."""

from pathlib import Path
from struct import pack

import pytest
from hebbian_mcap import (
    JOINT_STATE_SCHEMA,
    decode_joint_states,
    open_batches,
    read_joint_state_channel,
)
from mcap.data_stream import RecordBuilder
from mcap.reader import make_reader
from mcap.writer import Writer
from mcap_ros2.writer import serialize_dynamic

JOINT_STATE_TYPE = "sensor_msgs/msg/JointState"
encode_cdr = serialize_dynamic(JOINT_STATE_TYPE, JOINT_STATE_SCHEMA.decode())[JOINT_STATE_TYPE]


def test_window_keeps_payloads_timestamps_and_joint_arrays_in_log_time_order(
    tmp_path: Path,
) -> None:
    first = encode_cdr({"name": ["elbow", "wrist"], "position": [0.5, -1.0], "effort": [3.0, 4.0]})
    second = encode_cdr({"name": ["wrist"], "position": [2.0], "velocity": [-0.25]})
    third = encode_cdr({"name": ["elbow"], "position": [1.5]})
    excluded = encode_cdr({"name": ["other"], "position": [99.0]})
    start = 1_700_000_000_000_000_000
    recording = tmp_path / "joints.mcap"
    with recording.open("wb") as output:
        writer = Writer(output, chunk_size=1)
        writer.start(profile="ros2")
        schema = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", JOINT_STATE_SCHEMA)
        other = writer.register_channel("/joint_states", "cdr", schema)
        selected = writer.register_channel("/joint_states", "cdr", schema)
        writer.add_message(other, start, excluded, start)
        writer.add_message(selected, start - 1, excluded, start - 1)
        writer.add_message(selected, start + 1, second, start - 3)
        writer.add_message(selected, start + 1, third, start - 4)
        writer.add_message(selected, start, first, start - 2)
        writer.add_message(selected, start + 2, excluded, start)
        writer.finish()

    channel = read_joint_state_channel(recording, selected, start_ns=start, end_ns=start + 2)
    assert channel is not None
    assert len(channel) == 3
    assert channel.log_times == pack("=3Q", start, start + 1, start + 1)
    assert channel.publish_times == pack("=3Q", start - 2, start - 3, start - 4)
    assert channel.raw() == [first, second, third]

    batch = channel.decode()
    assert batch.position.offsets == pack("=4i", 0, 2, 3, 4)
    assert batch.position.values == pack("=4d", 0.5, -1.0, 2.0, 1.5)
    assert batch.velocity.offsets == pack("=4i", 0, 0, 1, 1)
    assert batch.velocity.values == pack("=d", -0.25)
    assert batch.effort.offsets == pack("=4i", 0, 2, 2, 2)
    assert batch.effort.values == pack("=2d", 3.0, 4.0)


def test_decode_joint_states_preserves_caller_order_and_empty_fields() -> None:
    shoulder = encode_cdr({"name": ["shoulder"], "position": [2.5]})
    elbow = encode_cdr({"name": ["elbow"], "position": [-0.5]})
    batch = decode_joint_states([shoulder, shoulder, elbow])
    assert batch.position.values == pack("=3d", 2.5, 2.5, -0.5)
    assert batch.velocity.offsets == pack("=4i", 0, 0, 0, 0)
    assert batch.velocity.values == b""


def test_nonstandard_schema_is_distinct_from_an_empty_or_unknown_channel(tmp_path: Path) -> None:
    recording = tmp_path / "schemas.mcap"
    custom_schema = JOINT_STATE_SCHEMA.replace(b"float64[] effort", b"float32[] effort")
    encode_custom = serialize_dynamic(JOINT_STATE_TYPE, custom_schema.decode())[JOINT_STATE_TYPE]
    with recording.open("wb") as output:
        writer = Writer(output)
        writer.start(profile="ros2")
        custom_type = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", custom_schema)
        custom = writer.register_channel("/custom", "cdr", custom_type)
        standard_type = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", JOINT_STATE_SCHEMA)
        standard = writer.register_channel("/standard", "cdr", standard_type)
        writer.add_message(custom, 10, encode_custom({"name": ["elbow"], "effort": [1.0]}), 9)
        writer.add_message(standard, 10, encode_cdr({"name": ["elbow"], "position": [1.0]}), 9)
        writer.finish()

    assert read_joint_state_channel(recording, custom) is None
    empty = read_joint_state_channel(recording, standard, start_ns=11)
    assert empty is not None
    assert len(empty) == 0
    assert empty.decode().position.offsets == pack("=i", 0)
    with pytest.raises(ValueError, match="unknown channel"):
        read_joint_state_channel(recording, 999)


def test_malformed_cdr_is_still_available_for_raw_reads(tmp_path: Path) -> None:
    recording = tmp_path / "truncated.mcap"
    valid = encode_cdr({"name": ["elbow"], "position": [1.0]})
    truncated = valid[:-1]
    with recording.open("wb") as output:
        writer = Writer(output)
        writer.start(profile="ros2")
        schema = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", JOINT_STATE_SCHEMA)
        selected = writer.register_channel("/joint_states", "cdr", schema)
        writer.add_message(selected, 9, valid, 8)
        writer.add_message(selected, 10, truncated, 9)
        writer.finish()

    channel = read_joint_state_channel(str(recording), selected)
    assert channel is not None
    with pytest.raises(ValueError, match=r"message 1: .*CDR"):
        channel.decode()
    assert channel.raw() == [valid, truncated]


def test_joint_state_reader_honors_chunk_limit_before_decoding(tmp_path: Path) -> None:
    recording = tmp_path / "large-chunk.mcap"
    payload = encode_cdr({"name": ["elbow"], "position": [0.5]})
    with recording.open("wb") as output:
        writer = Writer(output)
        writer.start(profile="ros2")
        schema = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", JOINT_STATE_SCHEMA)
        selected = writer.register_channel("/joints", "cdr", schema)
        for tick in range(100):
            writer.add_message(selected, tick, payload, tick)
        writer.finish()

    with pytest.raises(BufferError, match="chunk byte limit"):
        read_joint_state_channel(recording, selected, maximum_chunk_bytes=2048)
    channel = read_joint_state_channel(recording, selected, maximum_chunk_bytes=65536)
    assert channel is not None
    assert len(channel) == 100


def test_contradictory_channel_index_cannot_hide_selected_messages(tmp_path: Path) -> None:
    recording = tmp_path / "wrong-channel.mcap"
    payload = encode_cdr({"name": ["elbow"], "position": [0.5]})
    with recording.open("wb") as output:
        writer = Writer(output, chunk_size=1, enable_crcs=False)
        writer.start(profile="ros2")
        schema = writer.register_schema(JOINT_STATE_TYPE, "ros2msg", JOINT_STATE_SCHEMA)
        selected = writer.register_channel("/joint", "cdr", schema)
        other = writer.register_channel("/other", "cdr", schema)
        writer.add_message(selected, 1, payload, 1)
        writer.add_message(other, 2, encode_cdr({"name": ["wrist"]}), 2)
        writer.finish()

    with recording.open("rb") as stream:
        summary = make_reader(stream).get_summary()
        assert summary is not None
        chunk = summary.chunk_indexes[0]
    original = RecordBuilder()
    chunk.write(original)
    chunk.message_index_offsets[other] = chunk.message_index_offsets.pop(selected)
    damaged = RecordBuilder()
    chunk.write(damaged)
    content = recording.read_bytes()
    original_index = original.end()
    with recording.open("r+b") as output:
        output.seek(content.index(original_index))
        output.write(damaged.end())

    batches = open_batches(recording, topics=["/joint"], validate_crcs=True)
    assert batches is not None
    assert [rows for *_, rows in batches] == [[payload]]
    channel = read_joint_state_channel(recording, selected)
    assert channel is not None
    assert channel.raw() == [payload]
