"""Exercise schema selection and native ROS 2 telemetry buffers via the public codec."""

from struct import pack

import pytest
from hebbian_mcap import decode_telemetry
from mcap_ros2.writer import serialize_dynamic

IMU = "sensor_msgs/msg/Imu"
ODOMETRY = "nav_msgs/msg/Odometry"

_COMMON = b"""
================================================================================
MSG: std_msgs/Header
builtin_interfaces/Time stamp
string frame_id
================================================================================
MSG: builtin_interfaces/Time
int32 sec
uint32 nanosec
================================================================================
MSG: geometry_msgs/Quaternion
float64 x
float64 y
float64 z
float64 w
================================================================================
MSG: geometry_msgs/Vector3
float64 x
float64 y
float64 z"""

IMU_SCHEMA = (
    b"""std_msgs/Header header
geometry_msgs/Quaternion orientation
float64[9] orientation_covariance
geometry_msgs/Vector3 angular_velocity
float64[9] angular_velocity_covariance
geometry_msgs/Vector3 linear_acceleration
float64[9] linear_acceleration_covariance"""
    + _COMMON
)

ODOMETRY_SCHEMA = (
    b"""std_msgs/Header header
string child_frame_id
geometry_msgs/PoseWithCovariance pose
geometry_msgs/TwistWithCovariance twist
================================================================================
MSG: geometry_msgs/PoseWithCovariance
geometry_msgs/Pose pose
float64[36] covariance
================================================================================
MSG: geometry_msgs/Pose
geometry_msgs/Point position
geometry_msgs/Quaternion orientation
================================================================================
MSG: geometry_msgs/Point
float64 x
float64 y
float64 z
================================================================================
MSG: geometry_msgs/TwistWithCovariance
geometry_msgs/Twist twist
float64[36] covariance
================================================================================
MSG: geometry_msgs/Twist
geometry_msgs/Vector3 linear
geometry_msgs/Vector3 angular"""
    + _COMMON
)


def test_imu_mixed_byte_orders_preserve_scalar_and_covariance_rows() -> None:
    encode = serialize_dynamic(IMU, IMU_SCHEMA.decode())[IMU]
    first = encode(
        {
            "header": {"frame_id": "imu_front"},
            "orientation": {"w": -0.5},
            "angular_velocity": {"y": 3.5},
            "linear_acceleration": {"z": 9.81},
            "linear_acceleration_covariance": list(range(9)),
        }
    )
    # Big-endian CDR with a zero stamp and a two-byte frame ID padded to 8.
    second = bytes(12) + pack(">I2s2x37d", 2, b"a\0", *range(37))
    columns = decode_telemetry(IMU, IMU_SCHEMA, [first, second])
    assert columns is not None
    assert columns["orientation.w"] == (1, pack("=2d", -0.5, 3))
    assert columns["angular_velocity.y"] == (1, pack("=2d", 3.5, 14))
    assert columns["linear_acceleration.z"] == (1, pack("=2d", 9.81, 27))
    assert columns["linear_acceleration_covariance"] == (9, pack("=18d", *range(9), *range(28, 37)))
    selected = decode_telemetry(
        IMU,
        IMU_SCHEMA,
        [first, second],
        numeric_fields=["linear_acceleration_covariance", "missing", "orientation.w"],
    )
    assert selected == {
        "orientation.w": columns["orientation.w"],
        "linear_acceleration_covariance": columns["linear_acceleration_covariance"],
    }


def test_odometry_follows_nested_field_paths_after_both_frame_ids() -> None:
    encode = serialize_dynamic(ODOMETRY, ODOMETRY_SCHEMA.decode())[ODOMETRY]
    message = encode(
        {
            "header": {"frame_id": "world"},
            "child_frame_id": "base_link",
            "pose": {
                "pose": {"position": {"x": 3.25}, "orientation": {"w": -1.0}},
                "covariance": list(range(36)),
            },
            "twist": {
                "twist": {"linear": {"x": 0.5}, "angular": {"z": -0.25}},
                "covariance": list(range(36, 72)),
            },
        }
    )
    columns = decode_telemetry(ODOMETRY, ODOMETRY_SCHEMA, [message])
    assert columns is not None
    projected = decode_telemetry(
        ODOMETRY,
        ODOMETRY_SCHEMA,
        [message, encode({}), encode({"child_frame_id": "café"})],
        include_child_frame_id=True,
        numeric_fields=[],
    )
    assert projected is not None
    numeric, child_frame_ids = projected
    assert child_frame_ids == (pack("=4i", 0, 9, 9, 14), "base_linkcafé".encode())
    assert numeric == {}
    assert columns["pose.pose.position.x"] == (1, pack("=d", 3.25))
    assert columns["pose.pose.orientation.w"] == (1, pack("=d", -1.0))
    assert columns["pose.covariance"] == (36, pack("=36d", *range(36)))
    assert columns["twist.twist.linear.x"] == (1, pack("=d", 0.5))
    assert columns["twist.twist.angular.z"] == (1, pack("=d", -0.25))
    assert columns["twist.covariance"] == (36, pack("=36d", *range(36, 72)))


def test_unsupported_schemas_fall_back_before_reading_payloads() -> None:
    changed = ODOMETRY_SCHEMA.replace(b"float64[36]", b"float64[35]")
    assert decode_telemetry(ODOMETRY, changed, [b""]) is None
    assert decode_telemetry("custom_msgs/Imu", IMU_SCHEMA, [b""]) is None


@pytest.mark.parametrize("fields", [None, [], ["orientation.w"]])
def test_malformed_message_reports_its_input_index(fields: list[str] | None) -> None:
    encode = serialize_dynamic(IMU, IMU_SCHEMA.decode())[IMU]
    message = encode({})
    with pytest.raises(ValueError, match=r"message 1: .*CDR"):
        decode_telemetry(IMU, IMU_SCHEMA, [message, message[:-1]], numeric_fields=fields)
