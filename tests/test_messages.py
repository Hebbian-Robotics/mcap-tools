import pytest
from foxglove_schemas_protobuf.CompressedVideo_pb2 import CompressedVideo as FoxgloveVideo
from hebbian_mcap import (
    COMPRESSED_VIDEO_SCHEMA,
    COMPRESSED_VIDEO_SCHEMA_NAME,
    JOINT_STATE_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA,
    ROS2_COMPRESSED_VIDEO_SCHEMA_NAME,
    CompressedVideoCodec,
    encode_compressed_video,
    encode_joint_state,
)
from mcap.records import Schema
from mcap_protobuf.decoder import DecoderFactory as ProtobufDecoderFactory
from mcap_ros2.decoder import DecoderFactory as Ros2DecoderFactory
from mcap_ros2.writer import serialize_dynamic

encode_ros2_video = serialize_dynamic(
    ROS2_COMPRESSED_VIDEO_SCHEMA_NAME, ROS2_COMPRESSED_VIDEO_SCHEMA.decode()
)[ROS2_COMPRESSED_VIDEO_SCHEMA_NAME]


def _protobuf_codec() -> CompressedVideoCodec:
    return CompressedVideoCodec(
        "protobuf", "protobuf", COMPRESSED_VIDEO_SCHEMA_NAME, COMPRESSED_VIDEO_SCHEMA
    )


def _ros2_codec() -> CompressedVideoCodec:
    return CompressedVideoCodec(
        "cdr", "ros2msg", ROS2_COMPRESSED_VIDEO_SCHEMA_NAME, ROS2_COMPRESSED_VIDEO_SCHEMA
    )


def test_protobuf_video_interoperates_with_the_standard_codec() -> None:
    schema = Schema(1, COMPRESSED_VIDEO_SCHEMA, "protobuf", COMPRESSED_VIDEO_SCHEMA_NAME)
    decode = ProtobufDecoderFactory().decoder_for("protobuf", schema)
    assert decode is not None
    codec = _protobuf_codec()
    reference = type(decode(b""))(frame_id="left", data=b"packet", format="h264")
    assert codec.decode(reference.SerializeToString()).timestamp_nanoseconds is None
    reference.timestamp.seconds = 1_700_000_000
    reference.timestamp.nanos = 123_456_789

    video = codec.decode(reference.SerializeToString())
    assert video.timestamp_nanoseconds == 1_700_000_000_123_456_789
    assert (video.frame_id, video.data, video.format) == ("left", b"packet", "h264")

    encoded = encode_compressed_video(1_700_000_000_123_456_789, "left", b"packet", "h264")
    assert decode(encoded) == reference
    reference.data = b"replacement"
    assert decode(codec.replace_data(encoded, b"replacement")) == reference


def test_ros2_video_interoperates_with_the_standard_codec() -> None:
    schema = Schema(1, ROS2_COMPRESSED_VIDEO_SCHEMA, "ros2msg", ROS2_COMPRESSED_VIDEO_SCHEMA_NAME)
    decode = Ros2DecoderFactory().decoder_for("cdr", schema)
    assert decode is not None
    codec = _ros2_codec()
    reference = {
        "timestamp": {"sec": 3, "nanosec": 7},
        "frame_id": "left",
        "data": b"packet",
        "format": "h264",
    }
    video = codec.decode(encode_ros2_video(reference))
    assert video.timestamp_nanoseconds == 3_000_000_007
    assert (video.frame_id, video.data, video.format) == ("left", b"packet", "h264")

    encoded = encode_compressed_video(3_000_000_007, "left", b"packet", "h264", "cdr")
    for data, payload in ((encoded, b"packet"), (codec.replace_data(encoded, b"new"), b"new")):
        message = decode(data)
        assert (message.timestamp.sec, message.timestamp.nanosec) == (3, 7)
        assert (message.frame_id, bytes(message.data), message.format) == ("left", payload, "h264")


RECORDER_VIDEO_SCHEMA_NAME = "recorder_msgs/msg/StampedVideo"
RECORDER_VIDEO_SCHEMA = """\
# Recorder metadata
uint8 KIND_COLOR=1
string LABEL = "a#b"
int32 count 7 # default
string<=8[<=4] names
std_msgs/Header header
builtin_interfaces/Time timestamp
string frame_id
string recorder
uint8 kind
float64[] exposure_seconds
uint8[] data
float64 gain
string format
Region[<=2] regions
uint16[3] firmware_version
================================================================================
MSG: std_msgs/Header
builtin_interfaces/Time stamp
string frame_id
================================================================================
MSG: recorder_msgs/Region
string label
int64[2] corner
Empty marker
================================================================================
MSG: recorder_msgs/Empty
"""


