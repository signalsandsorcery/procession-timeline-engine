//! Capacities and timing settings, fixed when a sequencer is created.

use crate::error::{Cap, ConfigError};
use crate::model::{Source, Timeline};
use crate::time::Frame;

/// The most of each thing a sequencer holds. Everything is allocated from these at creation.
///
/// Counts are totals across the whole timeline. Notes and points count those in clips as
/// well as those in regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Caps {
    /// Lanes. Must be at least 1.
    pub lanes: usize,
    /// Regions placed on the timeline.
    pub regions: usize,
    /// Launchable clips.
    pub clips: usize,
    /// Notes.
    pub notes: usize,
    /// Automation points.
    pub points: usize,
    /// Scenes.
    pub scenes: usize,
    /// Scene slots, summed over all scenes.
    pub slots: usize,
    /// Audio sources.
    pub sources: usize,
    /// Launches and stops waiting for their boundary. A scene launch takes one per slot.
    pub pending_launches: usize,
}

impl Caps {
    /// The largest accepted value of any capacity: 2²⁸.
    ///
    /// This keeps every internal index in a `u32`, with room to add two.
    pub const MAX: usize = 1 << 28;

    /// The smallest capacities that hold `timeline`.
    ///
    /// The one exception is `lanes`, which is at least 1. `pending_launches` is set to
    /// twice the lane count, which is room for a launch and a stop on every lane.
    pub fn fitting(timeline: &Timeline) -> Self {
        let mut caps = Caps {
            lanes: timeline.lanes.len().max(1),
            regions: 0,
            clips: 0,
            notes: 0,
            points: 0,
            scenes: timeline.scenes.len(),
            slots: timeline.scenes.iter().map(|s| s.slots.len()).sum(),
            sources: timeline.sources.len(),
            pending_launches: 2 * timeline.lanes.len().max(1),
        };
        for lane in &timeline.lanes {
            caps.regions += lane.regions.len();
            caps.clips += lane.clips.len();
            let sources = lane
                .regions
                .iter()
                .map(|r| &r.source)
                .chain(lane.clips.iter().map(|c| &c.source));
            for source in sources {
                match source {
                    Source::Audio { .. } => {}
                    Source::Notes { notes, .. } => caps.notes += notes.len(),
                    Source::Automation { points, .. } => caps.points += points.len(),
                }
            }
        }
        caps
    }

    /// Returns a copy of these capacities scaled for live edits, clamping every field
    /// to `[min_per_kind, Caps::MAX]` after multiplying by `multiplier.max(1)`.
    ///
    /// `lanes` is always at least 1, and `pending_launches` is at least `2 * lanes`
    /// (clamped to [`Caps::MAX`]) so a launch and a stop fit on every lane.
    pub fn with_headroom(self, multiplier: usize, min_per_kind: usize) -> Self {
        let factor = multiplier.max(1);
        let scale = |v: usize| v.saturating_mul(factor).max(min_per_kind).min(Self::MAX);
        let lanes = scale(self.lanes).clamp(1, Self::MAX);
        Self {
            lanes,
            regions: scale(self.regions),
            clips: scale(self.clips),
            notes: scale(self.notes),
            points: scale(self.points),
            scenes: scale(self.scenes),
            slots: scale(self.slots),
            sources: scale(self.sources),
            pending_launches: scale(self.pending_launches)
                .clamp(lanes.saturating_mul(2).min(Self::MAX), Self::MAX),
        }
    }

    /// Like [`Caps::fitting`], with headroom for live edits added via [`Caps::with_headroom`].
    ///
    /// Prefer this over [`Caps::fitting`] when the caller plans to insert regions, clips,
    /// notes or automation after creating the sequencer without rebuilding it.
    pub fn fitting_with_headroom(
        timeline: &Timeline,
        multiplier: usize,
        min_per_kind: usize,
    ) -> Self {
        Self::fitting(timeline).with_headroom(multiplier, min_per_kind)
    }

    /// Each capacity with its name, in the order of [`Cap`].
    pub(crate) fn entries(&self) -> [(Cap, usize); 9] {
        [
            (Cap::Lanes, self.lanes),
            (Cap::Regions, self.regions),
            (Cap::Clips, self.clips),
            (Cap::Notes, self.notes),
            (Cap::Points, self.points),
            (Cap::Scenes, self.scenes),
            (Cap::Slots, self.slots),
            (Cap::Sources, self.sources),
            (Cap::PendingLaunches, self.pending_launches),
        ]
    }

    /// Checks the capacities.
    ///
    /// # Errors
    ///
    /// - [`ConfigError::ZeroCap`] if `lanes` is zero. A sequencer that can hold no lane can
    ///   play nothing; zero is accepted for every other capacity.
    /// - [`ConfigError::CapTooLarge`] if any capacity is above [`Caps::MAX`].
    pub fn check(&self) -> Result<(), ConfigError> {
        if self.lanes == 0 {
            return Err(ConfigError::ZeroCap(Cap::Lanes));
        }
        for (cap, n) in self.entries() {
            if n > Self::MAX {
                return Err(ConfigError::CapTooLarge {
                    cap,
                    max: Self::MAX,
                });
            }
        }
        Ok(())
    }
}

