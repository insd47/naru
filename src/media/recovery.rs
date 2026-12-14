use std::time::{Duration, Instant};

// Apple's client asks for a refresh as a broken picture of a band arrives, at most about once a frame. The Mac answers
// with a picture of that band predicted from acknowledged ones.
const REFRESH_INTERVAL: Duration = Duration::from_millis(16);

// A band still broken after this long gets keyframe requests as well, as Apple's client sends them after about 15.5
// seconds. The Mac takes them at most about once a second, discards the rest, and answers with keyframes within its
// target bitrate.
const STUCK_AFTER: Duration = Duration::from_secs(15);
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(250);

/// A request to send for one band, numbered from the top
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    Refresh(u8),
    Keyframe(u8),
}

/// Decides when to ask the Mac to repair broken HEVC bands, as Apple's client does: a refresh for each broken picture
/// that arrives, and keyframe requests too for a band that stays broken.
///
/// - Has no clock of its own. The caller passes each band's state and the time whenever video arrives, so nothing is
///   asked while nothing arrives.
/// - Asking for every broken band whatever arrives makes the Mac send refresh pictures for all of them at once, at
///   several times its target bitrate.
pub struct Recovery {
    bands: Vec<Band>,
}

#[derive(Default)]
struct Band {
    broken_since: Option<Instant>,
    refreshed: Option<Instant>,
    keyframe_requested: Option<Instant>,
}

impl Recovery {
    pub fn new(bands: usize) -> Self {
        Self {
            bands: std::iter::repeat_with(Band::default).take(bands).collect(),
        }
    }

    /// The requests due at `now`, given whether each band's latest picture is broken and which bands had a picture
    /// arrive since the last call.
    pub fn repairs(&mut self, now: Instant, broken: &[bool], arrived: &[bool]) -> Vec<Repair> {
        let mut repairs = Vec::new();
        let states = broken.iter().zip(arrived);

        for (index, (band, (&broken, &arrived))) in self.bands.iter_mut().zip(states).enumerate() {
            if !broken {
                *band = Band::default();
                continue;
            }

            let index = u8::try_from(index).unwrap_or(u8::MAX);
            let since = *band.broken_since.get_or_insert(now);
            let refresh_due = band
                .refreshed
                .is_none_or(|last| now.duration_since(last) >= REFRESH_INTERVAL);
            let keyframe_due = band
                .keyframe_requested
                .is_none_or(|last| now.duration_since(last) >= KEYFRAME_INTERVAL);

            if arrived && refresh_due {
                band.refreshed = Some(now);
                repairs.push(Repair::Refresh(index));
            }

            if now.duration_since(since) >= STUCK_AFTER && keyframe_due {
                band.keyframe_requested = Some(now);
                repairs.push(Repair::Keyframe(index));
            }
        }

        repairs
    }
}

#[cfg(test)]
mod tests {
    use super::{KEYFRAME_INTERVAL, REFRESH_INTERVAL, Recovery, Repair, STUCK_AFTER};
    use std::time::{Duration, Instant};

    const ALL: [bool; 4] = [true; 4];

    #[test]
    fn a_broken_picture_asks_for_a_refresh_at_most_once_a_frame() {
        let start = Instant::now();
        let mut recovery = Recovery::new(4);
        let broken = [false, true, false, true];

        assert_eq!(
            recovery.repairs(start, &broken, &ALL),
            [Repair::Refresh(1), Repair::Refresh(3)]
        );
        assert!(recovery.repairs(start + REFRESH_INTERVAL / 2, &broken, &ALL).is_empty());

        let later = start + REFRESH_INTERVAL;
        assert_eq!(
            recovery.repairs(later, &[false, true, false, false], &ALL),
            [Repair::Refresh(1)]
        );
    }

    #[test]
    fn a_broken_band_with_nothing_new_is_not_refreshed() {
        let start = Instant::now();
        let mut recovery = Recovery::new(2);

        assert_eq!(
            recovery.repairs(start, &[true, true], &[true, false]),
            [Repair::Refresh(0)]
        );
        assert!(
            recovery
                .repairs(start + REFRESH_INTERVAL, &[true, true], &[false, false])
                .is_empty()
        );
    }

    #[test]
    fn a_band_stuck_for_fifteen_seconds_also_asks_for_keyframes() {
        let start = Instant::now();
        let mut recovery = Recovery::new(1);
        recovery.repairs(start, &[true], &[true]);

        let before = start + STUCK_AFTER - REFRESH_INTERVAL;
        assert_eq!(recovery.repairs(before, &[true], &[true]), [Repair::Refresh(0)]);

        let stuck = start + STUCK_AFTER;
        assert_eq!(
            recovery.repairs(stuck, &[true], &[true]),
            [Repair::Refresh(0), Repair::Keyframe(0)]
        );

        let soon = stuck + KEYFRAME_INTERVAL - Duration::from_millis(1);
        assert!(recovery.repairs(soon, &[true], &[false]).is_empty());
        assert_eq!(
            recovery.repairs(stuck + KEYFRAME_INTERVAL, &[true], &[false]),
            [Repair::Keyframe(0)]
        );
    }

    #[test]
    fn an_intact_picture_starts_the_wait_over() {
        let start = Instant::now();
        let mut recovery = Recovery::new(1);
        recovery.repairs(start, &[true], &[true]);
        recovery.repairs(start + STUCK_AFTER - Duration::from_secs(1), &[false], &[true]);

        let again = start + STUCK_AFTER;
        assert_eq!(recovery.repairs(again, &[true], &[true]), [Repair::Refresh(0)]);

        let short_of_stuck = again + STUCK_AFTER - Duration::from_millis(1);
        assert_eq!(recovery.repairs(short_of_stuck, &[true], &[true]), [Repair::Refresh(0)]);
    }
}
