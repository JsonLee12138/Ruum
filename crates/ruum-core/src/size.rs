//! Human-readable sizes and counts.
//!
//! Binary units, like `du -h` and dust. One decimal below 10, none above 100:
//! enough resolution to compare neighbours without a wall of digits.

const BYTE_UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];

/// `1.4 GiB`, `523 MiB`, `12 B`.
pub fn human_bytes(bytes: u64) -> String {
    scale(bytes).format(1)
}

/// `1.4G`, `523M`, `12B`: for tile labels, where columns are scarce.
pub fn human_bytes_short(bytes: u64) -> String {
    scale(bytes).format(0)
}

fn scale(bytes: u64) -> Scaled {
    let mut value = bytes as f64;
    let mut unit = 0;
    // Step up from 1023.5, not 1024: no decimal is shown at that size, so
    // anything above it would print as `1024 KiB` instead of `1.0 MiB`.
    while value >= 1023.5 && unit + 1 < BYTE_UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    Scaled { value, unit }
}

struct Scaled {
    value: f64,
    unit: usize,
}

impl Scaled {
    fn format(&self, gap: usize) -> String {
        // Whole bytes have no fraction to show: `0 B`, not `0.0 B`.
        let text = if self.unit == 0 {
            format!("{:.0}", self.value)
        } else if self.value < 9.95 {
            format!("{:.1}", self.value)
        } else {
            format!("{:.0}", self.value)
        };
        let unit = BYTE_UNITS.get(self.unit).copied().unwrap_or("");
        if gap == 0 {
            format!("{text}{unit}")
        } else {
            format!("{text} {unit}")
        }
    }
}

/// `1.2k`, `3.4M`, `812`: file counts, which grow past a million quickly.
pub fn human_count(count: u64) -> String {
    let value = count as f64;
    // Each bound sits where the one decimal would round up to 1000.0, so
    // 999,999 reads `1.0M`, not `1000.0k`.
    if count < 10_000 {
        format!("{count}")
    } else if value < 999_950.0 {
        format!("{:.1}k", value / 1_000.0)
    } else if value < 999_950_000.0 {
        format!("{:.1}M", value / 1_000_000.0)
    } else {
        format!("{:.1}G", value / 1_000_000_000.0)
    }
}

/// Share of `total` as a whole percentage, saturating instead of dividing by
/// zero.
pub fn share(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Compass width for a share, e.g. `▓▓▓░░`.
pub fn share_bar(part: u64, total: u64, width: usize) -> String {
    let filled = if total == 0 {
        0
    } else {
        ((part as f64 / total as f64) * width as f64).round() as usize
    };
    let filled = filled.min(width);
    let mut bar = String::with_capacity(width);
    for index in 0..width {
        bar.push(if index < filled { '▓' } else { '░' });
    }
    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_counts_format_with_binary_and_metric_rounding() {
        for (bytes, expected) in [
            (0, "0 B"),
            (7, "7 B"),
            (12, "12 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1536, "1.5 KiB"),
            (1023 * 1024, "1023 KiB"),
            (1024 * 1024 - 1, "1.0 MiB"),
            (512 * 1024 * 1024, "512 MiB"),
            (1024 * 1024 * 1024 - 1, "1.0 GiB"),
            (1024 * 1024 * 1024 + 400 * 1024 * 1024, "1.4 GiB"),
        ] {
            assert_eq!(human_bytes(bytes), expected, "bytes={bytes}");
        }
        assert_eq!(human_bytes_short(1536), "1.5KiB");
        assert_eq!(human_bytes_short(512 * 1024), "512KiB");
        assert_eq!(human_bytes_short(1024 * 1024 - 1), "1.0MiB");

        for (count, expected) in [
            (0, "0"),
            (9_999, "9999"),
            (12_000, "12.0k"),
            (999_949, "999.9k"),
            (999_999, "1.0M"),
            (2_500_000, "2.5M"),
            (999_999_999, "1.0G"),
        ] {
            assert_eq!(human_count(count), expected, "count={count}");
        }
    }

    #[test]
    fn share_bar_is_always_the_requested_width() {
        assert!((share(5, 0) - 0.0).abs() < f64::EPSILON);
        assert!((share(1, 4) - 25.0).abs() < f64::EPSILON);
        assert_eq!(share_bar(1, 4, 4).chars().count(), 4);
        assert_eq!(share_bar(4, 4, 4), "▓▓▓▓");
        assert_eq!(share_bar(0, 4, 4), "░░░░");
        assert_eq!(share_bar(1, 0, 3).chars().count(), 3);
    }
}
