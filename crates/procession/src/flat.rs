//! Validating a timeline and installing it into preallocated flat arrays.
//!
//! # No allocation
//!
//! [`Flat::new`] sizes every array from [`Caps`]. [`Flat::load`] first checks the
//! timeline's counts against those capacities, then clears the arrays and refills them.
//! Pushes therefore never exceed a vector's capacity. Duplicate checks sort preallocated
//! tables in place, and `sort_unstable` does not allocate.
//!
//! # Nothing changes on error
//!
//! On error, [`Flat::load`] leaves the `Flat` partly filled. The sequencer always loads
//! into a spare `Flat` and swaps it with the installed one only on success. So the
//! installed timeline is untouched by a refused one.
//!
//! # Layout
//!
//! - Lanes keep the application's order. That order breaks ties between lanes within a
//!   tick.
//! - Each lane's placed regions are contiguous in [`Flat::regions`], sorted by start. They
//!   do not overlap, so their ends are sorted too.
//! - Each lane's clips are contiguous in [`Flat::clips`], sorted by id.
//! - Each note source's notes are contiguous in [`Flat::notes`], sorted by start and then
//!   by id.
//!   - [`Flat::note_reach`] holds, for each note, the latest end of any note up to it in
//!     its source.
//!   - This prefix maximum makes held-note queries a binary search.
//! - Each automation source's points are contiguous in [`Flat::points`], in order.
//!
//! # Order of checks
//!
//! The first failing check is reported, in this order:
//! 1. Capacities, in the order of [`Cap`].
//! 2. Sources: zero rates in the given order, then duplicate ids.
//! 3. Lanes: non-finite defaults in the given order, then duplicate lane ids, then duplicate
//!    parameters.
//! 4. For each lane in order:
//!    - its regions in the given order;
//!    - overlaps;
//!    - its clips in the given order.
//! 5. Duplicate region and clip ids.
//! 6. Scenes: duplicate ids, then each scene's slots in order.
//!
//! Where several ids are duplicated, the smallest is reported. The same timeline always
//! gives the same error.

use std::ops::Range;

use crate::config::Caps;
use crate::error::{Cap, TimelineError};
use crate::model::{
    AudioSource, Curve, Lane, LaneId, LaneKind, ParamId, Point, RegionId, SceneId, Slot, Source,
    Timeline, Window,
};
use crate::time::{MAX_TICKS, Quantise, Ticks};

/// A contiguous run of indices into one of the flat arrays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Span {
    /// The first index.
    pub start: u32,
    /// One past the last index.
    pub end: u32,
}

impl Span {
    /// The span as a `usize` range, for slicing.
    pub(crate) fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// The installed content of a region or clip: what timing needs, nothing more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Content {
    /// Unwarped audio.
    Audio {
        /// The sound's native rate, in frames per second. Never zero.
        rate: u32,
        /// The window, in frames of the sound.
        window: Window<u64>,
    },
    /// Notes.
    Notes {
        /// The notes, in [`Flat::notes`].
        notes: Span,
        /// The window, in ticks of the content.
        window: Window<Ticks>,
    },
    /// Automation.
    Automation {
        /// The points, in [`Flat::points`]. Never empty.
        points: Span,
        /// The window, in ticks of the content.
        window: Window<Ticks>,
    },
}

/// An installed region or clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FlatRegion {
    /// Its id.
    pub id: RegionId,
    /// Its start on the timeline; 0 for a clip.
    pub start: Ticks,
    /// Its length. Always `Some` for a placed region; `None` for a clip that runs until
    /// stopped.
    pub length: Option<Ticks>,
    /// The application's content version.
    pub version: u32,
    /// What it plays.
    pub content: Content,
}

impl FlatRegion {
    /// The tick after its last tick, relative to `start`'s origin.
    ///
    /// For a clip without a length this is beyond every accepted position.
    pub(crate) fn end_tick(&self) -> Ticks {
        self.start + self.length.unwrap_or(MAX_TICKS + 1)
    }
}

/// An installed note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlatNote {
    /// Its id.
    pub id: crate::model::NoteId,
    /// Its start in content ticks.
    pub start: Ticks,
    /// Its own end in content ticks, before any truncation.
    pub end: Ticks,
    /// Its key.
    pub key: u8,
    /// Its velocity.
    pub velocity: u16,
}

/// An installed lane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FlatLane {
    /// Its id.
    pub id: LaneId,
    /// Its kind.
    pub kind: LaneKind,
    /// Its placed regions, in [`Flat::regions`], sorted by start.
    pub regions: Span,
    /// Its clips, in [`Flat::clips`], sorted by id.
    pub clips: Span,
}

