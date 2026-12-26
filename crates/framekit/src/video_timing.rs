//! Capture timing with one frame of lookahead. Input timestamps are unsigned
//! nanoseconds. Only relative offsets enter the output timeline.
pub const TICKS_PER_SECOND: u64 = 1_000_000;
pub const MAXIMUM_INTERVAL_TICKS: u64 = i32::MAX as u64;
const NANOS_PER_TICK: u64 = 1_000_000_000 / TICKS_PER_SECOND;

#[derive(Debug, thiserror::Error)]
pub enum TimingError {
    #[error("camera log times must be strictly increasing")]
    NonIncreasing,
    #[error("camera duration exceeds the export limit")]
    TooLong,
    #[error("camera export requires at least two frames")]
    MissingInterval,
    #[error("camera duration is outside the export limits")]
    Duration,
    #[error("average camera frame rate exceeds the export limit")]
    FrameRate,
    #[error("camera frame interval is outside the MP4 timing range")]
    TickRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Nanoseconds(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mp4Ticks(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Milliseconds(pub u64);

/// The packet timing and total elapsed time through the end of this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Timing {
    pub pts: Mp4Ticks,
    pub duration: Mp4Ticks,
    pub elapsed: Milliseconds,
}

impl Nanoseconds {
    fn rounded_ticks(self) -> Mp4Ticks {
        let round_up = self.0 % NANOS_PER_TICK >= NANOS_PER_TICK / 2;
        Mp4Ticks(self.0 / NANOS_PER_TICK + u64::from(round_up))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FrameInterval {
    pub timestamp: Nanoseconds,
    pub duration: Nanoseconds,
}

impl FrameInterval {
    fn end(self) -> Result<Nanoseconds, TimingError> {
        self.timestamp
            .0
            .checked_add(self.duration.0)
            .map(Nanoseconds)
            .ok_or(TimingError::Duration)
    }

    /// Rounding absolute endpoints avoids accumulating error over many frames.
    pub fn mp4_timing(self) -> Result<Mp4Timing, TimingError> {
        let end = self.end()?;
        let pts = self.timestamp.rounded_ticks();
        let duration = Mp4Ticks(end.rounded_ticks().0 - pts.0);
        if duration.0 == 0 || duration.0 > MAXIMUM_INTERVAL_TICKS {
            return Err(TimingError::TickRange);
        }
        Ok(Mp4Timing {
            pts,
            duration,
            elapsed: Milliseconds(end.0.div_ceil(1_000_000)),
        })
    }
}

pub struct FrameClock {
    start: Nanoseconds,
    previous: Nanoseconds,
    last_interval: Option<Nanoseconds>,
    frame_count: u64,
    maximum_duration: Nanoseconds,
}

impl FrameClock {
    #[must_use]
    pub fn new(start: Nanoseconds, maximum_duration: Nanoseconds) -> Self {
        Self {
            start,
            previous: start,
            last_interval: None,
            frame_count: 1,
            maximum_duration,
        }
    }

    /// Absolute capture timestamp that anchors the relative timeline.
    #[must_use]
    pub fn start(&self) -> Nanoseconds {
        self.start
    }

    pub fn advance(&mut self, timestamp: Nanoseconds) -> Result<FrameInterval, TimingError> {
        if timestamp <= self.previous {
            return Err(TimingError::NonIncreasing);
        }
        if Nanoseconds(timestamp.0 - self.start.0) > self.maximum_duration {
            return Err(TimingError::TooLong);
        }
        let interval = FrameInterval {
            timestamp: Nanoseconds(self.previous.0 - self.start.0),
            duration: Nanoseconds(timestamp.0 - self.previous.0),
        };
        self.frame_count = self
            .frame_count
            .checked_add(1)
            .ok_or(TimingError::TooLong)?;
        self.previous = timestamp;
        self.last_interval = Some(interval.duration);
        Ok(interval)
    }

    /// Repeat the last gap and check the average frame rate over the full clip.
    #[allow(clippy::cast_precision_loss)] // Only the floating-point rate limit uses approximate arithmetic.
    pub fn finish(
        &self,
        minimum_duration: Nanoseconds,
        maximum_fps: f64,
    ) -> Result<FrameInterval, TimingError> {
        let interval = FrameInterval {
            timestamp: Nanoseconds(self.previous.0 - self.start.0),
            duration: self.last_interval.ok_or(TimingError::MissingInterval)?,
        };
        let end = interval.end()?;
        if !(minimum_duration..=self.maximum_duration).contains(&end) {
            return Err(TimingError::Duration);
        }
        if !(maximum_fps.is_finite() && maximum_fps > 0.0)
            || self.frame_count as f64 * 1e9 > maximum_fps * end.0 as f64
        {
            return Err(TimingError::FrameRate);
        }
        Ok(interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: u64, duration: u64, elapsed_ms: u64) -> Mp4Timing {
        Mp4Timing {
            pts: Mp4Ticks(pts),
            duration: Mp4Ticks(duration),
            elapsed: Milliseconds(elapsed_ms),
        }
    }

    #[test]
    fn rounds_endpoints_relative_to_large_capture_times() -> Result<(), TimingError> {
        let start = u64::MAX - 4_000;
        let mut clock = FrameClock::new(Nanoseconds(start), Nanoseconds(10_000));
        assert_eq!(
            clock.advance(Nanoseconds(start + 1_500))?.mp4_timing()?,
            packet(0, 2, 1)
        );
        assert_eq!(
            clock.advance(Nanoseconds(start + 3_000))?.mp4_timing()?,
            packet(2, 1, 1)
        );
        let final_frame = clock.finish(Nanoseconds(4_500), 1_000_000.0)?;
        assert_eq!(final_frame.mp4_timing()?, packet(3, 2, 1));
        Ok(())
    }

    #[test]
    fn invalid_timestamps_do_not_replace_the_previous_frame() -> Result<(), TimingError> {
        let mut clock = FrameClock::new(Nanoseconds(100), Nanoseconds(2_000_000));
        assert!(matches!(
            clock.finish(Nanoseconds(0), 1000.0),
            Err(TimingError::MissingInterval)
        ));
        for timestamp in [99, 100] {
            assert!(matches!(
                clock.advance(Nanoseconds(timestamp)),
                Err(TimingError::NonIncreasing)
            ));
        }
        clock.advance(Nanoseconds(1_000_100))?;
        assert_eq!(
            clock.finish(Nanoseconds(0), 1000.0)?.mp4_timing()?,
            packet(1000, 1000, 2)
        );
        Ok(())
    }

    #[test]
    fn final_frame_is_included_in_duration_limit() -> Result<(), TimingError> {
        for gap in [600_000, u64::MAX] {
            let mut clock = FrameClock::new(Nanoseconds(0), Nanoseconds(gap));
            clock.advance(Nanoseconds(gap))?;
            assert!(matches!(
                clock.finish(Nanoseconds(0), 10_000.0),
                Err(TimingError::Duration)
            ));
        }
        Ok(())
    }
}