/// How a sequencer is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Config {
    /// The output sample rate. It must equal the tempo map's.
    pub sample_rate: u32,
    /// The most of each thing the sequencer holds.
    pub caps: Caps,
    /// How far ahead of the audio thread to compile, in frames.
    ///
    /// [`crate::Sequencer::horizon`] adds it to the audio thread's current frame.
    ///
    /// It must cover:
    /// - the control thread's wake period;
    /// - its worst scheduling jitter;
    /// - one block.
    ///
    /// A longer lookahead costs memory and recompile work after an edit. It adds no latency
    /// to edits, which are spliced in at the margin.
    pub lookahead: Frame,
    /// How far ahead of the audio thread a change may take effect, in frames.
    ///
    /// [`crate::Sequencer::earliest`] adds it to the audio thread's current frame. It must
    /// be at least one block and shorter than the lookahead.
    pub margin: Frame,
    /// The largest block the audio thread renders, in frames.
    pub max_block: u32,
}

impl Config {
    /// The recommended settings:
    /// - a lookahead of 100 ms;
    /// - a margin of three blocks or 10 ms, whichever is longer.
    ///
    /// With very large blocks the margin can reach the lookahead. [`Config::check`] then
    /// refuses it; raise `lookahead`.
    pub fn defaults(sample_rate: u32, max_block: u32, caps: Caps) -> Self {
        let rate = Frame::from(sample_rate);
        Self {
            sample_rate,
            caps,
            lookahead: rate / 10,
            margin: (3 * Frame::from(max_block)).max(rate / 100),
            max_block,
        }
    }

    /// Checks the settings and the capacities.
    ///
    /// # Errors
    ///
    /// The checks run in this order, returning the first that fails:
    /// 1. [`ConfigError::ZeroSampleRate`];
    /// 2. [`ConfigError::ZeroBlock`];
    /// 3. [`ConfigError::MarginBelowBlock`];
    /// 4. [`ConfigError::MarginNotBelowLookahead`];
    /// 5. any error of [`Caps::check`].
    pub fn check(&self) -> Result<(), ConfigError> {
        if self.sample_rate == 0 {
            return Err(ConfigError::ZeroSampleRate);
        }
        if self.max_block == 0 {
            return Err(ConfigError::ZeroBlock);
        }
        if self.margin < Frame::from(self.max_block) {
            return Err(ConfigError::MarginBelowBlock {
                margin: self.margin,
                max_block: self.max_block,
            });
        }
        if self.margin >= self.lookahead {
            return Err(ConfigError::MarginNotBelowLookahead {
                margin: self.margin,
                lookahead: self.lookahead,
            });
        }
        self.caps.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Lane, LaneId, LaneKind, Note, NoteId, Region, RegionId, Window};
    use crate::sequencer::Sequencer;
    use crate::testmap::TestMap;
    use crate::time::PPQ;
    use std::sync::Arc;

    fn one_note_timeline(note_count: usize) -> Timeline {
        let notes = (0..note_count)
            .map(|i| Note::new(NoteId(i as u32), (i as i64) * PPQ / 4, PPQ / 8, 60, 40_000))
            .collect();
        let region = Region::new(
            RegionId(1),
            0,
            4 * PPQ,
            Source::Notes {
                notes,
                len: 4 * PPQ,
                window: Window::at(0),
            },
        );
        Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
            ..Timeline::default()
        }
    }

    #[test]
    fn fitting_with_headroom_scales_and_applies_floors() {
        let tl = one_note_timeline(2);
        let tight = Caps::fitting(&tl);
        let roomy = Caps::fitting_with_headroom(&tl, 3, 8);
        assert_eq!(tight.notes, 2);
        assert_eq!(roomy.notes, 8);
        assert_eq!(roomy.lanes, 8);
        assert_eq!(roomy.pending_launches, 16);
        assert!(roomy.check().is_ok());

        let scaled = Caps::fitting_with_headroom(&tl, 5, 4);
        assert_eq!(scaled.notes, 10);
        assert_eq!(scaled.lanes, 5);
        assert_eq!(scaled.pending_launches, 10);
        assert!(scaled.check().is_ok());
    }

    #[test]
    fn with_headroom_clamps_to_max_and_preserves_invariants() {
        let empty = Timeline::default();
        let zeroed = Caps::fitting_with_headroom(&empty, 0, 0);
        assert_eq!(zeroed.lanes, 1);
        assert_eq!(zeroed.pending_launches, 2);
        assert!(zeroed.check().is_ok());

        let huge = Caps {
            lanes: Caps::MAX,
            regions: Caps::MAX,
            clips: 0,
            notes: Caps::MAX,
            points: 0,
            scenes: 0,
            slots: 0,
            sources: 0,
            pending_launches: Caps::MAX,
        }
        .with_headroom(4, 16);
        assert_eq!(huge.lanes, Caps::MAX);
        assert_eq!(huge.notes, Caps::MAX);
        assert_eq!(huge.pending_launches, Caps::MAX);
        assert!(huge.check().is_ok());
    }

    #[test]
    fn sequencer_with_headroom_accepts_live_edits_beyond_initial_timeline() {
        let initial = one_note_timeline(2);
        let expanded = one_note_timeline(6);
        let caps = Caps::fitting_with_headroom(&initial, 2, 16);
        let map = Arc::new(TestMap::new(48_000, 120_000));
        let mut seq = Sequencer::new(Config::defaults(48_000, 256, caps), map).expect("sequencer");
        seq.set_timeline(&initial, 0).expect("initial timeline");
        seq.set_timeline(&expanded, seq.earliest(0))
            .expect("expanded timeline fits inside headroom");
    }
}