/// An installed scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlatScene {
    /// Its slots, in [`Flat::slots`], in the application's order.
    pub slots: Span,
    /// When it launches and stops.
    pub quantise: Quantise,
}

/// An installed scene slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlatSlot {
    /// The lane's index in [`Flat::lanes`].
    pub lane: u32,
    /// The clip to launch, as an index in [`Flat::clips`], or `None` to stop the lane.
    pub clip: Option<u32>,
}

/// A validated timeline in flat, preallocated arrays.
#[derive(Clone, Debug)]
pub(crate) struct Flat {
    /// The capacities every array was sized from.
    caps: Caps,
    /// Lanes, in the application's order.
    pub lanes: Vec<FlatLane>,
    /// Placed regions, grouped by lane.
    pub regions: Vec<FlatRegion>,
    /// Clips, grouped by lane.
    pub clips: Vec<FlatRegion>,
    /// Notes, grouped by source.
    pub notes: Vec<FlatNote>,
    /// For each note, the latest end of any note from its source's first note up to it.
    pub note_reach: Vec<Ticks>,
    /// Automation points, grouped by source.
    pub points: Vec<Point>,
    /// Scenes, in the application's order.
    pub scenes: Vec<FlatScene>,
    /// Scene slots, grouped by scene.
    pub slots: Vec<FlatSlot>,
    /// Audio sources, sorted by id.
    sources: Vec<AudioSource>,
    /// Lane ids with their indices, sorted by id.
    lane_ids: Vec<(LaneId, u32)>,
    /// Region and clip ids, sorted, for the duplicate check.
    region_ids: Vec<RegionId>,
    /// Automated parameters, sorted, for the duplicate check.
    params: Vec<ParamId>,
    /// Scene ids with their indices, sorted by id.
    scene_ids: Vec<(SceneId, u32)>,
    /// Scratch for per-source and per-scene duplicate checks.
    scratch: Vec<u32>,
}

impl Flat {
    /// An empty timeline, with every array allocated from `caps`.
    pub(crate) fn new(caps: &Caps) -> Self {
        Self {
            caps: *caps,
            lanes: Vec::with_capacity(caps.lanes),
            regions: Vec::with_capacity(caps.regions),
            clips: Vec::with_capacity(caps.clips),
            notes: Vec::with_capacity(caps.notes),
            note_reach: Vec::with_capacity(caps.notes),
            points: Vec::with_capacity(caps.points),
            scenes: Vec::with_capacity(caps.scenes),
            slots: Vec::with_capacity(caps.slots),
            sources: Vec::with_capacity(caps.sources),
            lane_ids: Vec::with_capacity(caps.lanes),
            region_ids: Vec::with_capacity(caps.regions + caps.clips),
            params: Vec::with_capacity(caps.lanes),
            scene_ids: Vec::with_capacity(caps.scenes),
            scratch: Vec::with_capacity(caps.notes.max(caps.slots)),
        }
    }

    /// Validates `tl` and installs it, replacing whatever this held. Never allocates.
    ///
    /// # Errors
    ///
    /// The first failing check, in the order given in the module documentation. On error
    /// this `Flat` is partly filled and must not be used until a later load succeeds.
    pub(crate) fn load(&mut self, tl: &Timeline) -> Result<(), TimelineError> {
        self.check_caps(tl)?;
        self.clear();
        self.load_sources(tl)?;
        self.load_lanes(tl)?;
        self.index_regions()?;
        self.load_scenes(tl)
    }

    /// The index of the lane with this id.
    pub(crate) fn find_lane(&self, id: LaneId) -> Option<usize> {
        self.lane_ids
            .binary_search_by_key(&id, |&(l, _)| l)
            .ok()
            .map(|k| self.lane_ids[k].1 as usize)
    }

    /// The index in [`Flat::clips`] of the lane's clip with this id.
    pub(crate) fn find_clip(&self, lane: usize, id: RegionId) -> Option<usize> {
        let span = self.lanes[lane].clips;
        self.clips[span.range()]
            .binary_search_by_key(&id, |c| c.id)
            .ok()
            .map(|k| span.start as usize + k)
    }

    /// The index of the scene with this id.
    pub(crate) fn find_scene(&self, id: SceneId) -> Option<usize> {
        self.scene_ids
            .binary_search_by_key(&id, |&(s, _)| s)
            .ok()
            .map(|k| self.scene_ids[k].1 as usize)
    }