def test_fields_added_by_a_recorder_survive_a_payload_replacement() -> None:
    recorded = {
        "count": 77,
        "names": ["abc", "1234"],
        "header": {"stamp": {"sec": 1, "nanosec": 2}, "frame_id": "rig"},
        "timestamp": {"sec": 3, "nanosec": 7},
        "frame_id": "left",
        "recorder": "source-recorder",
        "kind": 1,
        "exposure_seconds": [0.004, 0.008],
        "data": b"old",
        "gain": 1.5,
        "format": "h264",
        "regions": [
            {"label": "", "corner": [-4, 9], "marker": {}},
            {"label": "hand", "corner": [2**40, 0], "marker": {}},
        ],
        "firmware_version": [1, 20, 300],
    }
    encode = serialize_dynamic(RECORDER_VIDEO_SCHEMA_NAME, RECORDER_VIDEO_SCHEMA)[
        RECORDER_VIDEO_SCHEMA_NAME
    ]
    codec = CompressedVideoCodec(
        "cdr", "ros2msg", RECORDER_VIDEO_SCHEMA_NAME, RECORDER_VIDEO_SCHEMA.encode()
    )

    original = encode(recorded)
    video = codec.decode(original)
    assert video.timestamp_nanoseconds == 3_000_000_007
    assert (video.frame_id, video.data, video.format) == ("left", b"old", "h264")

    for replacement in (b"", b"1", b"12345", b"a much longer payload"):
        assert codec.replace_data(original, replacement) == encode(
            {**recorded, "data": replacement}
        )


@pytest.mark.parametrize(
    ("codec", "message", "error_pattern"),
    [
        (_ros2_codec(), b"\x00\x01\x00\x00\x03", "field extends past the end"),
        (_ros2_codec(), b"\x00\x07\x00\x00" + bytes(32), "unsupported encapsulation"),
        (_protobuf_codec(), b"\xff\xff\xff", "malformed protobuf"),
    ],
)
def test_undecodable_video_messages_are_rejected(
    codec: CompressedVideoCodec, message: bytes, error_pattern: str
) -> None:
    with pytest.raises(ValueError, match=error_pattern):
        codec.decode(message)
    with pytest.raises(ValueError, match=error_pattern):
        codec.replace_data(message, b"new")


def test_unsupported_video_encodings_are_rejected() -> None:
    with pytest.raises(ValueError, match="unsupported message encoding"):
        CompressedVideoCodec("json", "jsonschema", COMPRESSED_VIDEO_SCHEMA_NAME, b"{}")
    with pytest.raises(ValueError, match="needs a ros2msg schema"):
        CompressedVideoCodec(
            "cdr", "ros2idl", ROS2_COMPRESSED_VIDEO_SCHEMA_NAME, ROS2_COMPRESSED_VIDEO_SCHEMA
        )


@pytest.mark.parametrize(
    ("schema_data", "error_pattern"),
    [
        (b"uint8[] data\nstring format\nother_msgs/Missing value\n", "no definition"),
        (b"uint8[] data\nstring format\nVideo[] children\n", "contains itself"),
        (b"string format\n", "has no .* data"),
        (b"bool[] data\nstring format\n", "has no .* data"),
        (b"uint8[<=oops] data\nstring format\n", "malformed array bound"),
        (b"uint8[] data\nstring format\nstring data\n", "duplicate field"),
        (b"uint8[] data\nstring format\nwstring label\n", "wstring fields are not supported"),
    ],
)
def test_invalid_video_field_definitions_are_rejected(
    schema_data: bytes, error_pattern: str
) -> None:
    with pytest.raises(ValueError, match=error_pattern):
        CompressedVideoCodec("cdr", "ros2msg", "example_msgs/msg/Video", schema_data)


def test_cdr_replacement_updates_trailing_padding_for_the_new_payload_length() -> None:
    codec = CompressedVideoCodec("cdr", "ros2msg", "custom/Video", b"string format\nuint8[] data\n")
    original = bytes.fromhex("00010003 05000000 6832363400000000 01000000 78000000")
    expected = bytes.fromhex("00010002 05000000 6832363400000000 02000000 797a0000")
    assert codec.replace_data(original, b"yz") == expected


