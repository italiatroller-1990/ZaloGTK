//! Catch up using the API's supported backwards-only, global lastId pages.
//! Keep the last completed timestamp as the boundary throughout the run;
//! partially saved pages must not move it past an unfilled reconnect gap.

pub const MAX_CATCH_UP_PAGES: u32 = 24;

#[derive(Clone, Debug)]
pub struct CatchUp {
    pub boundary_ts: i64,
    pub cursor: Option<String>,
    pub newest_ts: i64,
    pub pages: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Continue,
    Complete,
    Paused,
}

impl CatchUp {
    pub fn new(boundary_ts: i64) -> Self {
        Self {
            boundary_ts,
            cursor: None,
            newest_ts: boundary_ts,
            pages: 0,
        }
    }

    pub fn observe(&mut self, messages: impl IntoIterator<Item = (String, i64)>) -> Progress {
        let mut oldest: Option<(String, i64)> = None;
        for (id, ts) in messages {
            self.newest_ts = self.newest_ts.max(ts);
            if oldest.as_ref().is_none_or(|(_, old)| ts < *old) {
                oldest = Some((id, ts));
            }
        }
        self.pages += 1;
        let Some((cursor, ts)) = oldest else {
            return Progress::Complete;
        };
        if self.boundary_ts == 0 || ts < self.boundary_ts {
            self.cursor = Some(cursor);
            return Progress::Complete;
        }
        let stalled = self.cursor.as_ref() == Some(&cursor);
        self.cursor = Some(cursor);
        if stalled || self.pages >= MAX_CATCH_UP_PAGES {
            Progress::Paused
        } else {
            Progress::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_up_crosses_the_completed_boundary_including_equal_timestamps() {
        let mut sync = CatchUp::new(100);
        assert_eq!(
            sync.observe([("3".into(), 300), ("2".into(), 100)]),
            Progress::Continue
        );
        assert_eq!(sync.cursor.as_deref(), Some("2"));
        assert_eq!(sync.boundary_ts, 100);
        assert_eq!(sync.observe([("1".into(), 99)]), Progress::Complete);
        assert_eq!(sync.newest_ts, 300);
    }

    #[test]
    fn initial_empty_and_stalled_pages_are_bounded() {
        assert_eq!(
            CatchUp::new(0).observe([("1".into(), 100)]),
            Progress::Complete
        );
        assert_eq!(CatchUp::new(100).observe([]), Progress::Complete);
        let mut sync = CatchUp::new(10);
        assert_eq!(sync.observe([("1".into(), 100)]), Progress::Continue);
        assert_eq!(sync.observe([("1".into(), 100)]), Progress::Paused);
        assert_eq!(sync.boundary_ts, 10);
    }
}
