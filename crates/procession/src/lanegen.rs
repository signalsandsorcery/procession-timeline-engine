//! Per-lane event generators, and the merge that orders their events.
//!
//! # Between boundaries
//!
//! A *boundary* is a play, a stop, a seek, a loop jump, a spliced change or a launch. The
//! burst at a boundary (see [`crate::snapshot::Burst`]) takes the graph to the state at that
//! position. From then until the next boundary, every lane runs on its own and its events
//! are merged here.
//!
//! # A lane's generator
//!
//! A generator yields its lane's events in order. It keeps:
//! - the sounding region with its inner pass, and for audio its next wrap;
//! - a cursor on the current pass's notes;
//! - a min-heap of pending note offs;
//! - the next region to start, or the pending start of a launched clip;
//! - the lane clock at which the next automation value is due.
//!
//! Each step it takes the earliest of its candidates: a note off, the region's stop, a loop
//! wrap, a region start, an automation value or a note on.
//!
//! It follows the same rules as [`crate::snapshot`]: the inner passes and the note rule of
//! [`crate::geometry`], and the automation runs of [`crate::snapshot::param_run`]. So
//! seeding from a snapshot anywhere and continuing gives the same events as playing through.
//!
//! # Order
//!
//! Events are ordered by [`Key`]: frame, then tick, then kind ([`Rank`]), then lane index
//! (the application's order), then region id, then note id.
//!
//! - A tick event's frame never decreases with its tick.
//! - An audio wrap falls on a whole output frame between ticks. Its tick is the least tick
//!   sounding at or after that frame.
//!
//! So ordering by frame first is the same as ordering by tick first.
//!
//! # Merge
//!
//! The lanes are merged with a tournament tree of losers (Knuth, *TAOCP* vol. 3, §5.4.1).
//! - Taking the next event costs one comparison per level, along one leaf-to-root path.
//! - Two lanes never tie, because their lane indices differ. So the tree compares only a
//!   compact copy of each key: frame, tick, rank and lane.
//! - Any correct priority queue gives the same order, so this choice does not affect the
//!   stream.
//!
//! # Stopping
//!
//! [`Gens::emit`] stops before the first event its [`Stop`] does not admit.
//! - [`Stop::until`] admits events whose frame is before a frame.
//! - [`Stop::before`] admits the events before a boundary at a whole tick. These are the
//!   events of earlier ticks, and audio wraps at earlier frames.
//!
//! The events at the boundary's tick are left to the burst and to the generators seeded
//! after it.
//!
//! # Memory
//!
//! Everything is allocated in [`Gens::new`] from [`Caps`].
//!
//! The pending note offs of all lanes share one array of [`Caps::notes`] entries. Seeding
//! gives each lane a slice as long as the largest note source on that lane.
//!
//! That is enough: a lane sounds one region at a time, and a note is ended at the end of the
//! pass it started in. So no note is held twice at once.

use std::cell::Cell;
use std::cmp::Ordering;

use crate::config::Caps;
use crate::event::{Body, Cause, Event, Plan, SourcePos};
use crate::flat::{Content, Flat, FlatLane, FlatRegion, Span};
use crate::geometry::{AudioGeom, InnerPass, TickGeom};
use crate::model::{Generation, LaneId, LaneKind, NoteId, ParamId, RegionId};
use crate::snapshot::{self, LaneMode, RegionRef, Snapshot, View};
use crate::time::{Frame, Ticks, TimeMap};
use crate::transport::{Pass, Position};

/// The kind of a timeline event, in the order kinds take within one tick.
///
/// Within a tick, things end before things begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Rank {
    /// [`Body::NoteOff`].
    NoteOff,
    /// [`Body::RegionStop`].
    RegionStop,
    /// [`Body::LoopWrap`].
    LoopWrap,
    /// [`Body::RegionStart`].
    RegionStart,
    /// [`Body::Param`].
    Param,
    /// [`Body::NoteOn`].
    NoteOn,
}

/// Where an event lies in the stream. Events are emitted in increasing key order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Key {
    /// The output frame.
    pub frame: Frame,
    /// The timeline tick in the current pass. For an audio wrap, the least tick sounding at
    /// or after its frame.
    pub tick: Ticks,
    /// The event's kind.
    pub rank: Rank,
    /// The lane's index in [`Flat::lanes`].
    pub lane: u32,
    /// The region's id, or 0 for an automation value.
    pub region: u32,
    /// The note's id, or 0 for an event that is not a note.
    pub note: u32,
}

/// How far [`Gens::emit`] may go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stop {
    frame: Frame,
    tick: Option<Ticks>,
}

impl Stop {
    /// Admits events whose frame is before `frame`.
    pub(crate) const fn until(frame: Frame) -> Self {
        Self { frame, tick: None }
    }

    /// Admits the events before a boundary at whole tick `tick` sounding at frame `frame`.
    ///
    /// Those are the events at earlier frames, and the events at `frame` of earlier ticks.
    pub(crate) const fn before(frame: Frame, tick: Ticks) -> Self {
        Self {
            frame,
            tick: Some(tick),
        }
    }

    /// The stricter of two limits.
    pub(crate) fn min(self, other: Self) -> Self {
        match self.frame.cmp(&other.frame) {
            Ordering::Less => self,
            Ordering::Greater => other,
            Ordering::Equal => match (self.tick, other.tick) {
                (None, _) => self,
                (_, None) => other,
                (Some(a), Some(b)) => {
                    if a <= b {
                        self
                    } else {
                        other
                    }
                }
            },
        }
    }

    /// Whether an event at `key` lies within the limit.
    fn admits(&self, key: &Key) -> bool {
        key.frame < self.frame
            || (key.frame == self.frame && self.tick.is_some_and(|t| key.tick < t))
    }
}

/// What one [`Gens::emit`] call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Emitted {
    /// How many events it appended.
    pub count: usize,
    /// `true` if it stopped because the plan was full, with admitted events left.
    pub full: bool,
}

/// A pending note off. Ordered by clock, then note id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Off {
    /// The lane clock at which it falls.
    clock: Ticks,
    /// The note's id.
    note: u32,
    /// Its region's id.
    region: u32,
}

/// An audio wrap, located on the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioWrap {
    /// Output frames since the region began, on the scale of [`AudioGeom`].
    d: Frame,
    /// The least tick of the current pass sounding at or after `frame`.
    tick: Ticks,
    /// The output frame.
    frame: Frame,
}

/// How the sounding region is positioned.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// Notes or automation.
    Ticks {
        /// The window.
        geom: TickGeom,
        /// The inner pass being played.
        ip: InnerPass,
        /// The notes, or an empty span for automation.
        notes: Span,
        /// The index in [`Flat::notes`] of the next note to consider in `ip`.
        next_note: u32,
    },
    /// Unwarped audio.
    Audio {
        /// The window.
        geom: AudioGeom,
        /// For a placed region, `F(start)` on the map's scale; 0 for a clip.
        zero: Frame,
        /// The next wrap, if the window loops.
        wrap: Option<AudioWrap>,
    },
}

/// The region sounding on a lane.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cur {
    /// The region or clip.
    region: FlatRegion,
    /// The lane clock at which it began.
    origin: Ticks,
    /// The lane clock at which it stops, or `None` for a clip that runs until stopped.
    end: Option<Ticks>,
    /// Its position in its source.
    shape: Shape,
}