    /// The index in [`Flat::regions`] of the lane's first placed region ending after `t`.
    ///
    /// If none does, the result is the end of the lane's span. The region found contains
    /// `t` exactly when its start is at or before `t`.
    pub(crate) fn placed_from(&self, lane: usize, t: Ticks) -> usize {
        let span = self.lanes[lane].regions;
        span.start as usize + self.regions[span.range()].partition_point(|r| r.end_tick() <= t)
    }

    /// The index in [`Flat::notes`] of the first note of `span` starting at or after `from`.
    pub(crate) fn notes_from(&self, span: Span, from: Ticks) -> usize {
        span.start as usize + self.notes[span.range()].partition_point(|n| n.start < from)
    }

    /// Calls `f` with the index of each note of `span` that starts in `[from, at)` and whose
    /// own end is after `at`, in increasing index order.
    ///
    /// Truncation by a pass, a region or the transport is the caller's business.
    ///
    /// Cost: O(log n + candidates). Notes before the first prefix-maximum end above `at` all
    /// end at or before it, so they are skipped by binary search.
    #[cfg(test)]
    pub(crate) fn held_notes(&self, span: Span, from: Ticks, at: Ticks, mut f: impl FnMut(usize)) {
        let notes = &self.notes[span.range()];
        let reach = &self.note_reach[span.range()];
        let hi = notes.partition_point(|n| n.start < at);
        let by_start = notes[..hi].partition_point(|n| n.start < from);
        let by_reach = reach[..hi].partition_point(|&e| e <= at);
        let lo = by_start.max(by_reach);
        for (k, n) in notes.iter().enumerate().take(hi).skip(lo) {
            if n.end > at {
                f(span.start as usize + k);
            }
        }
    }

    /// Empties every array, keeping the allocations.
    fn clear(&mut self) {
        self.lanes.clear();
        self.regions.clear();
        self.clips.clear();
        self.notes.clear();
        self.note_reach.clear();
        self.points.clear();
        self.scenes.clear();
        self.slots.clear();
        self.sources.clear();
        self.lane_ids.clear();
        self.region_ids.clear();
        self.params.clear();
        self.scene_ids.clear();
        self.scratch.clear();
    }

    /// Refuses a timeline that holds more of anything than the capacities.
    fn check_caps(&self, tl: &Timeline) -> Result<(), TimelineError> {
        let need = Caps::fitting(tl);
        let c = &self.caps;
        let pairs = [
            (Cap::Lanes, c.lanes, tl.lanes.len()),
            (Cap::Regions, c.regions, need.regions),
            (Cap::Clips, c.clips, need.clips),
            (Cap::Notes, c.notes, need.notes),
            (Cap::Points, c.points, need.points),
            (Cap::Scenes, c.scenes, need.scenes),
            (Cap::Slots, c.slots, need.slots),
            (Cap::Sources, c.sources, need.sources),
        ];
        for (cap, max, got) in pairs {
            if got > max {
                return Err(TimelineError::OverCap { cap, max, got });
            }
        }
        Ok(())
    }

    /// Copies the audio sources, sorted by id.
    fn load_sources(&mut self, tl: &Timeline) -> Result<(), TimelineError> {
        for s in &tl.sources {
            if s.sample_rate == 0 {
                return Err(TimelineError::ZeroSampleRate(s.id));
            }
            self.sources.push(*s);
        }
        self.sources.sort_unstable_by_key(|s| s.id);
        if let Some(w) = self.sources.windows(2).find(|w| w[0].id == w[1].id) {
            return Err(TimelineError::DuplicateSource(w[0].id));
        }
        Ok(())
    }

    /// Validates and copies every lane with its regions and clips.
    fn load_lanes(&mut self, tl: &Timeline) -> Result<(), TimelineError> {
        for (i, lane) in tl.lanes.iter().enumerate() {
            if let LaneKind::Automation { param, default } = lane.kind {
                if !default.is_finite() {
                    return Err(TimelineError::NonFiniteDefault(lane.id));
                }
                self.params.push(param);
            }
            self.lane_ids.push((lane.id, i as u32));
        }
        self.lane_ids.sort_unstable_by_key(|&(id, _)| id);
        if let Some(w) = self.lane_ids.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(TimelineError::DuplicateLane(w[0].0));
        }
        self.params.sort_unstable();
        if let Some(w) = self.params.windows(2).find(|w| w[0] == w[1]) {
            return Err(TimelineError::DuplicateParam(w[0]));
        }

