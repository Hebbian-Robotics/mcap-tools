# Framekit

Framekit is a Rust library for timestamped H.264 camera streams. It accepts
borrowed Annex B bytes and unsigned nanosecond timestamps. You can build it
independently of the parent workspace.

```rust
use framekit::video_timing::{FrameClock, Milliseconds, Mp4Ticks, Nanoseconds};

let mut clock = FrameClock::new(Nanoseconds(1_000_000_000), Nanoseconds(10_000_000_000));
let first = clock.advance(Nanoseconds(1_040_000_000))?.mp4_timing()?;
assert_eq!(first.pts, Mp4Ticks(0));
assert_eq!(first.duration, Mp4Ticks(40_000));
assert_eq!(first.elapsed, Milliseconds(40));
let last = clock.finish(Nanoseconds(1), 60.0)?.mp4_timing()?;
assert_eq!(last.pts, Mp4Ticks(40_000));
assert_eq!(last.duration, Mp4Ticks(40_000));
assert_eq!(last.elapsed, Milliseconds(80));
# Ok::<(), framekit::video_timing::TimingError>(())
```

- Use `h264::access_units::split` for delimiter-framed streams.
- Use `h264::access_units::inspect` for a complete camera picture.
  Prepend `repair_prefix()` to the original bytes to provide a missing
  delimiter. Call `validate_delimiters()` to reject late or repeated
  delimiters. `validate_for_remux()` also rejects B-pictures.
- Use `h264::access_units::RemuxState` to track SPS and PPS changes for a
  stream that starts on a configured keyframe.
- Use `image::compressed_layout` to check PNG and JPEG dimensions before
  decoding. Use `image::raw_layout` to validate pixel format, stride and size.
- Use `h264::PictureCodingScanner` with whole NAL units in decode order.
  It reads the first two slice fields to count picture starts and B-picture
  runs. Use `result()` for statistics and `PictureCodingScanner::from_snapshot(scanner.snapshot())`
  to resume mid-picture. The scanner does not validate the full H.264 syntax or decode pixels.
- Start a new clock per stream. The last frame repeats the last positive
  interval. MP4 timing uses microsecond ticks relative to the first capture.

Run `cargo test -p framekit` from the workspace or copy this directory
and run `cargo test` there.

## Python

Build the optional Python extension with Python 3.12 or later and Maturin.
From this directory, run `maturin build --release --manifest-path python/Cargo.toml`.
Install the resulting `hebbian-framekit` wheel to use the standalone module.
The MCAP package embeds the same bindings, so MCAP users do not need to
install a second wheel.

```python
import framekit

clock = framekit.NativeFrameClock(1_000_000_000, 10_000_000_000)
first = clock.advance(1_040_000_000)
last = clock.finish(1, 60.0)
assert framekit.mp4_timing(*first) == (0, 40_000, 40)
assert framekit.mp4_timing(*last) == (40_000, 40_000, 80)
```

The constructor takes the first capture timestamp and maximum permitted
duration in nanoseconds. Pass the minimum duration in nanoseconds and
maximum average frame rate to `finish`. The returned intervals contain
relative start time and duration in nanoseconds. `mp4_timing` returns start
and duration in microseconds plus elapsed milliseconds through this frame.