/// What a lane does at its next event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Off,
    Stop,
    Wrap,
    Start,
    Param,
    On,
}

/// A lane's next event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Next {
    key: Key,
    action: Action,
    /// For [`Action::On`], the note's off relative to the region's origin, as computed when
    /// the candidate was chosen. Otherwise 0.
    aux: Ticks,
}

/// A tick-positioned candidate within one lane, before its frame is computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cand {
    clock: Ticks,
    rank: Rank,
    region: u32,
    note: u32,
    action: Action,
    /// As [`Next::aux`].
    aux: Ticks,
}

impl Cand {
    /// Within a lane, the clock orders like the tick, and so like the frame.
    fn order(&self) -> (Ticks, Rank, u32, u32) {
        (self.clock, self.rank, self.region, self.note)
    }
}

/// Keeps the earlier of `best` and `c`.
fn pick(best: &mut Option<Cand>, c: Cand) {
    if best.is_none_or(|b| c.order() < b.order()) {
        *best = Some(c);
    }
}

/// A lane's place in the merge.
///
/// This is its next event's [`Key`] without the region and note. Those never decide between
/// two lanes, because the lane indices already differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    frame: Frame,
    tick: Ticks,
    /// The rank in the high 32 bits, the lane index in the low 32.
    tie: u64,
}

impl Order {
    /// A lane with no next event. It is after every real event, because a real `tie` is
    /// below `u64::MAX`.
    const NONE: Self = Self {
        frame: Frame::MAX,
        tick: Ticks::MAX,
        tie: u64::MAX,
    };

    fn of(next: Option<Next>) -> Self {
        match next {
            Some(n) => Self {
                frame: n.key.frame,
                tick: n.key.tick,
                tie: ((n.key.rank as u64) << 32) | u64::from(n.key.lane),
            },
            None => Self::NONE,
        }
    }
}

/// Slots in [`Ctx`]'s tick-to-frame cache. A power of two.
const FRAME_SLOTS: usize = 16;

/// The cache slot of a tick. A multiplicative hash, because ticks on a musical grid share
/// their low bits.
fn frame_slot(tick: Ticks) -> usize {
    const SHIFT: u32 = 64 - FRAME_SLOTS.trailing_zeros();
    ((tick as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> SHIFT) as usize
}

/// What every generator step needs to see.
struct Ctx<'a, M: TimeMap + ?Sized> {
    flat: &'a Flat,
    map: &'a M,
    /// The transport pass being played.
    pass: Pass,
    /// `F(pass.from)`.
    base: Frame,
    /// Every lane's mode, for automation runs.
    modes: &'a [LaneMode],
    /// A small direct-mapped cache of [`Pass::frame_of`] on this pass and map.
    ///
    /// Lanes on a common grid ask for the same ticks one after another. The value is a pure
    /// function of the tick for the lifetime of the context, so a hit returns exactly what
    /// a call would.
    frames: [Cell<Option<(Ticks, Frame)>>; FRAME_SLOTS],
}

impl<'a, M: TimeMap + ?Sized> Ctx<'a, M> {
    fn new(flat: &'a Flat, map: &'a M, pass: Pass, base: Frame, modes: &'a [LaneMode]) -> Self {
        Self {
            flat,
            map,
            pass,
            base,
            modes,
            frames: [const { Cell::new(None) }; FRAME_SLOTS],
        }
    }

    /// The timeline tick of lane clock `clock` in the current pass.
    fn tick_of(&self, mode: LaneMode, clock: Ticks) -> Ticks {
        match mode {
            LaneMode::Clip { .. } => self
                .pass
                .from
                .saturating_add(clock.saturating_sub(self.pass.elapsed)),
            LaneMode::Arrangement | LaneMode::Stopped => clock,
        }
    }

    /// The output frame of `tick` in the current pass.
    fn frame_of(&self, tick: Ticks) -> Frame {
        let slot = &self.frames[frame_slot(tick)];
        if let Some((t, f)) = slot.get()
            && t == tick
        {
            return f;
        }
        let f = self.pass.frame_of(self.map, tick);
        slot.set(Some((tick, f)));
        f
    }

    /// Locates the wrap `d` frames after an audio region began.
    fn locate_wrap(&self, mode: LaneMode, zero: Frame, d: Frame) -> AudioWrap {
        let (frame, timeline) = match mode {
            LaneMode::Clip { frame: launch, .. } => {
                let frame = launch.saturating_add(d);
                let timeline = self
                    .base
                    .saturating_add(frame.saturating_sub(self.pass.frame));
                (frame, timeline)
            }
            LaneMode::Arrangement | LaneMode::Stopped => {
                let timeline = zero.saturating_add(d);
                let frame = self
                    .pass
                    .frame
                    .saturating_add(timeline.saturating_sub(self.base));
                (frame, timeline)
            }
        };
        AudioWrap {
            d,
            tick: self.map.tick_at_or_after(timeline).max(self.pass.from),
            frame,
        }
    }

    /// The shape of `region` at relative tick `r` and, for audio, `d` output frames after
    /// it began.
    fn shape(&self, mode: LaneMode, region: &FlatRegion, r: Ticks, d: Frame) -> Shape {
        match region.content {
            Content::Notes { notes, window } => {
                let geom = TickGeom::new(window);
                let ip = geom.pass_at(r);
                Shape::Ticks {
                    geom,
                    ip,
                    notes,
                    next_note: self.flat.notes_from(notes, ip.src_of(r)) as u32,
                }
            }
            Content::Automation { window, .. } => {
                let geom = TickGeom::new(window);
                Shape::Ticks {
                    geom,
                    ip: geom.pass_at(r),
                    notes: Span::default(),
                    next_note: 0,
                }
            }
            Content::Audio { rate, window } => {
                let geom = AudioGeom::new(window, rate, self.map.sample_rate());
                let zero = match mode {
                    LaneMode::Clip { .. } => 0,
                    LaneMode::Arrangement | LaneMode::Stopped => self.map.frame_at(region.start),
                };
                let wrap = geom
                    .next_wrap_after(d)
                    .map(|(_, dk)| self.locate_wrap(mode, zero, dk));
                Shape::Audio { geom, zero, wrap }
            }
        }
    }
}

/// The generator of one lane.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LaneGen {
    /// The lane's index in [`Flat::lanes`].
    index: u32,
    /// The lane's id.
    id: LaneId,
    /// The parameter, for an automation lane.
    param: Option<ParamId>,
    /// What the lane plays.
    mode: LaneMode,
    /// The sounding region.
    cur: Option<Cur>,
    /// Arrangement: the index in [`Flat::regions`] of the next region to start.
    next_region: u32,
    /// One past the lane's last placed region.
    region_end: u32,
    /// Clip mode: the clip has yet to start.
    clip_start: bool,
    /// Where the lane's off heap begins in the shared array.
    off_base: u32,
    /// How many offs the lane's slice holds.
    off_cap: u32,
    /// How many offs are pending.
    off_len: u32,
    /// The lane clock of the next automation value.
    param_until: Option<Ticks>,
    /// The next event.
    next: Option<Next>,
}

impl LaneGen {
    /// Adds a pending off.
    fn push_off(&mut self, offs: &mut [Off], off: Off) {
        let (base, len) = (self.off_base as usize, self.off_len as usize);
        debug_assert!(
            len < self.off_cap as usize,
            "more held notes than the lane's largest source"
        );
        if len >= self.off_cap as usize {
            return;
        }
        offs[base + len] = off;
        self.off_len += 1;
        sift_up(&mut offs[base..=base + len], len, |a, b| a < b);
    }