        for lane in &tl.lanes {
            let regions = self.load_placed(lane)?;
            let clips = self.load_clips(lane)?;
            self.lanes.push(FlatLane {
                id: lane.id,
                kind: lane.kind,
                regions,
                clips,
            });
        }
        Ok(())
    }

    /// Validates and copies a lane's placed regions, sorts them and refuses overlaps.
    fn load_placed(&mut self, lane: &Lane) -> Result<Span, TimelineError> {
        let start = self.regions.len() as u32;
        for r in &lane.regions {
            if r.start < 0 {
                return Err(TimelineError::NegativeStart { region: r.id });
            }
            if r.length <= 0 {
                return Err(TimelineError::NonPositiveLength { region: r.id });
            }
            if r.start > MAX_TICKS || r.length > MAX_TICKS || r.start + r.length > MAX_TICKS {
                return Err(TimelineError::TooLarge { region: r.id });
            }
            let content = self.load_content(lane, r.id, &r.source)?;
            self.regions.push(FlatRegion {
                id: r.id,
                start: r.start,
                length: Some(r.length),
                version: r.version,
                content,
            });
        }
        let span = Span {
            start,
            end: self.regions.len() as u32,
        };
        let placed = &mut self.regions[span.range()];
        placed.sort_unstable_by_key(|r| (r.start, r.id));
        if let Some(w) = placed.windows(2).find(|w| w[0].end_tick() > w[1].start) {
            return Err(TimelineError::OverlappingRegions {
                lane: lane.id,
                first: w[0].id,
                second: w[1].id,
            });
        }
        Ok(span)
    }

    /// Validates and copies a lane's clips, sorted by id.
    fn load_clips(&mut self, lane: &Lane) -> Result<Span, TimelineError> {
        let start = self.clips.len() as u32;
        for c in &lane.clips {
            if let Some(length) = c.length {
                if length <= 0 {
                    return Err(TimelineError::NonPositiveLength { region: c.id });
                }
                if length > MAX_TICKS {
                    return Err(TimelineError::TooLarge { region: c.id });
                }
            }
            let content = self.load_content(lane, c.id, &c.source)?;
            self.clips.push(FlatRegion {
                id: c.id,
                start: 0,
                length: c.length,
                version: c.version,
                content,
            });
        }
        let span = Span {
            start,
            end: self.clips.len() as u32,
        };
        self.clips[span.range()].sort_unstable_by_key(|c| c.id);
        Ok(span)
    }

    /// Validates one source against its lane's kind, and copies its notes or points.
    fn load_content(
        &mut self,
        lane: &Lane,
        region: RegionId,
        source: &Source,
    ) -> Result<Content, TimelineError> {
        match (lane.kind, source) {
            (LaneKind::Audio, Source::Audio { id, window }) => {
                let Ok(k) = self.sources.binary_search_by_key(id, |s| s.id) else {
                    return Err(TimelineError::UnknownAudio { region, audio: *id });
                };
                let sound = self.sources[k];
                if sound.frames > MAX_TICKS as u64 {
                    return Err(TimelineError::TooLarge { region });
                }
                check_window(region, window, 0, sound.frames)?;
                Ok(Content::Audio {
                    rate: sound.sample_rate,
                    window: *window,
                })
            }
            (LaneKind::Notes, Source::Notes { notes, len, window }) => {
                check_len(region, *len)?;
                check_window(region, window, 0, *len)?;
                let span = self.load_notes(region, notes, *len)?;
                Ok(Content::Notes {
                    notes: span,
                    window: *window,
                })
            }
            (
                LaneKind::Automation { .. },
                Source::Automation {
                    points,
                    len,
                    window,
                },
            ) => {
                check_len(region, *len)?;
                check_window(region, window, 0, *len)?;
                let span = self.load_points(region, points, *len)?;
                Ok(Content::Automation {
                    points: span,
                    window: *window,
                })
            }
            _ => Err(TimelineError::KindMismatch {
                lane: lane.id,
                region,
            }),
        }
    }

    /// Validates and copies one source's notes, sorted, with their prefix-maximum ends.
    fn load_notes(
        &mut self,
        region: RegionId,
        notes: &[crate::model::Note],
        len: Ticks,
    ) -> Result<Span, TimelineError> {
        let start = self.notes.len() as u32;
        debug_assert_eq!(self.note_reach.len(), self.notes.len());
        for n in notes {
            if n.key > 127 {
                return Err(TimelineError::KeyOutOfRange { region, note: n.id });
            }
            if n.length <= 0 {
                return Err(TimelineError::NonPositiveNoteLength { region, note: n.id });
            }
            if n.start < 0 || n.start >= len {
                return Err(TimelineError::NoteOutsideContent { region, note: n.id });
            }
            if n.length > MAX_TICKS {
                return Err(TimelineError::TooLarge { region });
            }
            self.notes.push(FlatNote {
                id: n.id,
                start: n.start,
                end: n.start + n.length,
                key: n.key,
                velocity: n.velocity,
            });
        }
        let span = Span {
            start,
            end: self.notes.len() as u32,
        };

        self.scratch.clear();
        self.scratch
            .extend(self.notes[span.range()].iter().map(|n| n.id.0));
        self.scratch.sort_unstable();
        if let Some(w) = self.scratch.windows(2).find(|w| w[0] == w[1]) {
            return Err(TimelineError::DuplicateNote {
                region,
                note: crate::model::NoteId(w[0]),
            });
        }

        self.notes[span.range()].sort_unstable_by_key(|n| (n.start, n.id));
        let mut reach = Ticks::MIN;
        for k in span.range() {
            reach = reach.max(self.notes[k].end);
            self.note_reach.push(reach);
        }
        Ok(span)
    }

    /// Validates and copies one source's automation points.
    fn load_points(
        &mut self,
        region: RegionId,
        points: &[Point],
        len: Ticks,
    ) -> Result<Span, TimelineError> {
        if points.is_empty() {
            return Err(TimelineError::NoPoints { region });
        }
        for (index, p) in points.iter().enumerate() {
            if index > 0 && p.at <= points[index - 1].at {
                return Err(TimelineError::PointsUnsorted { region, index });
            }
            if p.at < 0 || p.at > len {
                return Err(TimelineError::PointOutsideContent { region, index });
            }
            if !p.value.is_finite() {
                return Err(TimelineError::NonFiniteValue { region, index });
            }
        }
        for (index, w) in points.windows(2).enumerate() {
            let (a, b) = (w[0].value, w[1].value);
            let same_sign = a != 0.0 && b != 0.0 && (a > 0.0) == (b > 0.0);
            if w[0].curve == Curve::Exponential && !same_sign {
                return Err(TimelineError::ExponentialThroughZero { region, index });
            }
        }
        let start = self.points.len() as u32;
        self.points.extend_from_slice(points);
        Ok(Span {
            start,
            end: self.points.len() as u32,
        })
    }

    /// Refuses a region or clip id used twice.
    fn index_regions(&mut self) -> Result<(), TimelineError> {
        self.region_ids.extend(self.regions.iter().map(|r| r.id));
        self.region_ids.extend(self.clips.iter().map(|c| c.id));
        self.region_ids.sort_unstable();
        if let Some(w) = self.region_ids.windows(2).find(|w| w[0] == w[1]) {
            return Err(TimelineError::DuplicateRegion(w[0]));
        }
        Ok(())
    }

    /// Validates and copies the scenes.
    fn load_scenes(&mut self, tl: &Timeline) -> Result<(), TimelineError> {
        for (i, s) in tl.scenes.iter().enumerate() {
            self.scene_ids.push((s.id, i as u32));
        }
        self.scene_ids.sort_unstable_by_key(|&(id, _)| id);
        if let Some(w) = self.scene_ids.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(TimelineError::DuplicateScene(w[0].0));
        }

        for s in &tl.scenes {
            let start = self.slots.len() as u32;
            for &(lane_id, slot) in &s.slots {
                let Some(lane) = self.find_lane(lane_id) else {
                    return Err(TimelineError::UnknownLane {
                        scene: s.id,
                        lane: lane_id,
                    });
                };
                let clip = match slot {
                    Slot::Stop => None,
                    Slot::Play(id) => match self.find_clip(lane, id) {
                        Some(c) => Some(c as u32),
                        None => {
                            return Err(TimelineError::UnknownClip {
                                scene: s.id,
                                clip: id,
                            });
                        }
                    },
                };
                self.slots.push(FlatSlot {
                    lane: lane as u32,
                    clip,
                });
            }
            let span = Span {
                start,
                end: self.slots.len() as u32,
            };

            self.scratch.clear();
            self.scratch
                .extend(self.slots[span.range()].iter().map(|s| s.lane));
            self.scratch.sort_unstable();
            if let Some(w) = self.scratch.windows(2).find(|w| w[0] == w[1]) {
                return Err(TimelineError::DuplicateSlot {
                    scene: s.id,
                    lane: self.lanes[w[0] as usize].id,
                });
            }

            self.scenes.push(FlatScene {
                slots: span,
                quantise: s.quantise,
            });
        }
        Ok(())
    }

    /// Every array's capacity, to check that loading never grows one.
    #[cfg(test)]
    fn capacities(&self) -> [usize; 14] {
        [
            self.lanes.capacity(),
            self.regions.capacity(),
            self.clips.capacity(),
            self.notes.capacity(),
            self.note_reach.capacity(),
            self.points.capacity(),
            self.scenes.capacity(),
            self.slots.capacity(),
            self.sources.capacity(),
            self.lane_ids.capacity(),
            self.region_ids.capacity(),
            self.params.capacity(),
            self.scene_ids.capacity(),
            self.scratch.capacity(),
        ]
    }
}

