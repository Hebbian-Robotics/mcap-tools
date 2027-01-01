//! Bounded Annex B picture inspection. Each update contains complete NAL units.
pub mod access_units;
use memchr::memmem;

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error(
        "H.264 slice header is incomplete or truncated: slice header has no complete {0} value"
    )]
    MissingStopBit(&'static str),
    #[error("H.264 slice header is incomplete or truncated: slice header truncates its {0} value")]
    Truncated(&'static str),
    #[error("invalid H.264 {0}: Exp-Golomb value exceeds the slice-header limit")]
    TooWide(&'static str),
    #[error("invalid H.264 slice_type: {0}")]
    InvalidSliceType(u64),
    #[error("H.264 continuation slice before any picture starts")]
    OrphanSlice,
    #[error("inconsistent H.264 scan counters")]
    InvalidState,
    #[error(
        "H.264 counters cannot identify the preceding B-picture run, restore from a snapshot instead"
    )]
    AmbiguousState,
    #[error("H.264 picture count overflow")]
    CountOverflow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PictureCodingScan {
    pub picture_count: usize,
    pub b_picture_count: usize,
    pub reorder_depth: usize,
    pub trailing_b_pictures: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PictureCodingScanner {
    scan: PictureCodingScan,
    preceding_b_run: usize,
}

/// Start code and header byte offsets for each Annex B NAL unit.
pub fn nal_offsets(stream: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    memmem::find_iter(stream, &[0, 0, 1]).filter_map(move |prefix| {
        let header = prefix + 3;
        let start = if prefix > 0 && stream[prefix - 1] == 0 {
            prefix - 1
        } else {
            prefix
        };
        (header < stream.len()).then_some((start, header))
    })
}

fn unsigned_exp_golomb(
    bits: &mut impl Iterator<Item = u8>,
    field: &'static str,
) -> Result<u64, ScanError> {
    let mut zeros = 0;
    while bits.next().ok_or(ScanError::MissingStopBit(field))? == 0 {
        zeros += 1;
        if zeros > 32 {
            return Err(ScanError::TooWide(field));
        }
    }
    let mut value = 1_u64;
    for _ in 0..zeros {
        value = (value << 1) | u64::from(bits.next().ok_or(ScanError::Truncated(field))?);
    }
    Ok(value - 1)
}

fn slice_header(payload: &[u8]) -> Result<(bool, bool), ScanError> {
    // Two codes of up to 65 bits fit in 17 unescaped bytes. Even with
    // emulation prevention after every two zeros, 32 input bytes suffice.
    let mut zeros = 0;
    let mut bits = payload
        .iter()
        .take(32)
        .copied()
        .filter(|&byte| {
            let escape = zeros >= 2 && byte == 3;
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            !escape
        })
        .flat_map(|byte| (0..8).rev().map(move |shift| (byte >> shift) & 1));
    let first_macroblock = unsigned_exp_golomb(&mut bits, "first_mb_in_slice")?;
    let slice_type = unsigned_exp_golomb(&mut bits, "slice_type")?;
    if slice_type > 9 {
        return Err(ScanError::InvalidSliceType(slice_type));
    }
    Ok((first_macroblock == 0, matches!(slice_type, 1 | 6)))
}

struct NalUnit<'a> {
    start: usize,
    kind: u8,
    data: &'a [u8],
    payload: &'a [u8],
}

impl NalUnit<'_> {
    fn slice_header(&self) -> Option<Result<(bool, bool), ScanError>> {
        // Data partitions B and C have no slice header.
        matches!(self.kind, 1 | 2 | 5).then(|| slice_header(self.payload))
    }
}

fn nal_units(stream: &[u8]) -> impl Iterator<Item = NalUnit<'_>> {
    let mut offsets = nal_offsets(stream).peekable();
    std::iter::from_fn(move || {
        let (start, header) = offsets.next()?;
        let end = offsets.peek().map_or(stream.len(), |&(next, _)| next);
        Some(NalUnit {
            start,
            kind: stream[header] & 31,
            data: &stream[start..end],
            payload: stream.get(header + 1..end).unwrap_or_default(),
        })
    })
}

/// Count picture starts even in an excerpt beginning with continuation slices.
/// Unlike classification, this does not require an initial picture boundary.
pub fn count_picture_starts(stream: &[u8]) -> Result<usize, ScanError> {
    nal_units(stream)
        .filter_map(|unit| unit.slice_header())
        .try_fold(0, |count, header| Ok(count + usize::from(header?.0)))
}

/// Complete state at a slice boundary, including the run before the current picture.
#[derive(Clone, Copy, Debug)]
pub struct PictureCodingSnapshot(PictureCodingScanner);

impl PictureCodingScanner {
    #[must_use]
    pub fn snapshot(&self) -> PictureCodingSnapshot {
        PictureCodingSnapshot(*self)
    }

    #[must_use]
    pub fn from_snapshot(snapshot: PictureCodingSnapshot) -> Self {
        snapshot.0
    }