    /// Removes and returns the earliest pending off. There must be one.
    fn pop_off(&mut self, offs: &mut [Off]) -> Off {
        let (base, len) = (self.off_base as usize, self.off_len as usize);
        let heap = &mut offs[base..base + len];
        let top = heap[0];
        heap[0] = heap[len - 1];
        self.off_len -= 1;
        sift_down(&mut heap[..len - 1], 0, |a, b| a < b);
        top
    }

    /// The lane's next event, from its candidates.
    fn compute_next<M: TimeMap + ?Sized>(&self, ctx: &Ctx<'_, M>, offs: &[Off]) -> Option<Next> {
        let mut best = None;
        if self.off_len > 0 {
            let o = offs[self.off_base as usize];
            pick(
                &mut best,
                Cand {
                    clock: o.clock,
                    rank: Rank::NoteOff,
                    region: o.region,
                    note: o.note,
                    action: Action::Off,
                    aux: 0,
                },
            );
        }
        let mut audio_wrap = None;
        if let Some(cur) = &self.cur {
            let id = cur.region.id.0;
            if let Some(end) = cur.end {
                pick(
                    &mut best,
                    Cand {
                        clock: end,
                        rank: Rank::RegionStop,
                        region: id,
                        note: 0,
                        action: Action::Stop,
                        aux: 0,
                    },
                );
            }
            match &cur.shape {
                Shape::Ticks {
                    ip,
                    notes,
                    next_note,
                    ..
                } => {
                    if let Some(e) = ip.rel_end() {
                        pick(
                            &mut best,
                            Cand {
                                clock: cur.origin.saturating_add(e),
                                rank: Rank::LoopWrap,
                                region: id,
                                note: 0,
                                action: Action::Wrap,
                                aux: 0,
                            },
                        );
                    }
                    if *next_note < notes.end {
                        let n = ctx.flat.notes[*next_note as usize];
                        if let Some((on, off)) = ip.note_span(n.start, n.end, cur.region.length) {
                            pick(
                                &mut best,
                                Cand {
                                    clock: cur.origin.saturating_add(on),
                                    rank: Rank::NoteOn,
                                    region: id,
                                    note: n.id.0,
                                    action: Action::On,
                                    aux: off,
                                },
                            );
                        }
                    }
                }
                Shape::Audio { wrap, .. } => {
                    audio_wrap = wrap.map(|w| Key {
                        frame: w.frame,
                        tick: w.tick,
                        rank: Rank::LoopWrap,
                        lane: self.index,
                        region: id,
                        note: 0,
                    });
                }
            }
        }
        match self.mode {
            LaneMode::Arrangement if self.next_region < self.region_end => {
                let r = &ctx.flat.regions[self.next_region as usize];
                pick(
                    &mut best,
                    Cand {
                        clock: r.start,
                        rank: Rank::RegionStart,
                        region: r.id.0,
                        note: 0,
                        action: Action::Start,
                        aux: 0,
                    },
                );
            }
            LaneMode::Clip { clip, launched, .. } if self.clip_start => {
                pick(
                    &mut best,
                    Cand {
                        clock: launched,
                        rank: Rank::RegionStart,
                        region: ctx.flat.clips[clip as usize].id.0,
                        note: 0,
                        action: Action::Start,
                        aux: 0,
                    },
                );
            }
            _ => {}
        }
        if let Some(u) = self.param_until {
            pick(
                &mut best,
                Cand {
                    clock: u,
                    rank: Rank::Param,
                    region: 0,
                    note: 0,
                    action: Action::Param,
                    aux: 0,
                },
            );
        }
        let ticked = best.map(|c| {
            let tick = ctx.tick_of(self.mode, c.clock);
            Next {
                key: Key {
                    frame: ctx.frame_of(tick),
                    tick,
                    rank: c.rank,
                    lane: self.index,
                    region: c.region,
                    note: c.note,
                },
                action: c.action,
                aux: c.aux,
            }
        });
        match (ticked, audio_wrap) {
            (Some(t), Some(w)) if w < t.key => Some(Next {
                key: w,
                action: Action::Wrap,
                aux: 0,
            }),
            (None, Some(w)) => Some(Next {
                key: w,
                action: Action::Wrap,
                aux: 0,
            }),
            (t, _) => t,
        }
    }

    /// Performs `next`, which must be this lane's next event, and returns its body.
    fn fire<M: TimeMap + ?Sized>(
        &mut self,
        ctx: &Ctx<'_, M>,
        offs: &mut [Off],
        next: Next,
    ) -> Body {
        let lane = self.id;
        let body = match next.action {
            Action::Off => {
                let o = self.pop_off(offs);
                Body::NoteOff {
                    lane,
                    region: RegionId(o.region),
                    note: NoteId(o.note),
                    cause: Cause::Timeline,
                }
            }
            Action::Stop => {
                let cur = self.cur.take().expect("a stop needs a sounding region");
                debug_assert_eq!(self.off_len, 0, "notes outlive their region");
                Body::RegionStop {
                    lane,
                    region: cur.region.id,
                    cause: Cause::Timeline,
                }
            }
            Action::Wrap => self.wrap(ctx),
            Action::Start => self.start(ctx),
            Action::Param => self.automate(ctx, next.key),
            Action::On => self.note_on(ctx, offs, next.aux),
        };
        self.next = self.compute_next(ctx, offs);
        body
    }

    /// The sounding region wraps to its next inner pass.
    fn wrap<M: TimeMap + ?Sized>(&mut self, ctx: &Ctx<'_, M>) -> Body {
        let mode = self.mode;
        let cur = self.cur.as_mut().expect("a wrap needs a sounding region");
        let source = match &mut cur.shape {
            Shape::Ticks {
                geom,
                ip,
                notes,
                next_note,
            } => {
                let next = geom.next(ip).expect("a pass that wraps has a successor");
                *ip = next;
                *next_note = ctx.flat.notes_from(*notes, next.src_start) as u32;
                SourcePos::Tick(next.src_start)
            }
            Shape::Audio { geom, zero, wrap } => {
                let at = wrap.expect("an audio wrap was pending").d;
                let source = SourcePos::Frame(geom.source_at(at));
                *wrap = geom
                    .next_wrap_after(at)
                    .map(|(_, d)| ctx.locate_wrap(mode, *zero, d));
                source
            }
        };
        Body::LoopWrap {
            lane: self.id,
            region: cur.region.id,
            source,
        }
    }

    /// The next placed region, or the launched clip, starts.
    fn start<M: TimeMap + ?Sized>(&mut self, ctx: &Ctx<'_, M>) -> Body {
        debug_assert!(self.cur.is_none(), "regions of a lane never overlap");
        let (region, origin, cause) = match self.mode {
            LaneMode::Clip { clip, launched, .. } => {
                self.clip_start = false;
                (ctx.flat.clips[clip as usize], launched, Cause::Launch)
            }
            LaneMode::Arrangement | LaneMode::Stopped => {
                let r = ctx.flat.regions[self.next_region as usize];
                self.next_region += 1;
                (r, r.start, Cause::Timeline)
            }
        };
        let shape = ctx.shape(self.mode, &region, 0, 0);
        let source = match &shape {
            Shape::Ticks { ip, .. } => SourcePos::Tick(ip.src_start),
            Shape::Audio { geom, .. } => SourcePos::Frame(geom.source_at(0)),
        };
        self.cur = Some(Cur {
            region,
            origin,
            end: region.length.map(|l| origin.saturating_add(l)),
            shape,
        });
        Body::RegionStart {
            lane: self.id,
            region: region.id,
            source,
            cause,
        }
    }

