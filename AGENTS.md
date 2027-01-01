# Agent guide

Read CONTRIBUTING.md. Keep this repository generic and independent of its consumers.
Rust owns MCAP processing, writer lifecycle and atomic path publication.
Python adapts caller-owned streams, dynamic message decoders and PyAV. Do not duplicate the file-format implementation in Python.
Use descriptive names and outcome tests with real MCAP readers.
Exercise schema changes through the public codec with independently encoded
messages. Use distinguishable inputs for camera selection, cross the configured
limits in buffering tests, and isolate the intended failure in malformed inputs.
Keep one test for each distinct outcome. Exercise shared Rust behavior once
and use binding tests for conversions, errors and other caller-visible differences.