def test_cdr_video_rejects_an_unterminated_format() -> None:
    encoded = encode_ros2_video({"frame_id": "front", "data": b"frame", "format": "h264"})
    with pytest.raises(ValueError, match="invalid NUL terminator"):
        _ros2_codec().decode(encoded[:-1] + b"!")


def test_cdr_video_rejects_a_timestamp_outside_the_ros2_range() -> None:
    with pytest.raises(ValueError, match="CompressedVideo timestamp exceeds ROS 2 seconds range"):
        encode_compressed_video(2**31 * 1_000_000_000, "front", b"frame", "h264", "cdr")


@pytest.mark.parametrize(
    "motion",
    [{}, {"velocities": [0.1, 0.2, 0.3], "efforts": [4.0, 5.0, 6.0]}],
    ids=["positions-only", "with-velocities-and-efforts"],
)
def test_joint_state_is_readable_as_standard_ros2_cdr(motion: dict[str, list[float]]) -> None:
    decoder = Ros2DecoderFactory().decoder_for(
        "cdr", Schema(1, JOINT_STATE_SCHEMA, "ros2msg", "sensor_msgs/msg/JointState")
    )
    assert decoder is not None
    names = ["shoulder", "elbow", "wrist"]
    positions = [0.25, -0.5, 1.0]
    message = decoder(encode_joint_state(3_000_000_007, "base", names, positions, **motion))
    assert (message.header.stamp.sec, message.header.stamp.nanosec) == (3, 7)
    assert message.header.frame_id == "base"
    assert message.name == names
    assert list(message.position) == positions
    assert list(message.velocity) == motion.get("velocities", [])
    assert list(message.effort) == motion.get("efforts", [])


@pytest.mark.parametrize("field", ["velocities", "efforts"])
def test_joint_state_rejects_a_velocity_or_effort_count_that_differs_from_the_joints(
    field: str,
) -> None:
    with pytest.raises(
        ValueError, match="velocities and efforts must be empty or have one value per joint"
    ):
        encode_joint_state(0, "base", ["shoulder", "elbow"], [0.0, 0.0], **{field: [1.0]})


@pytest.mark.parametrize(
    ("timestamp", "frame_id", "names", "positions", "error_pattern"),
    [
        (2**31 * 1_000_000_000, "base", ["joint"], [1.0], "timestamp exceeds"),
        (0, "base", ["joint"], [], "names and positions must have equal lengths"),
        (0, "base\0suffix", ["joint"], [1.0], "embedded NUL"),
    ],
)
def test_joint_state_rejects_inputs_that_would_corrupt_the_message(
    timestamp: int, frame_id: str, names: list[str], positions: list[float], error_pattern: str
) -> None:
    with pytest.raises(ValueError, match=error_pattern):
        encode_joint_state(timestamp, frame_id, names, positions)


@pytest.mark.parametrize("encoding", ["protobuf", "cdr"])
def test_video_inspection_repairs_only_a_missing_picture_delimiter(encoding: str) -> None:
    codec = _protobuf_codec() if encoding == "protobuf" else _ros2_codec()
    picture = b"\x00\x00\x01\x67sps\x00\x00\x01\x68pps\x00\x00\x01\x65\xb0"
    delimiter = b"\x00\x00\x00\x01\x09\xf0"

    def encode(payload: bytes) -> bytes:
        if encoding == "protobuf":
            video = FoxgloveVideo(frame_id="front", data=payload, format="h264")
            video.timestamp.nanos = 123
            extension_with_delimiter = b"\x4a\x04\x00\x00\x01\x09"
            return video.SerializeToString() + extension_with_delimiter
        return encode_ros2_video(
            {"timestamp": {"nanosec": 123}, "frame_id": "front", "data": payload, "format": "h264"}
        )

    inspected = codec.inspect_h264(encode(picture))
    assert inspected.is_keyframe
    assert inspected.has_parameter_sets
    assert inspected.reorder_depth == 0
    repaired = inspected.repaired_message
    assert repaired == encode(delimiter + picture)
    assert codec.inspect_h264(repaired).repaired_message is None
    with pytest.raises(ValueError, match="2 access units"):
        codec.inspect_h264(encode(delimiter + delimiter + picture))