    /// The automation run at `key` begins.
    fn automate<M: TimeMap + ?Sized>(&mut self, ctx: &Ctx<'_, M>, key: Key) -> Body {
        let due = self.param_until.take();
        let pos = Position {
            pass: ctx.pass,
            tick: key.tick,
            frame: key.frame,
        };
        let view = View {
            flat: ctx.flat,
            map: ctx.map,
            modes: Some(ctx.modes),
        };
        let run = snapshot::param_run(&view, self.index as usize, &pos, true);
        // A run always ends after it starts; the filter only guards against a loop.
        self.param_until = run.until.filter(|&u| due.is_none_or(|d| u > d));
        Body::Param {
            lane: self.id,
            param: self.param.expect("only automation lanes have runs"),
            value: run.value,
            ramp: run.ramp(ctx.map, self.mode, &ctx.pass),
        }
    }

    /// The next note of the current pass starts. `off` is its off relative to the region's
    /// origin, computed when it was chosen as the candidate.
    fn note_on<M: TimeMap + ?Sized>(
        &mut self,
        ctx: &Ctx<'_, M>,
        offs: &mut [Off],
        off: Ticks,
    ) -> Body {
        let cur = self.cur.as_mut().expect("a note needs a sounding region");
        let Shape::Ticks { ip, next_note, .. } = &mut cur.shape else {
            unreachable!("note ons come from note content");
        };
        let n = ctx.flat.notes[*next_note as usize];
        debug_assert_eq!(
            ip.note_span(n.start, n.end, cur.region.length)
                .map(|(_, o)| o),
            Some(off),
            "the candidate's off is the note's"
        );
        *next_note += 1;
        let (origin, region) = (cur.origin, cur.region.id);
        self.push_off(
            offs,
            Off {
                clock: origin.saturating_add(off),
                note: n.id.0,
                region: region.0,
            },
        );
        Body::NoteOn {
            lane: self.id,
            region,
            note: n.id,
            key: n.key,
            velocity: n.velocity,
            chased: false,
        }
    }
}

/// Moves `h[i]` up until its parent is not after it.
fn sift_up<T: Copy>(h: &mut [T], mut i: usize, less: impl Fn(&T, &T) -> bool) {
    while i > 0 {
        let p = (i - 1) / 2;
        if less(&h[i], &h[p]) {
            h.swap(i, p);
            i = p;
        } else {
            break;
        }
    }
}

/// Moves `h[i]` down until no child is before it.
fn sift_down<T: Copy>(h: &mut [T], mut i: usize, less: impl Fn(&T, &T) -> bool) {
    let n = h.len();
    loop {
        let l = 2 * i + 1;
        if l >= n {
            break;
        }
        let r = l + 1;
        let c = if r < n && less(&h[r], &h[l]) { r } else { l };
        if less(&h[c], &h[i]) {
            h.swap(c, i);
            i = c;
        } else {
            break;
        }
    }
}

/// Replays the tournament after the winner `lane`'s key has become `order`, and returns the
/// new winner.
///
/// `tree[1..width]` holds the loser at each internal node. Leaf `i` is node `width + i`.
fn replay(tree: &mut [u32], keys: &mut [Order], width: usize, lane: usize, order: Order) -> u32 {
    keys[lane] = order;
    let mut cur = lane as u32;
    let mut node = (lane + width) / 2;
    while node > 0 {
        let other = tree[node];
        if keys[other as usize] < keys[cur as usize] {
            tree[node] = cur;
            cur = other;
        }
        node /= 2;
    }
    cur
}

/// The largest note source on a lane.
fn note_capacity(flat: &Flat, lane: &FlatLane) -> u32 {
    flat.regions[lane.regions.range()]
        .iter()
        .chain(&flat.clips[lane.clips.range()])
        .map(|r| match r.content {
            Content::Notes { notes, .. } => notes.end - notes.start,
            Content::Audio { .. } | Content::Automation { .. } => 0,
        })
        .max()
        .unwrap_or(0)
}

/// Every lane's generator and the merge over them, in buffers allocated once.
#[derive(Clone, Debug)]
pub(crate) struct Gens {
    lanes: Vec<LaneGen>,
    modes: Vec<LaneMode>,
    offs: Vec<Off>,
    /// The tournament tree of losers. `heap[j]` for `1 ≤ j < width` is the lane that lost
    /// at internal node `j`.
    heap: Vec<u32>,
    /// Each leaf's [`Order`]: the lanes', then [`Order::NONE`] for padding up to `width`.
    keys: Vec<Order>,
    /// Scratch for building the tree: the winner at each internal node.
    wins: Vec<u32>,
    /// The number of leaves: the lane count rounded up to a power of two.
    width: usize,
    /// The leaf that won the tournament. It may be padding, or a lane with no next event.
    winner: u32,
    /// The pass being played, or `None` while stopped.
    pass: Option<Pass>,
    /// `F(pass.from)`.
    base: Frame,
}

impl Gens {
    /// Generators for any timeline a sequencer created with `caps` can hold.
    pub(crate) fn new(caps: &Caps) -> Self {
        let leaves = caps.lanes.max(1).next_power_of_two();
        Self {
            lanes: Vec::with_capacity(caps.lanes),
            modes: Vec::with_capacity(caps.lanes),
            offs: vec![Off::default(); caps.notes],
            heap: Vec::with_capacity(leaves),
            keys: Vec::with_capacity(leaves),
            wins: Vec::with_capacity(leaves),
            width: 0,
            winner: 0,
            pass: None,
            base: 0,
        }
    }

    /// Generates nothing until seeded: the transport is stopped.
    pub(crate) fn clear(&mut self) {
        self.lanes.clear();
        self.modes.clear();
        self.heap.clear();
        self.keys.clear();
        self.wins.clear();
        self.width = 0;
        self.winner = 0;
        self.pass = None;
        self.base = 0;
    }