/// Refuses a content length that is not positive or is too large.
fn check_len(region: RegionId, len: Ticks) -> Result<(), TimelineError> {
    if len <= 0 {
        return Err(TimelineError::NonPositiveContentLength { region });
    }
    if len > MAX_TICKS {
        return Err(TimelineError::TooLarge { region });
    }
    Ok(())
}

/// Checks a window against a source of length `len`, starting at `zero`.
///
/// The rules:
/// - the offset must lie in `[zero, len)`;
/// - a loop must be non-empty and lie in `[zero, len]`;
/// - the offset must be before the loop's end.
fn check_window<T: Copy + Ord>(
    region: RegionId,
    window: &Window<T>,
    zero: T,
    len: T,
) -> Result<(), TimelineError> {
    if window.offset < zero || window.offset >= len {
        return Err(TimelineError::OffsetOutsideSource { region });
    }
    if let Some(l) = window.looping {
        if l.start >= l.end {
            return Err(TimelineError::EmptyLoop { region });
        }
        if l.start < zero || l.end > len {
            return Err(TimelineError::LoopOutsideSource { region });
        }
        if window.offset >= l.end {
            return Err(TimelineError::OffsetPastLoopEnd { region });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AudioId, Clip, Note, NoteId, Region, Scene};
    use crate::time::Grid;

    fn note_region(id: u32, start: Ticks, length: Ticks, notes: Vec<Note>, len: Ticks) -> Region {
        Region::new(
            RegionId(id),
            start,
            length,
            Source::Notes {
                notes,
                len,
                window: Window::at(0),
            },
        )
    }

    fn note(id: u32, start: Ticks, length: Ticks) -> Note {
        Note::new(NoteId(id), start, length, 60, 100)
    }

    fn one_lane(regions: Vec<Region>) -> Timeline {
        let mut lane = Lane::new(LaneId(1), LaneKind::Notes);
        lane.regions = regions;
        Timeline {
            lanes: vec![lane],
            ..Timeline::default()
        }
    }

    fn load(tl: &Timeline) -> Result<Flat, TimelineError> {
        let mut flat = Flat::new(&Caps::fitting(tl));
        flat.load(tl).map(|()| flat)
    }

    #[test]
    fn regions_and_notes_are_sorted() {
        let tl = one_lane(vec![
            note_region(2, 500, 100, vec![note(1, 0, 10)], 100),
            note_region(
                1,
                0,
                400,
                vec![note(5, 30, 10), note(3, 10, 50), note(4, 10, 5)],
                400,
            ),
        ]);
        let flat = load(&tl).expect("valid");
        let ids: Vec<u32> = flat.regions.iter().map(|r| r.id.0).collect();
        assert_eq!(ids, [1, 2]);
        let Content::Notes { notes, .. } = flat.regions[0].content else {
            panic!("notes expected");
        };
        let order: Vec<u32> = flat.notes[notes.range()].iter().map(|n| n.id.0).collect();
        assert_eq!(order, [3, 4, 5]);
        assert_eq!(&flat.note_reach[notes.range()], &[60, 60, 60]);
        assert_eq!(flat.placed_from(0, 0), 0);
        assert_eq!(flat.placed_from(0, 400), 1);
        assert_eq!(flat.placed_from(0, 600), 2);
    }

    #[test]
    fn overlaps_are_refused_in_any_order_and_abutting_is_fine() {
        let a = note_region(1, 0, 100, vec![], 100);
        let b = note_region(2, 50, 100, vec![], 100);
        let want = Err(TimelineError::OverlappingRegions {
            lane: LaneId(1),
            first: RegionId(1),
            second: RegionId(2),
        });
        assert_eq!(
            load(&one_lane(vec![a.clone(), b.clone()])).map(|_| ()),
            want
        );
        assert_eq!(load(&one_lane(vec![b, a.clone()])).map(|_| ()), want);
        let c = note_region(3, 100, 100, vec![], 100);
        assert!(load(&one_lane(vec![c, a])).is_ok());
    }

    #[test]
    fn over_cap_is_refused() {
        let tl = one_lane(vec![note_region(
            1,
            0,
            100,
            vec![note(1, 0, 1), note(2, 1, 1)],
            100,
        )]);
        let mut caps = Caps::fitting(&tl);
        caps.notes = 1;
        let mut flat = Flat::new(&caps);
        assert_eq!(
            flat.load(&tl),
            Err(TimelineError::OverCap {
                cap: Cap::Notes,
                max: 1,
                got: 2
            })
        );
    }

    #[test]
    fn bad_windows_are_refused() {
        let with = |window: Window<Ticks>| {
            let r = Region::new(
                RegionId(1),
                0,
                10,
                Source::Notes {
                    notes: vec![],
                    len: 100,
                    window,
                },
            );
            load(&one_lane(vec![r])).map(|_| ())
        };
        let region = RegionId(1);
        assert_eq!(
            with(Window::at(100)),
            Err(TimelineError::OffsetOutsideSource { region })
        );
        assert_eq!(
            with(Window::at(-1)),
            Err(TimelineError::OffsetOutsideSource { region })
        );
        assert_eq!(
            with(Window::looped(10, 50, 50)),
            Err(TimelineError::EmptyLoop { region })
        );
        assert_eq!(
            with(Window::looped(10, 50, 120)),
            Err(TimelineError::LoopOutsideSource { region })
        );
        assert_eq!(
            with(Window::looped(60, 0, 50)),
            Err(TimelineError::OffsetPastLoopEnd { region })
        );
        assert!(with(Window::looped(5, 10, 50)).is_ok());
    }

    #[test]
    fn bad_regions_and_notes_are_refused() {
        let region = RegionId(1);
        let r = |start, length| load(&one_lane(vec![note_region(1, start, length, vec![], 10)]));
        assert_eq!(
            r(-1, 5).map(|_| ()),
            Err(TimelineError::NegativeStart { region })
        );
        assert_eq!(
            r(0, 0).map(|_| ()),
            Err(TimelineError::NonPositiveLength { region })
        );
        assert_eq!(
            r(MAX_TICKS, 1).map(|_| ()),
            Err(TimelineError::TooLarge { region })
        );
        let n = |n: Note| load(&one_lane(vec![note_region(1, 0, 5, vec![n], 10)])).map(|_| ());
        let id = NoteId(1);
        assert_eq!(
            n(Note::new(id, 0, 1, 128, 0)),
            Err(TimelineError::KeyOutOfRange { region, note: id })
        );
        assert_eq!(
            n(note(1, 0, 0)),
            Err(TimelineError::NonPositiveNoteLength { region, note: id })
        );
        assert_eq!(
            n(note(1, 10, 1)),
            Err(TimelineError::NoteOutsideContent { region, note: id })
        );
        let dup = load(&one_lane(vec![note_region(
            1,
            0,
            5,
            vec![note(7, 0, 1), note(7, 2, 1)],
            10,
        )]));
        assert_eq!(
            dup.map(|_| ()),
            Err(TimelineError::DuplicateNote {
                region,
                note: NoteId(7)
            })
        );
    }

    #[test]
    fn automation_is_checked() {
        let lane = |points: Vec<Point>, default: f32| {
            let r = Region::new(
                RegionId(1),
                0,
                10,
                Source::Automation {
                    points,
                    len: 100,
                    window: Window::at(0),
                },
            );
            let lane = Lane::new(
                LaneId(1),
                LaneKind::Automation {
                    param: ParamId(1),
                    default,
                },
            )
            .with_region(r);
            load(&Timeline {
                lanes: vec![lane],
                ..Timeline::default()
            })
            .map(|_| ())
        };
        let region = RegionId(1);
        let p = Point::new;
        assert_eq!(lane(vec![], 0.0), Err(TimelineError::NoPoints { region }));
        assert_eq!(
            lane(vec![p(5, 1.0, Curve::Hold), p(5, 2.0, Curve::Hold)], 0.0),
            Err(TimelineError::PointsUnsorted { region, index: 1 })
        );
        assert_eq!(
            lane(vec![p(101, 1.0, Curve::Hold)], 0.0),
            Err(TimelineError::PointOutsideContent { region, index: 0 })
        );
        assert_eq!(
            lane(vec![p(0, f32::NAN, Curve::Hold)], 0.0),
            Err(TimelineError::NonFiniteValue { region, index: 0 })
        );
        assert_eq!(
            lane(
                vec![p(0, 1.0, Curve::Exponential), p(9, -1.0, Curve::Hold)],
                0.0
            ),
            Err(TimelineError::ExponentialThroughZero { region, index: 0 })
        );
        assert_eq!(
            lane(vec![p(0, 1.0, Curve::Hold)], f32::INFINITY),
            Err(TimelineError::NonFiniteDefault(LaneId(1)))
        );
        assert!(
            lane(
                vec![
                    p(0, 1.0, Curve::Exponential),
                    p(100, 8.0, Curve::Exponential)
                ],
                0.0
            )
            .is_ok()
        );
    }

    #[test]
    fn kinds_ids_audio_and_scenes_are_checked() {
        let audio_region = Region::new(
            RegionId(1),
            0,
            10,
            Source::Audio {
                id: AudioId(4),
                window: Window::at(0),
            },
        );
        let mismatch = one_lane(vec![audio_region.clone()]);
        assert_eq!(
            load(&mismatch).map(|_| ()),
            Err(TimelineError::KindMismatch {
                lane: LaneId(1),
                region: RegionId(1)
            })
        );

        let mut tl = Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Audio).with_region(audio_region)],
            ..Timeline::default()
        };
        assert_eq!(
            load(&tl).map(|_| ()),
            Err(TimelineError::UnknownAudio {
                region: RegionId(1),
                audio: AudioId(4)
            })
        );
        tl.sources.push(AudioSource {
            id: AudioId(4),
            frames: 1000,
            sample_rate: 44_100,
        });
        let flat = load(&tl).expect("valid");
        assert_eq!(
            flat.regions[0].content,
            Content::Audio {
                rate: 44_100,
                window: Window::at(0)
            }
        );

        let clip = Clip::new(
            RegionId(1),
            None,
            Source::Audio {
                id: AudioId(4),
                window: Window::at(0),
            },
        );
        tl.lanes[0].clips.push(clip);
        assert_eq!(
            load(&tl).map(|_| ()),
            Err(TimelineError::DuplicateRegion(RegionId(1)))
        );
        tl.lanes[0].clips[0].id = RegionId(2);

        tl.scenes.push(Scene {
            id: SceneId(1),
            slots: vec![(LaneId(1), Slot::Play(RegionId(1)))],
            quantise: Quantise::Grid(Grid::Bar),
        });
        assert_eq!(
            load(&tl).map(|_| ()),
            Err(TimelineError::UnknownClip {
                scene: SceneId(1),
                clip: RegionId(1)
            })
        );
        tl.scenes[0].slots = vec![
            (LaneId(1), Slot::Play(RegionId(2))),
            (LaneId(1), Slot::Stop),
        ];
        assert_eq!(
            load(&tl).map(|_| ()),
            Err(TimelineError::DuplicateSlot {
                scene: SceneId(1),
                lane: LaneId(1)
            })
        );
        tl.scenes[0].slots.pop();
        let flat = load(&tl).expect("valid");
        assert_eq!(flat.find_scene(SceneId(1)), Some(0));
        assert_eq!(flat.find_lane(LaneId(1)), Some(0));
        assert_eq!(flat.find_clip(0, RegionId(2)), Some(0));
        assert_eq!(
            flat.slots[0],
            FlatSlot {
                lane: 0,
                clip: Some(0)
            }
        );
    }

    #[test]
    fn held_notes_matches_brute_force() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((x >> 33) % m) as Ticks
        };
        let notes: Vec<Note> = (0..300)
            .map(|i| note(i, next(1000), 1 + next(300)))
            .collect();
        let flat = load(&one_lane(vec![note_region(1, 0, 1000, notes, 1000)])).expect("valid");
        let Content::Notes { notes: span, .. } = flat.regions[0].content else {
            panic!("notes expected");
        };
        for _ in 0..2000 {
            let at = next(1400);
            let from = next(1000).min(at);
            let mut got = Vec::new();
            flat.held_notes(span, from, at, |k| got.push(k));
            let want: Vec<usize> = span
                .range()
                .filter(|&k| {
                    let n = flat.notes[k];
                    from <= n.start && n.start < at && n.end > at
                })
                .collect();
            assert_eq!(got, want, "from {from} at {at}");
            let first = flat.notes_from(span, from);
            assert!(
                flat.notes[span.range()][..first - span.start as usize]
                    .iter()
                    .all(|n| n.start < from)
            );
        }
    }

    #[test]
    fn loading_never_grows_an_array() {
        let tl = one_lane(vec![
            note_region(1, 0, 100, vec![note(1, 0, 10), note(2, 5, 10)], 100),
            note_region(2, 100, 100, vec![note(1, 0, 10)], 100),
        ]);
        let mut flat = Flat::new(&Caps::fitting(&tl));
        let before = flat.capacities();
        flat.load(&tl).expect("valid");
        flat.load(&tl).expect("valid again");
        assert_eq!(flat.capacities(), before);
    }
}
