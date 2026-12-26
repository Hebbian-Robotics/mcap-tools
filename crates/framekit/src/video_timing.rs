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

#[derive(Debug, Clone, Copy)]
pub struct FrameInterval {
    pub timestamp_ns: u64,
    pub duration_ns: u64,
}

impl FrameInterval {
    /// Return PTS, duration in ticks and elapsed milliseconds through this frame.
    /// Rounding absolute endpoints avoids accumulating error over many frames.
    pub fn mp4_timing(self) -> Result<(u64, u64, u64), TimingError> {
        let end = self
            .timestamp_ns
            .checked_add(self.duration_ns)
            .ok_or(TimingError::Duration)?;
        let ticks =
            |ns: u64| ns / NANOS_PER_TICK + u64::from(ns % NANOS_PER_TICK >= NANOS_PER_TICK / 2);
        let start_ticks = ticks(self.timestamp_ns);
        let duration = ticks(end) - start_ticks;
        if duration == 0 || duration > MAXIMUM_INTERVAL_TICKS {
            return Err(TimingError::TickRange);
        }
        Ok((start_ticks, duration, end.div_ceil(1_000_000)))
    }
}

pub struct FrameClock {
    start: u64,
    previous: u64,
    last_interval: u64,
    frame_count: u64,
    maximum_duration_ns: u64,
}

impl FrameClock {
    #[must_use]
    pub fn new(start: u64, maximum_duration_ns: u64) -> Self {
        Self {
            start,
            previous: start,
            last_interval: 0,
            frame_count: 1,
            maximum_duration_ns,
        }
    }

    pub fn advance(&mut self, timestamp: u64) -> Result<FrameInterval, TimingError> {
        if timestamp <= self.previous {
            return Err(TimingError::NonIncreasing);
        }
        if timestamp - self.start > self.maximum_duration_ns {
            return Err(TimingError::TooLong);
        }
        let interval = FrameInterval {
            timestamp_ns: self.previous - self.start,
            duration_ns: timestamp - self.previous,
        };
        self.previous = timestamp;
        self.last_interval = interval.duration_ns;
        self.frame_count += 1;
        Ok(interval)
    }

    /// Repeat the last gap, bounding sustained frame rate rather than bursts.
    #[allow(clippy::cast_precision_loss)] // Only the floating-point rate limit uses approximate arithmetic.
    pub fn finish(
        &self,
        minimum_duration_ns: u64,
        maximum_fps: f64,
    ) -> Result<FrameInterval, TimingError> {
        if self.last_interval == 0 {
            return Err(TimingError::MissingInterval);
        }
        let timestamp_ns = self.previous - self.start;
        let end = timestamp_ns
            .checked_add(self.last_interval)
            .ok_or(TimingError::Duration)?;
        if !(minimum_duration_ns..=self.maximum_duration_ns).contains(&end) {
            return Err(TimingError::Duration);
        }
        if !(maximum_fps.is_finite() && maximum_fps > 0.0)
            || self.frame_count as f64 * 1e9 > maximum_fps * end as f64
        {
            return Err(TimingError::FrameRate);
        }
        Ok(FrameInterval {
            timestamp_ns,
            duration_ns: self.last_interval,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_endpoints_relative_to_large_capture_times() -> Result<(), TimingError> {
        let start = u64::MAX - 4_000;
        let mut clock = FrameClock::new(start, 10_000);
        assert_eq!(clock.advance(start + 1_500)?.mp4_timing()?, (0, 2, 1));
        assert_eq!(clock.advance(start + 3_000)?.mp4_timing()?, (2, 1, 1));
        let final_frame = clock.finish(4_500, 1_000_000.0)?;
        assert_eq!(final_frame.mp4_timing()?, (3, 2, 1));
        Ok(())
    }

    #[test]
    fn invalid_timestamps_do_not_replace_the_previous_frame() -> Result<(), TimingError> {
        let mut clock = FrameClock::new(100, 2_000_000);
        assert!(matches!(
            clock.finish(0, 1000.0),
            Err(TimingError::MissingInterval)
        ));
        for timestamp in [99, 100] {
            assert!(matches!(
                clock.advance(timestamp),
                Err(TimingError::NonIncreasing)
            ));
        }
        clock.advance(1_000_100)?;
        assert_eq!(clock.finish(0, 1000.0)?.mp4_timing()?, (1000, 1000, 2));
        Ok(())
    }

    #[test]
    fn final_frame_is_included_in_duration_limit() -> Result<(), TimingError> {
        for gap in [600_000, u64::MAX] {
            let mut clock = FrameClock::new(0, gap);
            clock.advance(gap)?;
            assert!(matches!(
                clock.finish(0, 10_000.0),
                Err(TimingError::Duration)
            ));
        }
        Ok(())
    }
}