    /// Continues from the position `snap` was captured at, after the burst there. Never
    /// allocates.
    ///
    /// **Preconditions.**
    /// - `snap` was captured from `flat` and `modes`, with `split_tempo = true`.
    /// - `modes` has one entry per lane of `flat`.
    /// - An empty snapshot clears the generators.
    ///
    /// **What is generated.**
    /// - Every event after the position, and every event at its tick that the burst does
    ///   not cover.
    /// - The burst covers the state, the offs and stops that fall exactly at the position,
    ///   and wraps there. These are not generated again.
    pub(crate) fn seed<M: TimeMap + ?Sized>(
        &mut self,
        flat: &Flat,
        map: &M,
        modes: &[LaneMode],
        snap: &Snapshot,
    ) {
        self.clear();
        let Some(pos) = snap.position() else {
            return;
        };
        debug_assert_eq!(modes.len(), flat.lanes.len(), "one mode per lane");
        self.modes.extend_from_slice(modes);
        self.pass = Some(pos.pass);
        self.base = map.frame_at(pos.pass.from);

        let mut off_base = 0u32;
        for (i, fl) in flat.lanes.iter().enumerate() {
            let mode = modes[i];
            let c = snapshot::clock(mode, &pos);
            let span = fl.regions;
            let (next_region, clip_start) = match mode {
                LaneMode::Arrangement => {
                    // The first region ending after `c`. If it began before `c`, it sounds
                    // and is seeded from the snapshot below.
                    let k = flat.placed_from(i, c);
                    let sounding = k < span.end as usize && flat.regions[k].start < c;
                    ((k + usize::from(sounding)) as u32, false)
                }
                LaneMode::Clip { launched, .. } => (span.end, c <= launched),
                LaneMode::Stopped => (span.end, false),
            };
            let off_cap = note_capacity(flat, fl);
            self.lanes.push(LaneGen {
                index: i as u32,
                id: fl.id,
                param: match fl.kind {
                    LaneKind::Automation { param, .. } => Some(param),
                    LaneKind::Audio | LaneKind::Notes => None,
                },
                mode,
                cur: None,
                next_region,
                region_end: span.end,
                clip_start,
                off_base,
                off_cap,
                off_len: 0,
                param_until: None,
                next: None,
            });
            off_base += off_cap;
        }
        debug_assert!(
            off_base as usize <= self.offs.len(),
            "offs exceed the notes cap"
        );

        let ctx = Ctx::new(flat, map, pos.pass, self.base, &self.modes);
        for s in snap.regions.iter().filter(|s| !s.ending) {
            let g = &mut self.lanes[s.lane as usize];
            let region = match s.at {
                RegionRef::Placed(k) => flat.regions[k as usize],
                RegionRef::Clip(k) => flat.clips[k as usize],
            };
            let r = snapshot::clock(g.mode, &pos) - s.origin;
            let d = match region.content {
                Content::Audio { .. } => snapshot::audio_offset(map, g.mode, &region, &pos),
                Content::Notes { .. } | Content::Automation { .. } => 0,
            };
            g.cur = Some(Cur {
                region,
                origin: s.origin,
                end: s.end,
                shape: ctx.shape(g.mode, &region, r, d),
            });
        }
        for n in snap.notes.iter().filter(|n| !n.ending) {
            self.lanes[n.lane as usize].push_off(
                &mut self.offs,
                Off {
                    clock: n.off,
                    note: n.id.0,
                    region: n.region.0,
                },
            );
        }
        for p in &snap.params {
            self.lanes[p.lane as usize].param_until = p.run.until;
        }
        for g in &mut self.lanes {
            g.next = g.compute_next(&ctx, &self.offs);
        }
        self.build_tree();
    }

    /// Builds the tournament over every lane's next event. Never allocates: every buffer
    /// was sized in [`Gens::new`] for the most lanes.
    fn build_tree(&mut self) {
        let width = self.lanes.len().max(1).next_power_of_two();
        self.width = width;
        self.keys.clear();
        self.keys
            .extend(self.lanes.iter().map(|g| Order::of(g.next)));
        self.keys.resize(width, Order::NONE);
        self.heap.clear();
        self.heap.resize(width, 0);
        self.wins.clear();
        self.wins.resize(width, 0);
        let leaf_or_winner = |wins: &[u32], node: usize| -> u32 {
            if node >= width {
                (node - width) as u32
            } else {
                wins[node]
            }
        };
        for j in (1..width).rev() {
            let a = leaf_or_winner(&self.wins, 2 * j);
            let b = leaf_or_winner(&self.wins, 2 * j + 1);
            let (w, l) = if self.keys[b as usize] < self.keys[a as usize] {
                (b, a)
            } else {
                (a, b)
            };
            self.wins[j] = w;
            self.heap[j] = l;
        }
        self.winner = if width > 1 { self.wins[1] } else { 0 };
    }

    /// The key of the next event, if any.
    pub(crate) fn peek(&self) -> Option<Key> {
        self.lanes
            .get(self.winner as usize)
            .and_then(|g| g.next)
            .map(|n| n.key)
    }

