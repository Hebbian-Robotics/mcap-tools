"""Run in a fresh environment with only the base wheel installed."""

from importlib.util import find_spec
from io import BytesIO

from hebbian_mcap import GroupedMcapWriter

assert find_spec("av") is None
assert find_spec("numpy") is None

stream = BytesIO()
GroupedMcapWriter(stream).finish()
assert stream.getvalue().endswith(b"MCAP0\r\n")