    /// Restore legacy counters only when they determine the next continuation's effect.
    pub fn from_counts(scan: PictureCodingScan) -> Result<Self, ScanError> {
        if let Some(preceding_run) = scan.trailing_b_pictures.checked_sub(1) {
            return Self::resume(scan, preceding_run);
        }

        // Runs ending at non-B pictures can be permuted. The last run is unique
        // only when every such picture follows a maximum-length run.
        let scanner = Self::resume(scan, scan.reorder_depth)?;
        let non_b_pictures = scan.picture_count - scan.b_picture_count;
        if non_b_pictures.checked_mul(scan.reorder_depth) != Some(scan.b_picture_count) {
            return Err(ScanError::AmbiguousState);
        }
        Ok(scanner)
    }

    /// Restore a serialized scanner with an explicit preceding run.
    pub fn resume(scan: PictureCodingScan, preceding_b_run: usize) -> Result<Self, ScanError> {
        let non_b_pictures = scan
            .picture_count
            .checked_sub(scan.b_picture_count)
            .ok_or(ScanError::InvalidState)?;
        let (last_run, earlier_runs) = match scan.trailing_b_pictures {
            0 if scan.picture_count == 0 && preceding_b_run == 0 => (0, 0),
            0 if non_b_pictures > 0 => (preceding_b_run, non_b_pictures - 1),
            trailing if trailing.checked_sub(1) == Some(preceding_b_run) => {
                (trailing, non_b_pictures)
            }
            _ => return Err(ScanError::InvalidState),
        };
        let earlier_b_pictures = scan
            .b_picture_count
            .checked_sub(last_run)
            .ok_or(ScanError::InvalidState)?;
        if last_run > scan.reorder_depth
            || earlier_b_pictures > earlier_runs.saturating_mul(scan.reorder_depth)
            || last_run.max(earlier_b_pictures) < scan.reorder_depth
        {
            return Err(ScanError::InvalidState);
        }
        Ok(Self {
            scan,
            preceding_b_run,
        })
    }

    #[must_use]
    pub fn preceding_b_run(&self) -> usize {
        self.preceding_b_run
    }

    #[must_use]
    pub fn result(&self) -> PictureCodingScan {
        self.scan
    }

    /// Scan complete access units. Invalid input leaves the prior result intact.
    pub fn update(&mut self, stream: &[u8]) -> Result<(), ScanError> {
        let mut next = *self;
        for unit in nal_units(stream) {
            next.observe(&unit)?;
        }
        *self = next;
        Ok(())
    }

    fn observe(&mut self, unit: &NalUnit<'_>) -> Result<(), ScanError> {
        let Some(header) = unit.slice_header() else {
            return Ok(());
        };
        let (starts_picture, is_b_slice) = header?;
        let scan = &mut self.scan;
        if starts_picture {
            self.preceding_b_run = scan.trailing_b_pictures;
            scan.picture_count = scan
                .picture_count
                .checked_add(1)
                .ok_or(ScanError::CountOverflow)?;
            scan.trailing_b_pictures = 0;
        } else if scan.picture_count == 0 {
            return Err(ScanError::OrphanSlice);
        }
        // A later slice may reclassify this picture, extending the prior run.
        if is_b_slice && scan.trailing_b_pictures == 0 {
            scan.b_picture_count = scan
                .b_picture_count
                .checked_add(1)
                .ok_or(ScanError::CountOverflow)?;
            scan.trailing_b_pictures = self
                .preceding_b_run
                .checked_add(1)
                .ok_or(ScanError::CountOverflow)?;
            scan.reorder_depth = scan.reorder_depth.max(scan.trailing_b_pictures);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_all_b_scan_must_end_with_the_entire_b_run() {
        let scan = PictureCodingScan {
            picture_count: 1,
            b_picture_count: 1,
            reorder_depth: 1,
            trailing_b_pictures: 0,
        };
        assert!(matches!(
            PictureCodingScanner::resume(scan, 0),
            Err(ScanError::InvalidState)
        ));
    }

    #[test]
    fn rejected_update_does_not_commit_a_partial_picture() -> Result<(), ScanError> {
        let mut scanner = PictureCodingScanner::default();
        let b_picture = [0, 0, 1, 0x41, 0xa0];
        scanner.update(&b_picture)?;
        let truncated = [0, 0, 1, 0x41, 0xc0, 0, 0, 1, 0x41, 0x80];
        assert!(matches!(
            scanner.update(&truncated),
            Err(ScanError::MissingStopBit("slice_type"))
        ));
        scanner.update(&b_picture)?;
        assert_eq!(
            scanner.result(),
            PictureCodingScan {
                picture_count: 2,
                b_picture_count: 2,
                reorder_depth: 2,
                trailing_b_pictures: 2,
            }
        );
        Ok(())
    }

    #[test]
    fn data_partitions_without_slice_headers_do_not_start_pictures() -> Result<(), ScanError> {
        let mut scanner = PictureCodingScanner::default();
        scanner.update(&[
            0, 0, 1, 0x42, 0xc0, 0, 0, 1, 0x43, 0xa0, 0, 0, 1, 0x44, 0xa0,
        ])?;
        assert_eq!(
            scanner.result(),
            PictureCodingScan {
                picture_count: 1,
                ..Default::default()
            }
        );
        Ok(())
    }
}