    /// Appends events in order, stamped with `generation`, while `stop` admits them and
    /// `plan` has room. Never allocates.
    ///
    /// Call it with the `flat` and `map` the generators were seeded with. A later call
    /// resumes exactly where this one stopped, so cutting changes nothing.
    pub(crate) fn emit<M: TimeMap + ?Sized>(
        &mut self,
        flat: &Flat,
        map: &M,
        stop: Stop,
        plan: &mut Plan,
        generation: Generation,
    ) -> Emitted {
        let mut out = Emitted {
            count: 0,
            full: false,
        };
        let Some(pass) = self.pass else {
            return out;
        };
        let ctx = Ctx::new(flat, map, pass, self.base, &self.modes);
        loop {
            let lane = self.winner as usize;
            // The winner has the least key, so if it has no next event, no lane has.
            let Some(next) = self.lanes.get(lane).and_then(|g| g.next) else {
                break;
            };
            if !stop.admits(&next.key) {
                break;
            }
            if plan.remaining() == 0 {
                out.full = true;
                break;
            }
            let body = self.lanes[lane].fire(&ctx, &mut self.offs, next);
            let pushed = plan.push(Event {
                frame: next.key.frame,
                generation,
                body,
            });
            debug_assert!(pushed, "room was checked");
            out.count += 1;
            let order = Order::of(self.lanes[lane].next);
            self.winner = replay(&mut self.heap, &mut self.keys, self.width, lane, order);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::event::Ramp;
    use crate::model::{
        AudioId, AudioSource, Clip, Curve, Lane, LoopRange, Note, Point, Region, Source, Timeline,
        Window,
    };
    use crate::testmap::TestMap;
    use crate::time::PPQ;
    use crate::transport::Segment;

    fn installed(tl: &Timeline) -> (Flat, Caps) {
        let caps = Caps::fitting(tl);
        let mut flat = Flat::new(&caps);
        flat.load(tl).expect("valid timeline");
        (flat, caps)
    }

    fn seeded(flat: &Flat, caps: &Caps, map: &TestMap, modes: &[LaneMode], pos: Position) -> Gens {
        let mut snap = Snapshot::new(caps);
        let view = View {
            flat,
            map,
            modes: Some(modes),
        };
        snap.capture(&view, pos, true);
        let mut gens = Gens::new(caps);
        gens.seed(flat, map, modes, &snap);
        gens
    }

    fn drain(gens: &mut Gens, flat: &Flat, map: &TestMap, stop: Stop, cap: usize) -> Vec<Event> {
        let mut plan = Plan::with_capacity(cap);
        let mut out = Vec::new();
        loop {
            plan.clear();
            let e = gens.emit(flat, map, stop, &mut plan, Generation(0));
            assert_eq!(e.count, plan.len());
            out.extend_from_slice(plan.events());
            if !e.full {
                return out;
            }
        }
    }

    fn arrangement(flat: &Flat) -> Vec<LaneMode> {
        vec![LaneMode::Arrangement; flat.lanes.len()]
    }

    fn origin(map: &TestMap) -> Position {
        Segment::new(map, 0, 0, 0, None).start()
    }

    fn src(s: SourcePos) -> String {
        match s {
            SourcePos::Frame(f) => format!("f{}+{}", f.whole, f.frac),
            SourcePos::Tick(t) => format!("t{t}"),
        }
    }

    fn describe(e: &Event) -> String {
        let f = e.frame;
        match e.body {
            Body::Splice => format!("{f} splice"),
            Body::Transport(m) => format!("{f} transport {m:?}"),
            Body::RegionStart {
                lane,
                region,
                source,
                ..
            } => format!("{f} L{} start R{} @{}", lane.0, region.0, src(source)),
            Body::RegionStop { lane, region, .. } => format!("{f} L{} stop R{}", lane.0, region.0),
            Body::LoopWrap {
                lane,
                region,
                source,
            } => format!("{f} L{} wrap R{} @{}", lane.0, region.0, src(source)),
            Body::NoteOn { lane, note, .. } => format!("{f} L{} on N{}", lane.0, note.0),
            Body::NoteOff { lane, note, .. } => format!("{f} L{} off N{}", lane.0, note.0),
            Body::Param {
                lane, value, ramp, ..
            } => {
                let r = match ramp {
                    Ramp::Step => "step".to_string(),
                    Ramp::Linear { until, to } => format!("lin {until} {to}"),
                    Ramp::Exponential { until, to } => format!("exp {until} {to}"),
                };
                format!("{f} L{} param {value} {r}", lane.0)
            }
        }
    }

    /// Every event from tick 0, described.
    fn play(tl: &Timeline, map: &TestMap) -> Vec<String> {
        let (flat, caps) = installed(tl);
        let modes = arrangement(&flat);
        let mut gens = seeded(&flat, &caps, map, &modes, origin(map));
        drain(&mut gens, &flat, map, Stop::until(Frame::MAX), 64)
            .iter()
            .map(describe)
            .collect()
    }

    fn notes(notes: Vec<Note>, len: Ticks, window: Window<Ticks>) -> Source {
        Source::Notes { notes, len, window }
    }

    fn timeline(lanes: Vec<Lane>) -> Timeline {
        Timeline {
            lanes,
            ..Timeline::default()
        }
    }

    #[test]
    fn exact_frames_follow_tempo_changes() {
        // 120 bpm, then 60 bpm from beat 1: a beat is 24 000 frames, then 48 000.
        let map = TestMap::new(48_000, 120_000).with_tempo(PPQ, 60_000);
        let region = Region::new(
            RegionId(1),
            0,
            8 * PPQ,
            notes(
                vec![
                    Note::new(NoteId(1), 0, PPQ / 2, 60, 100),
                    Note::new(NoteId(2), 3 * PPQ / 2, PPQ, 62, 100),
                ],
                8 * PPQ,
                Window::at(0),
            ),
        );
        let tl = timeline(vec![
            Lane::new(LaneId(1), LaneKind::Notes).with_region(region),
        ]);
        assert_eq!(
            play(&tl, &map),
            [
                "0 L1 start R1 @t0",
                "0 L1 on N1",
                "12000 L1 off N1",
                "48000 L1 on N2",
                "96000 L1 off N2",
                "360000 L1 stop R1",
            ]
        );

        // A worked case, at 960 PPQ × 28: 120 bpm, then 100 bpm from tick
        // 1 000 × 28. The change falls at frame 25 000, inside a 512-frame block. The note
        // at tick 1 100 × 28 sounds at 25 000 + 3 000 = 28 000. Ignoring the change within
        // the block would give 27 500.
        let map = TestMap::new(48_000, 120_000).with_tempo(28_000, 100_000);
        let region = Region::new(
            RegionId(1),
            0,
            100_000,
            notes(
                vec![Note::new(NoteId(1), 30_800, 5_600, 60, 100)],
                100_000,
                Window::at(0),
            ),
        );
        let tl = timeline(vec![
            Lane::new(LaneId(1), LaneKind::Notes).with_region(region),
        ]);
        assert_eq!(
            play(&tl, &map),
            [
                "0 L1 start R1 @t0",
                "28000 L1 on N1",
                "34000 L1 off N1",
                // 25 000 + ⌈72 000 · 2.88e9 / 2.688e9⌉ = 25 000 + ⌈77 142.86⌉.
                "102143 L1 stop R1",
            ]
        );
    }

    /// Region 10 over [0, 8 beats), looping 4 beats of content.
    ///
    /// The notes:
    /// - note 1 at 0 for a beat;
    /// - note 2 at ½ beat for 4 beats, cut at each wrap;
    /// - note 3 at 3 beats for a beat, ending exactly at the wrap.
    fn looped_notes() -> Timeline {
        let region = Region::new(
            RegionId(10),
            0,
            8 * PPQ,
            notes(
                vec![
                    Note::new(NoteId(1), 0, PPQ, 60, 100),
                    Note::new(NoteId(2), PPQ / 2, 4 * PPQ, 62, 100),
                    Note::new(NoteId(3), 3 * PPQ, PPQ, 64, 100),
                ],
                4 * PPQ,
                Window::looped(0, 0, 4 * PPQ),
            ),
        );
        timeline(vec![
            Lane::new(LaneId(1), LaneKind::Notes).with_region(region),
        ])
    }

    #[test]
    fn loop_wraps_end_notes_and_restart_the_pass() {
        let map = TestMap::new(48_000, 120_000);
        assert_eq!(
            play(&looped_notes(), &map),
            [
                "0 L1 start R10 @t0",
                "0 L1 on N1",
                "12000 L1 on N2",
                "24000 L1 off N1",
                "72000 L1 on N3",
                "96000 L1 off N2",
                "96000 L1 off N3",
                "96000 L1 wrap R10 @t0",
                "96000 L1 on N1",
                "108000 L1 on N2",
                "120000 L1 off N1",
                "168000 L1 on N3",
                "192000 L1 off N2",
                "192000 L1 off N3",
                "192000 L1 stop R10",
            ]
        );
    }

    #[test]
    fn audio_at_another_rate_wraps_on_whole_frames() {
        // A 44.1 kHz sound at 48 kHz, looping [100, 200) from 0, for one beat (24 000
        // frames). Wrap k falls at ⌈(200 + 100k) · 48 000 / 44 100⌉.
        let region = Region::new(
            RegionId(20),
            0,
            PPQ,
            Source::Audio {
                id: AudioId(1),
                window: Window::looped(0, 100, 200),
            },
        );
        let tl = Timeline {
            lanes: vec![Lane::new(LaneId(2), LaneKind::Audio).with_region(region)],
            sources: vec![AudioSource {
                id: AudioId(1),
                frames: 1_000,
                sample_rate: 44_100,
            }],
            ..Timeline::default()
        };
        let got = play(&tl, &TestMap::new(48_000, 120_000));
        assert_eq!(got[0], "0 L2 start R20 @f0+0");
        // 218 output frames reach source 200.2875; it continues from 100 + 23/80.
        assert_eq!(got[1], "218 L2 wrap R20 @f100+1234803097");
        // 327 output frames reach source 300.43125; it continues from 100 + 69/160.
        assert_eq!(got[2], "327 L2 wrap R20 @f100+1852204646");
        assert!(got[3].starts_with("436 L2 wrap"));
        // Wraps k = 0..=218 fall before frame 24 000; k = 219 falls at 24 055.
        assert_eq!(got.len(), 1 + 219 + 1);
        assert_eq!(got[got.len() - 1], "24000 L2 stop R20");
    }

    #[test]
    fn automation_ramps_split_at_tempo_changes() {
        // A region over [1, 5 beats) ramps linearly from 0 to 1 over two beats, then holds.
        // The tempo drops to 60 bpm at beat 2, so beat 2 is frame 48 000 and beat 3 frame
        // 96 000.
        let points = vec![
            Point::new(0, 0.0, Curve::Linear),
            Point::new(2 * PPQ, 1.0, Curve::Hold),
        ];
        let region = Region::new(
            RegionId(1),
            PPQ,
            4 * PPQ,
            Source::Automation {
                points,
                len: 4 * PPQ,
                window: Window::at(0),
            },
        );
        let lane = Lane::new(
            LaneId(4),
            LaneKind::Automation {
                param: ParamId(5),
                default: 0.5,
            },
        )
        .with_region(region);
        let map = TestMap::new(48_000, 120_000).with_tempo(2 * PPQ, 60_000);
        assert_eq!(
            play(&timeline(vec![lane]), &map),
            [
                "24000 L4 start R1 @t0",
                "24000 L4 param 0 lin 48000 0.5",
                "48000 L4 param 0.5 lin 96000 1",
                "96000 L4 param 1 step",
                "192000 L4 stop R1",
                "192000 L4 param 1 step",
            ]
        );
    }

    #[test]
    fn lanes_tie_in_application_order() {
        let lane = |id: u32, region: u32| {
            Lane::new(LaneId(id), LaneKind::Notes).with_region(Region::new(
                RegionId(region),
                0,
                2 * PPQ,
                notes(
                    vec![Note::new(NoteId(1), 0, PPQ, 60, 100)],
                    2 * PPQ,
                    Window::at(0),
                ),
            ))
        };
        let tl = timeline(vec![lane(5, 1), lane(2, 2)]);
        assert_eq!(
            play(&tl, &TestMap::new(48_000, 120_000)),
            [
                "0 L5 start R1 @t0",
                "0 L2 start R2 @t0",
                "0 L5 on N1",
                "0 L2 on N1",
                "24000 L5 off N1",
                "24000 L2 off N1",
                "48000 L5 stop R1",
                "48000 L2 stop R2",
            ]
        );
    }

    #[test]
    fn a_clip_runs_on_elapsed_time_through_a_loop_jump() {
        let clip = Clip::new(
            RegionId(30),
            Some(3 * PPQ),
            notes(
                vec![
                    Note::new(NoteId(1), 0, PPQ, 60, 100),
                    Note::new(NoteId(2), 2 * PPQ, PPQ, 62, 100),
                ],
                4 * PPQ,
                Window::at(0),
            ),
        );
        let tl = timeline(vec![Lane::new(LaneId(3), LaneKind::Notes).with_clip(clip)]);
        let (flat, caps) = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        // Launched half a beat in, at frame 12 000; the transport loops [0, 2 beats).
        let modes = [LaneMode::Clip {
            clip: 0,
            launched: PPQ / 2,
            frame: 12_000,
        }];
        let range = LoopRange {
            start: 0,
            end: 2 * PPQ,
        };
        let seg = Segment::new(&map, 0, 0, 0, Some(range));

        let mut gens = seeded(&flat, &caps, &map, &modes, seg.start());
        let pass0 = drain(&mut gens, &flat, &map, Stop::before(48_000, 2 * PPQ), 8);
        let described: Vec<String> = pass0.iter().map(describe).collect();
        assert_eq!(
            described,
            [
                "12000 L3 start R30 @t0",
                "12000 L3 on N1",
                "36000 L3 off N1"
            ]
        );
        assert!(matches!(
            pass0[0].body,
            Body::RegionStart {
                cause: Cause::Launch,
                ..
            }
        ));

        let p1 = seg.snap(&map, 48_000);
        assert_eq!((p1.pass.index, p1.tick, p1.elapsed()), (1, 0, 2 * PPQ));
        let mut gens = seeded(&flat, &caps, &map, &modes, p1);
        let pass1: Vec<String> = drain(&mut gens, &flat, &map, Stop::before(96_000, 2 * PPQ), 8)
            .iter()
            .map(describe)
            .collect();
        assert_eq!(
            pass1,
            ["60000 L3 on N2", "84000 L3 off N2", "84000 L3 stop R30"]
        );
    }

    #[test]
    fn stops_combine_and_peek_shows_the_next_event() {
        assert_eq!(Stop::until(10).min(Stop::before(10, 5)), Stop::until(10));
        assert_eq!(
            Stop::before(10, 7).min(Stop::before(10, 5)),
            Stop::before(10, 5)
        );
        assert_eq!(Stop::until(9).min(Stop::before(10, 5)), Stop::until(9));
        assert_eq!(Stop::before(11, 0).min(Stop::until(10)), Stop::until(10));

        let tl = looped_notes();
        let (flat, caps) = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let modes = arrangement(&flat);
        let mut gens = seeded(&flat, &caps, &map, &modes, origin(&map));
        let peek = |g: &Gens| g.peek().map(|k| (k.frame, k.tick, k.rank));
        assert_eq!(peek(&gens), Some((0, 0, Rank::RegionStart)));
        let got = drain(&mut gens, &flat, &map, Stop::before(96_000, 4 * PPQ), 3);
        assert_eq!(got.len(), 5);
        assert_eq!(peek(&gens), Some((96_000, 4 * PPQ, Rank::NoteOff)));
        gens.clear();
        assert_eq!(gens.peek(), None);
        let mut plan = Plan::with_capacity(4);
        let e = gens.emit(
            &flat,
            &map,
            Stop::until(Frame::MAX),
            &mut plan,
            Generation(0),
        );
        assert_eq!(
            e,
            Emitted {
                count: 0,
                full: false
            }
        );
    }

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, m: Ticks) -> Ticks {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) % m as u64) as Ticks
        }
    }

    fn random_notes(rng: &mut Lcg, count: u32, len: Ticks, longest: Ticks) -> Vec<Note> {
        (0..count)
            .map(|i| Note::new(NoteId(i), rng.below(len), 1 + rng.below(longest), 60, 100))
            .collect()
    }

    /// A timeline exercising every kind of lane.
    ///
    /// - Lane 1: looped notes entered by an offset.
    /// - Lane 2: abutting note regions.
    /// - Lane 3: looped audio at another rate.
    /// - Lane 4: looped and plain automation.
    ///
    /// The map changes tempo twice.
    fn mixed() -> (Timeline, TestMap) {
        let mut rng = Lcg(0x9e37_79b9_7f4a_7c15);
        let lane1 = Lane::new(LaneId(1), LaneKind::Notes).with_region(Region::new(
            RegionId(1),
            PPQ / 3,
            7 * PPQ,
            notes(
                random_notes(&mut rng, 40, 3 * PPQ, PPQ),
                3 * PPQ,
                Window::looped(PPQ / 4, PPQ / 2, 2 * PPQ + PPQ / 3),
            ),
        ));
        let lane2 = Lane::new(LaneId(2), LaneKind::Notes)
            .with_region(Region::new(
                RegionId(2),
                0,
                PPQ + 7,
                notes(
                    random_notes(&mut rng, 20, 2 * PPQ, PPQ / 2),
                    2 * PPQ,
                    Window::at(PPQ / 5),
                ),
            ))
            .with_region(Region::new(
                RegionId(3),
                PPQ + 7,
                2 * PPQ,
                notes(
                    random_notes(&mut rng, 20, 2 * PPQ, 2 * PPQ),
                    2 * PPQ,
                    Window::at(0),
                ),
            ));
        let lane3 = Lane::new(LaneId(3), LaneKind::Audio).with_region(Region::new(
            RegionId(4),
            PPQ / 2,
            6 * PPQ,
            Source::Audio {
                id: AudioId(1),
                window: Window::looped(1_000, 5_000, 20_000),
            },
        ));
        let points = vec![
            Point::new(0, 0.2, Curve::Exponential),
            Point::new(PPQ / 2, 0.9, Curve::Linear),
            Point::new(PPQ, -0.3, Curve::Hold),
            Point::new(3 * PPQ / 2, 0.4, Curve::Linear),
            Point::new(2 * PPQ, 0.1, Curve::Hold),
        ];
        let auto = |id: u32, start: Ticks, length: Ticks, window: Window<Ticks>| {
            Region::new(
                RegionId(id),
                start,
                length,
                Source::Automation {
                    points: points.clone(),
                    len: 2 * PPQ,
                    window,
                },
            )
        };
        let lane4 = Lane::new(
            LaneId(4),
            LaneKind::Automation {
                param: ParamId(1),
                default: 0.5,
            },
        )
        .with_region(auto(5, PPQ, 5 * PPQ, Window::looped(PPQ / 3, 0, 2 * PPQ)))
        .with_region(auto(6, 7 * PPQ, PPQ, Window::at(0)));
        let tl = Timeline {
            lanes: vec![lane1, lane2, lane3, lane4],
            scenes: vec![],
            sources: vec![AudioSource {
                id: AudioId(1),
                frames: 30_000,
                sample_rate: 44_100,
            }],
        };
        let map = TestMap::new(48_000, 120_000)
            .with_tempo(5 * PPQ / 2, 97_500)
            .with_tempo(5 * PPQ + 13, 133_000);
        (tl, map)
    }

    /// Random positions in [1, 9 beats], each the least tick of its frame, in order.
    fn positions(map: &TestMap) -> Vec<Position> {
        let seg = Segment::new(map, 0, 0, 0, None);
        let mut rng = Lcg(77);
        let mut out: Vec<Position> = (0..50)
            .map(|_| seg.snap(map, map.frame_at(1 + rng.below(9 * PPQ))))
            .collect();
        out.sort_by_key(|p| p.tick);
        out.dedup_by_key(|p| p.tick);
        out
    }

    #[test]
    fn the_stream_does_not_depend_on_how_it_is_cut() {
        let (tl, map) = mixed();
        let (flat, caps) = installed(&tl);
        let modes = arrangement(&flat);
        let all = Stop::until(Frame::MAX);
        let whole = drain(
            &mut seeded(&flat, &caps, &map, &modes, origin(&map)),
            &flat,
            &map,
            all,
            100_000,
        );
        assert!(whole.len() > 300, "the timeline is busy");
        for cap in [1, 2, 3, 7] {
            let got = drain(
                &mut seeded(&flat, &caps, &map, &modes, origin(&map)),
                &flat,
                &map,
                all,
                cap,
            );
            assert_eq!(got, whole, "plan capacity {cap}");
        }
        let mut gens = seeded(&flat, &caps, &map, &modes, origin(&map));
        let before = (
            gens.lanes.capacity(),
            gens.modes.capacity(),
            gens.heap.capacity(),
            gens.offs.len(),
        );
        let end = map.frame_at(9 * PPQ);
        let mut rng = Lcg(5);
        let mut got = Vec::new();
        let mut until = 0;
        while until < end {
            until = (until + 1 + rng.below(9_000) as Frame).min(end);
            got.extend(drain(&mut gens, &flat, &map, Stop::until(until), 5));
        }
        got.extend(drain(&mut gens, &flat, &map, all, 5));
        assert_eq!(got, whole, "random spans");
        let after = (
            gens.lanes.capacity(),
            gens.modes.capacity(),
            gens.heap.capacity(),
            gens.offs.len(),
        );
        assert_eq!(before, after, "no buffer grew");
    }

    #[test]
    fn playback_leaves_exactly_the_snapshot() {
        let (tl, map) = mixed();
        let (flat, caps) = installed(&tl);
        let modes = arrangement(&flat);
        let mut gens = seeded(&flat, &caps, &map, &modes, origin(&map));
        let mut snap = Snapshot::new(&caps);
        let mut regions = BTreeSet::new();
        let mut held = BTreeSet::new();
        let apply = |events: Vec<Event>,
                     regions: &mut BTreeSet<(u32, u32)>,
                     held: &mut BTreeSet<(u32, u32, u32)>| {
            for e in events {
                match e.body {
                    Body::RegionStart { lane, region, .. } => {
                        assert!(regions.insert((lane.0, region.0)), "started twice: {e:?}");
                    }
                    Body::RegionStop { lane, region, .. } => {
                        assert!(
                            regions.remove(&(lane.0, region.0)),
                            "stopped unstarted: {e:?}"
                        );
                    }
                    Body::NoteOn {
                        lane, region, note, ..
                    } => {
                        assert!(held.insert((lane.0, region.0, note.0)), "on twice: {e:?}");
                    }
                    Body::NoteOff {
                        lane, region, note, ..
                    } => {
                        assert!(
                            held.remove(&(lane.0, region.0, note.0)),
                            "off unheld: {e:?}"
                        );
                    }
                    _ => {}
                }
            }
        };
        for pos in positions(&map) {
            let events = drain(
                &mut gens,
                &flat,
                &map,
                Stop::before(pos.frame, pos.tick),
                16,
            );
            apply(events, &mut regions, &mut held);
            let view = View {
                flat: &flat,
                map: &map,
                modes: Some(&modes),
            };
            snap.capture(&view, pos, true);
            // The snapshot at T is the state left by every event of a tick before T,
            // including what ends exactly at T.
            let want_regions: BTreeSet<(u32, u32)> =
                snap.regions.iter().map(|r| (r.lane_id.0, r.id.0)).collect();
            let want_held: BTreeSet<(u32, u32, u32)> = snap
                .notes
                .iter()
                .map(|n| (n.lane_id.0, n.region.0, n.id.0))
                .collect();
            assert_eq!(regions, want_regions, "regions at tick {}", pos.tick);
            assert_eq!(held, want_held, "notes at tick {}", pos.tick);
        }
        let rest = drain(&mut gens, &flat, &map, Stop::until(Frame::MAX), 16);
        apply(rest, &mut regions, &mut held);
        assert!(
            regions.is_empty() && held.is_empty(),
            "nothing is left sounding"
        );
    }

    #[test]
    fn seeding_anywhere_continues_as_playing_through() {
        let (tl, map) = mixed();
        let (flat, caps) = installed(&tl);
        let modes = arrangement(&flat);
        let all = Stop::until(Frame::MAX);
        let full = drain(
            &mut seeded(&flat, &caps, &map, &modes, origin(&map)),
            &flat,
            &map,
            all,
            64,
        );
        for pos in positions(&map) {
            let rest = drain(
                &mut seeded(&flat, &caps, &map, &modes, pos),
                &flat,
                &map,
                all,
                64,
            );
            let after = |s: &[Event]| -> Vec<Event> {
                s.iter().filter(|e| e.frame > pos.frame).copied().collect()
            };
            assert_eq!(after(&full), after(&rest), "seeded at tick {}", pos.tick);
        }
    }
}
