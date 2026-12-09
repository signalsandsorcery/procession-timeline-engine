//! The state at a position: what sounds, which notes are held, and every parameter's run.
//!
//! # Lane clocks
//!
//! Each lane is positioned by a *clock*, in ticks:
//! - a lane playing its arrangement uses the timeline tick;
//! - a lane playing a launched clip uses elapsed transport ticks, so the clip runs on through
//!   transport loop jumps and seeks.
//!
//! A region's relative position is `r = clock − origin`, where the origin is the region's
//! start or the clip's launch.
//!
//! # What a snapshot at `T` holds
//!
//! It is the state left by every event at a tick before `T`:
//! - **Regions** with `origin < T ≤ end`. At most one per lane, because regions of a lane
//!   never overlap and a clip replaces the arrangement.
//! - **Notes** with `on < T ≤ off`, where `off` is the note's end after truncation by its
//!   pass and its region.
//! - **The run of every automation lane** from `T`.
//!
//! Entries that end exactly at `T` are kept and flagged `ending`, because a splice at `T`
//! retracts their off or stop and the burst must re-emit it. Entries that start at `T` are
//! left out: playback from `T` starts them as ordinary events.
//!
//! Every list is sorted by lane id, then region id, then note id.
//!
//! # The burst
//!
//! [`Burst::build`] compares the state before a boundary with the state after it, and lists
//! the events that take the graph from one to the other. The order is given on
//! [`Burst::build`].
//!
//! After a burst, the caller reseeds every lane generator from the new snapshot. A pending
//! change and a retracted change then give the same stream.

use crate::config::Caps;
use crate::event::{Body, Cause, Event, Plan, Ramp, SourcePos, TransportMark};
use crate::flat::{Content, Flat, FlatRegion, Span};
use crate::geometry::{self, AudioGeom, InnerPass, TickGeom};
use crate::model::{Curve, Generation, LaneId, LaneKind, NoteId, ParamId, Point, RegionId};
use crate::time::{Frame, MAX_TICKS, Ticks, TimeMap};
use crate::transport::{Pass, Position, Segment};

/// Beyond every automation point.
///
/// Points lie at or before their content's length, which is at most [`MAX_TICKS`]. Source
/// positions computed from region positions stay below this bound.
const UNBOUNDED: Ticks = 4 * MAX_TICKS;

/// What a lane is playing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LaneMode {
    /// Its placed regions, positioned by the timeline tick.
    #[default]
    Arrangement,
    /// A launched clip, positioned by elapsed transport ticks.
    Clip {
        /// The clip's index in [`Flat::clips`].
        clip: u32,
        /// Elapsed transport ticks at the launch boundary.
        launched: Ticks,
        /// The output frame of the launch boundary.
        frame: Frame,
    },
    /// Nothing. An automation lane holds its default value.
    Stopped,
}

/// Where a sounding region lives in the flat timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionRef {
    /// An index in [`Flat::regions`].
    Placed(u32),
    /// An index in [`Flat::clips`].
    Clip(u32),
}

/// The lane clock at a position: the timeline tick, or elapsed ticks for a clip.
pub(crate) fn clock(mode: LaneMode, pos: &Position) -> Ticks {
    match mode {
        LaneMode::Clip { .. } => pos.elapsed(),
        LaneMode::Arrangement | LaneMode::Stopped => pos.tick,
    }
}

/// The lane clock of a timeline tick in `pass`.
fn to_clock(mode: LaneMode, pass: &Pass, tick: Ticks) -> Ticks {
    match mode {
        LaneMode::Clip { .. } => pass.elapsed_of(tick),
        LaneMode::Arrangement | LaneMode::Stopped => tick,
    }
}

/// The output frame of lane clock `at` in `pass`.
///
/// A clock before the pass's start is moved up to it.
pub(crate) fn clock_frame<M: TimeMap + ?Sized>(
    map: &M,
    mode: LaneMode,
    pass: &Pass,
    at: Ticks,
) -> Frame {
    let tick = match mode {
        LaneMode::Clip { .. } => pass.from.saturating_add(at.saturating_sub(pass.elapsed)),
        LaneMode::Arrangement | LaneMode::Stopped => at,
    };
    pass.frame_of(map, tick.max(pass.from))
}

/// Output frames since an audio region began, as it would have played continuously.
///
/// - For a placed region this is `F(T) − F(start)` on the map's scale.
/// - For a clip it is the output frames since its launch.
pub(crate) fn audio_offset<M: TimeMap + ?Sized>(
    map: &M,
    mode: LaneMode,
    region: &FlatRegion,
    pos: &Position,
) -> Frame {
    match mode {
        LaneMode::Clip { frame, .. } => pos.frame.saturating_sub(frame),
        LaneMode::Arrangement | LaneMode::Stopped => map
            .frame_at(pos.tick)
            .saturating_sub(map.frame_at(region.start)),
    }
}

/// The timeline, tempo map and lane modes a snapshot is taken from.
pub(crate) struct View<'a, M: TimeMap + ?Sized> {
    /// The installed timeline.
    pub flat: &'a Flat,
    /// The tempo map.
    pub map: &'a M,
    /// One mode per lane of `flat`, or `None` for every lane on its arrangement.
    pub modes: Option<&'a [LaneMode]>,
}

impl<M: TimeMap + ?Sized> View<'_, M> {
    /// The mode of lane `lane`.
    fn mode(&self, lane: usize) -> LaneMode {
        self.modes.map_or(LaneMode::Arrangement, |m| m[lane])
    }
}

/// A run of automation: the value from a position until the next automation event is due.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ParamRun {
    /// The value at the run's start.
    pub value: f32,
    /// The lane clock at which the next automation event is due, or `None` if the value
    /// holds for good.
    pub until: Option<Ticks>,
    /// The value reached at `until`.
    pub to: f32,
    /// How the value moves. [`Curve::Hold`] means it does not.
    pub shape: Curve,
}

impl ParamRun {
    /// A value that holds until `until`.
    const fn hold(value: f32, until: Option<Ticks>) -> Self {
        Self {
            value,
            until,
            to: value,
            shape: Curve::Hold,
        }
    }

    /// The run inside a region, at relative position `r` of inner pass `ip`.
    ///
    /// It ends at the next point, or at relative position `limit`, whichever comes first.
    fn along(
        points: &[Point],
        ip: &InnerPass,
        r: Ticks,
        limit: Option<Ticks>,
        origin: Ticks,
    ) -> Self {
        let s = ip.src_of(r);
        let src_limit = limit.map_or(UNBOUNDED, |l| ip.src_of(l));
        let run = geometry::run(points, s, src_limit);
        let until = (run.until < UNBOUNDED).then(|| origin + ip.rel_of(run.until));
        Self {
            value: run.value,
            until,
            to: run.to,
            shape: run.shape,
        }
    }

    /// The ramp to send with this run's value, for a lane in `mode` playing `pass`.
    pub(crate) fn ramp<M: TimeMap + ?Sized>(&self, map: &M, mode: LaneMode, pass: &Pass) -> Ramp {
        match (self.shape, self.until) {
            (Curve::Linear, Some(u)) => Ramp::Linear {
                until: clock_frame(map, mode, pass, u),
                to: self.to,
            },
            (Curve::Exponential, Some(u)) => Ramp::Exponential {
                until: clock_frame(map, mode, pass, u),
                to: self.to,
            },
            _ => Ramp::Step,
        }
    }
}

/// The smaller of two optional limits.
fn min_opt(a: Option<Ticks>, b: Option<Ticks>) -> Option<Ticks> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// The value an automation region leaves behind at its end, or `None` for a region that is
/// not automation or never ends.
fn left_value(flat: &Flat, region: &FlatRegion) -> Option<f32> {
    let Content::Automation { points, window } = region.content else {
        return None;
    };
    let len = region.length?;
    let s = TickGeom::new(window).source_before(len);
    Some(geometry::value_before(&flat.points[points.range()], s))
}

/// The automation run of lane `lane` from `pos`.
///
/// **The value.**
/// - Inside a region (`origin ≤ clock < end`), it is the content's value.
/// - Outside every region, it holds the value the latest earlier region left behind, or
///   the lane default if there is none.
/// - A stopped lane holds the default.
///
/// **Where the run ends.** At the first of these:
/// - the next point;
/// - the inner pass's wrap;
/// - the region's end;
/// - the next region's start.
///
/// A moving run also ends at the transport pass's end. With `split_tempo` set, it ends at
/// the next tempo change too: a ramp linear in ticks is linear in frames only while the
/// tempo is constant. A hold is never split, because nothing moves.
pub(crate) fn param_run<M: TimeMap + ?Sized>(
    view: &View<'_, M>,
    lane: usize,
    pos: &Position,
    split_tempo: bool,
) -> ParamRun {
    let flat = view.flat;
    let LaneKind::Automation { default, .. } = flat.lanes[lane].kind else {
        return ParamRun::hold(0.0, None);
    };
    let mode = view.mode(lane);
    let c = clock(mode, pos);
    let (region, origin) = match mode {
        LaneMode::Stopped => return ParamRun::hold(default, None),
        LaneMode::Arrangement => {
            let span = flat.lanes[lane].regions;
            let k = flat.placed_from(lane, c);
            let exists = k < span.end as usize;
            if !(exists && flat.regions[k].start <= c) {
                let next = exists.then(|| flat.regions[k].start);
                let value = if k > span.start as usize {
                    left_value(flat, &flat.regions[k - 1]).unwrap_or(default)
                } else {
                    default
                };
                return ParamRun::hold(value, next);
            }
            (flat.regions[k], flat.regions[k].start)
        }
        LaneMode::Clip { clip, launched, .. } => {
            let region = flat.clips[clip as usize];
            if region.length.is_some_and(|l| c - launched >= l) {
                return ParamRun::hold(left_value(flat, &region).unwrap_or(default), None);
            }
            (region, launched)
        }
    };
    let Content::Automation { points, window } = region.content else {
        return ParamRun::hold(default, None);
    };
    let pts = &flat.points[points.range()];
    let r = (c - origin).max(0);
    let ip = TickGeom::new(window).pass_at(r);
    let limit = min_opt(ip.rel_end(), region.length);
    let run = ParamRun::along(pts, &ip, r, limit, origin);
    if run.shape != Curve::Hold
        && let Some(until) = run.until
    {
        let mut cap = pos.pass.to.map(|to| to_clock(mode, &pos.pass, to));
        if split_tempo && let Some(tc) = view.map.next_tempo_change(pos.tick) {
            cap = min_opt(cap, Some(to_clock(mode, &pos.pass, tc)));
        }
        if let Some(cap) = cap
            && cap > c
            && cap < until
        {
            return ParamRun::along(pts, &ip, r, Some(cap - origin), origin);
        }
    }
    run
}

/// A region sounding on a lane at a position: `origin < clock ≤ end`.
#[derive(Clone, Copy, Debug)]
struct Sounding {
    lane: u32,
    lane_id: LaneId,
    at: RegionRef,
    region: FlatRegion,
    origin: Ticks,
    r: Ticks,
}

/// The region sounding or ending on lane `lane` at `pos`, if any.
fn sounding<M: TimeMap + ?Sized>(
    view: &View<'_, M>,
    lane: usize,
    pos: &Position,
) -> Option<Sounding> {
    let flat = view.flat;
    let mode = view.mode(lane);
    let c = clock(mode, pos);
    let (at, region, origin) = match mode {
        LaneMode::Stopped => return None,
        LaneMode::Arrangement => {
            let span = flat.lanes[lane].regions;
            let k = flat.placed_from(lane, c);
            let k = if k < span.end as usize && flat.regions[k].start < c {
                k
            } else if k > span.start as usize && flat.regions[k - 1].end_tick() == c {
                k - 1
            } else {
                return None;
            };
            let region = flat.regions[k];
            (RegionRef::Placed(k as u32), region, region.start)
        }
        LaneMode::Clip { clip, launched, .. } => {
            (RegionRef::Clip(clip), flat.clips[clip as usize], launched)
        }
    };
    let r = c - origin;
    if r <= 0 || region.length.is_some_and(|l| r > l) {
        return None;
    }
    Some(Sounding {
        lane: lane as u32,
        lane_id: flat.lanes[lane].id,
        at,
        region,
        origin,
        r,
    })
}

/// A region in a snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SnapRegion {
    /// Its lane's index in [`Flat::lanes`].
    pub lane: u32,
    /// Its lane's id.
    pub lane_id: LaneId,
    /// Where it lives in the flat timeline.
    pub at: RegionRef,
    /// Its id.
    pub id: RegionId,
    /// Its content version.
    pub version: u32,
    /// The lane clock at which it began.
    pub origin: Ticks,
    /// The lane clock at which it ends, or `None` for a clip that runs until stopped.
    pub end: Option<Ticks>,
    /// Its source position at the snapshot, after any wrap there.
    pub source: SourcePos,
    /// It ends exactly at the snapshot.
    pub ending: bool,
    /// It wraps exactly at the snapshot.
    pub wraps_here: bool,
}

/// A held note in a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SnapNote {
    /// Its lane's index in [`Flat::lanes`].
    pub lane: u32,
    /// Its lane's id.
    pub lane_id: LaneId,
    /// Its region's id.
    pub region: RegionId,
    /// Its id.
    pub id: NoteId,
    /// Its key.
    pub key: u8,
    /// Its velocity.
    pub velocity: u16,
    /// The lane clock at which it ends, after truncation.
    pub off: Ticks,
    /// It ends exactly at the snapshot.
    pub ending: bool,
}

impl SnapNote {
    /// The note's identity across two snapshots.
    fn ident(&self) -> (LaneId, RegionId, NoteId) {
        (self.lane_id, self.region, self.id)
    }
}

/// An automation lane in a snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SnapParam {
    /// The lane's index in [`Flat::lanes`].
    pub lane: u32,
    /// The lane's id.
    pub lane_id: LaneId,
    /// The parameter.
    pub param: ParamId,
    /// The lane's mode.
    pub mode: LaneMode,
    /// The run from the snapshot.
    pub run: ParamRun,
}

/// The state at a position, in buffers sized at creation.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pos: Option<Position>,
    /// Sounding and ending regions, by lane id.
    pub regions: Vec<SnapRegion>,
    /// Held and ending notes, by lane id, region id and note id.
    pub notes: Vec<SnapNote>,
    /// Every automation lane's run, by lane id.
    pub params: Vec<SnapParam>,
}

impl Snapshot {
    /// An empty snapshot holding up to the capacities' worth of state.
    pub(crate) fn new(caps: &Caps) -> Self {
        Self {
            pos: None,
            regions: Vec::with_capacity(caps.lanes),
            notes: Vec::with_capacity(caps.notes),
            params: Vec::with_capacity(caps.lanes),
        }
    }

    /// Empties it: the state of a stopped transport.
    pub(crate) fn clear(&mut self) {
        self.pos = None;
        self.regions.clear();
        self.notes.clear();
        self.params.clear();
    }

    /// The position it was captured at, or `None` if it is empty.
    pub(crate) fn position(&self) -> Option<Position> {
        self.pos
    }

    /// Fills it with the state of `view` at `pos`. Never allocates.
    ///
    /// `split_tempo` is passed to [`param_run`].
    pub(crate) fn capture<M: TimeMap + ?Sized>(
        &mut self,
        view: &View<'_, M>,
        pos: Position,
        split_tempo: bool,
    ) {
        self.clear();
        self.pos = Some(pos);
        for (lane, fl) in view.flat.lanes.iter().enumerate() {
            let mode = view.mode(lane);
            if let Some(s) = sounding(view, lane, &pos) {
                self.regions.push(region_entry(view, &s, mode, &pos));
                if let Content::Notes { notes, window } = s.region.content {
                    let g = TickGeom::new(window);
                    let ip = g.pass_at(s.r);
                    self.push_held(view.flat, &s, notes, &ip);
                    if ip.index > 0 && ip.rel_start == s.r {
                        // Notes of the previous pass, ended by the wrap at this position.
                        self.push_held(view.flat, &s, notes, &g.pass_at(s.r - 1));
                    }
                }
            }
            if let LaneKind::Automation { param, .. } = fl.kind {
                self.params.push(SnapParam {
                    lane: lane as u32,
                    lane_id: fl.id,
                    param,
                    mode,
                    run: param_run(view, lane, &pos, split_tempo),
                });
            }
        }
        self.regions.sort_unstable_by_key(|r| r.lane_id);
        self.notes.sort_unstable_by_key(SnapNote::ident);
        self.params.sort_unstable_by_key(|p| p.lane_id);
    }

    /// Adds the notes of inner pass `ip` that started before `s.r` and have not ended
    /// before it.
    fn push_held(&mut self, flat: &Flat, s: &Sounding, span: Span, ip: &InnerPass) {
        let from = ip.src_start;
        let at = ip.src_of(s.r);
        let notes = &flat.notes[span.range()];
        let reach = &flat.note_reach[span.range()];
        let hi = notes.partition_point(|n| n.start < at);
        let by_start = notes[..hi].partition_point(|n| n.start < from);
        let by_reach = reach[..hi].partition_point(|&e| e < at);
        for n in &notes[by_start.max(by_reach)..hi] {
            if n.end < at {
                continue;
            }
            let Some((on, off)) = ip.note_span(n.start, n.end, s.region.length) else {
                continue;
            };
            if on < s.r && off >= s.r {
                self.notes.push(SnapNote {
                    lane: s.lane,
                    lane_id: s.lane_id,
                    region: s.region.id,
                    id: n.id,
                    key: n.key,
                    velocity: n.velocity,
                    off: s.origin + off,
                    ending: off == s.r,
                });
            }
        }
    }

    /// Every buffer's capacity, to check that capturing never grows one.
    #[cfg(test)]
    fn capacities(&self) -> [usize; 3] {
        [
            self.regions.capacity(),
            self.notes.capacity(),
            self.params.capacity(),
        ]
    }
}

/// The snapshot entry of a sounding region.
fn region_entry<M: TimeMap + ?Sized>(
    view: &View<'_, M>,
    s: &Sounding,
    mode: LaneMode,
    pos: &Position,
) -> SnapRegion {
    let (source, wraps_here) = match s.region.content {
        Content::Audio { rate, window } => {
            let g = AudioGeom::new(window, rate, view.map.sample_rate());
            let d = audio_offset(view.map, mode, &s.region, pos);
            let wraps = d > 0 && g.next_wrap_after(d - 1).is_some_and(|(_, f)| f == d);
            (SourcePos::Frame(g.source_at(d)), wraps)
        }
        Content::Notes { window, .. } | Content::Automation { window, .. } => {
            let ip = TickGeom::new(window).pass_at(s.r);
            (
                SourcePos::Tick(ip.src_of(s.r)),
                ip.index > 0 && ip.rel_start == s.r,
            )
        }
    };
    let end = s.region.length.map(|l| s.origin + l);
    SnapRegion {
        lane: s.lane,
        lane_id: s.lane_id,
        at: s.at,
        id: s.region.id,
        version: s.region.version,
        origin: s.origin,
        end,
        source,
        ending: end == Some(s.origin + s.r),
        wraps_here,
    }
}

/// How a burst is framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BurstSpec {
    /// Emit a [`Body::Splice`] first: events at or after the frame are being retracted.
    pub splice: bool,
    /// The transport mark to emit, if any.
    pub mark: Option<TransportMark>,
    /// The cause given to every off, stop and start.
    pub cause: Cause,
    /// Never keep a placed region: a seek or a loop jump restarts the arrangement.
    pub restart_placed: bool,
}

/// The events at one boundary, drained into plans as room allows.
#[derive(Clone, Debug)]
pub(crate) struct Burst {
    frame: Frame,
    bodies: Vec<Body>,
    next: usize,
    kept: Vec<LaneId>,
}

impl Burst {
    /// An empty burst with room for the largest boundary the capacities allow.
    pub(crate) fn new(caps: &Caps) -> Self {
        Self {
            frame: 0,
            bodies: Vec::with_capacity(2 + 2 * caps.notes + 3 * caps.lanes),
            next: 0,
            kept: Vec::with_capacity(caps.lanes),
        }
    }

    /// The frame of its events.
    pub(crate) fn frame(&self) -> Frame {
        self.frame
    }

    /// Whether every event has been drained.
    pub(crate) fn is_done(&self) -> bool {
        self.next >= self.bodies.len()
    }

    /// Empties it.
    pub(crate) fn clear(&mut self) {
        self.bodies.clear();
        self.next = 0;
        self.kept.clear();
    }

    /// Lists the events that take the graph from `old` to `new` at frame `at`. Never
    /// allocates.
    ///
    /// Either snapshot may be empty: `old` when the transport was stopped, `new` when it
    /// stops.
    ///
    /// **Order:**
    /// 1. the splice and the transport mark, as `spec` asks;
    /// 2. offs for old notes not kept;
    /// 3. stops for old regions not kept;
    /// 4. starts for new regions not kept and not ending;
    /// 5. a `Param` for every automation lane in `new`;
    /// 6. chased ons for new notes not kept and not ending.
    ///
    /// Within each kind the order is by lane id, then region id, then note id.
    ///
    /// **Kept.**
    /// - A region is kept when it has the same lane, id, version and source position in
    ///   both states, does not end at the boundary in `new`, wraps at the boundary in
    ///   neither, and is not placed while `spec.restart_placed` is set.
    /// - A note is kept when its region is kept and it is held, not ending, in `new`.
    pub(crate) fn build<M: TimeMap + ?Sized>(
        &mut self,
        spec: &BurstSpec,
        old: &Snapshot,
        new: &Snapshot,
        map: &M,
        at: Frame,
    ) {
        self.clear();
        self.frame = at;
        if spec.splice {
            self.bodies.push(Body::Splice);
        }
        if let Some(mark) = spec.mark {
            self.bodies.push(Body::Transport(mark));
        }
        self.mark_kept(spec, old, new);

        let mut j = 0;
        for n in &old.notes {
            while j < new.notes.len() && new.notes[j].ident() < n.ident() {
                j += 1;
            }
            let kept = new
                .notes
                .get(j)
                .is_some_and(|m| m.ident() == n.ident() && !m.ending)
                && self.is_kept(n.lane_id);
            if !kept {
                self.bodies.push(Body::NoteOff {
                    lane: n.lane_id,
                    region: n.region,
                    note: n.id,
                    cause: spec.cause,
                });
            }
        }
        for r in &old.regions {
            if !self.is_kept(r.lane_id) {
                self.bodies.push(Body::RegionStop {
                    lane: r.lane_id,
                    region: r.id,
                    cause: spec.cause,
                });
            }
        }
        for r in &new.regions {
            if !r.ending && !self.is_kept(r.lane_id) {
                self.bodies.push(Body::RegionStart {
                    lane: r.lane_id,
                    region: r.id,
                    source: r.source,
                    cause: spec.cause,
                });
            }
        }
        if let Some(pos) = new.position() {
            for p in &new.params {
                self.bodies.push(Body::Param {
                    lane: p.lane_id,
                    param: p.param,
                    value: p.run.value,
                    ramp: p.run.ramp(map, p.mode, &pos.pass),
                });
            }
        }
        let mut j = 0;
        for n in &new.notes {
            if n.ending {
                continue;
            }
            while j < old.notes.len() && old.notes[j].ident() < n.ident() {
                j += 1;
            }
            let kept =
                self.is_kept(n.lane_id) && old.notes.get(j).is_some_and(|o| o.ident() == n.ident());
            if !kept {
                self.bodies.push(Body::NoteOn {
                    lane: n.lane_id,
                    region: n.region,
                    note: n.id,
                    key: n.key,
                    velocity: n.velocity,
                    chased: true,
                });
            }
        }
    }

    /// Records the lanes whose region is kept, in increasing id order.
    fn mark_kept(&mut self, spec: &BurstSpec, old: &Snapshot, new: &Snapshot) {
        let mut j = 0;
        for o in &old.regions {
            while j < new.regions.len() && new.regions[j].lane_id < o.lane_id {
                j += 1;
            }
            let Some(n) = new.regions.get(j).filter(|n| n.lane_id == o.lane_id) else {
                continue;
            };
            let placed =
                matches!(o.at, RegionRef::Placed(_)) || matches!(n.at, RegionRef::Placed(_));
            let same = o.id == n.id && o.version == n.version && o.source == n.source;
            if same
                && !(spec.restart_placed && placed)
                && !o.wraps_here
                && !n.wraps_here
                && !n.ending
            {
                self.kept.push(o.lane_id);
            }
        }
    }

    /// Whether the lane's region is kept.
    fn is_kept(&self, lane: LaneId) -> bool {
        self.kept.binary_search(&lane).is_ok()
    }

    /// Appends as many of its remaining events as `plan` has room for, stamped with
    /// `generation`, and returns how many it appended.
    pub(crate) fn drain(&mut self, plan: &mut Plan, generation: Generation) -> usize {
        let mut count = 0;
        while self.next < self.bodies.len() {
            let e = Event {
                frame: self.frame,
                generation,
                body: self.bodies[self.next],
            };
            if !plan.push(e) {
                break;
            }
            self.next += 1;
            count += 1;
        }
        count
    }

    /// Every event it lists, drained or not.
    #[cfg(test)]
    fn bodies(&self) -> &[Body] {
        &self.bodies
    }
}

/// A region sounding at a chased position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChasedRegion {
    /// Its lane.
    pub lane: LaneId,
    /// The region.
    pub region: RegionId,
    /// Where in its source it is at the position.
    ///
    /// This is what playing continuously from the region's start gives.
    pub source: SourcePos,
}

/// A note held across a chased position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChasedNote {
    /// Its lane.
    pub lane: LaneId,
    /// Its region.
    pub region: RegionId,
    /// The note.
    pub note: NoteId,
    /// Its key.
    pub key: u8,
    /// Its velocity.
    pub velocity: u16,
    /// The timeline tick at which it ends.
    ///
    /// This is its own end, cut short by the end of its region or of the loop pass it
    /// started in.
    pub ends_at: Ticks,
}

/// An automated parameter at a chased position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChasedParam {
    /// Its automation lane.
    pub lane: LaneId,
    /// The parameter.
    pub param: ParamId,
    /// Its value at the position.
    pub value: f32,
    /// The ramp in progress, as the timeline tick it ends at, the value it reaches there,
    /// and its curve. `None` if the value holds.
    pub towards: Option<(Ticks, f32, Curve)>,
}

/// The state of the arrangement at a timeline position, filled by
/// [`crate::Sequencer::chase`] into buffers allocated once.
///
/// **What it reports.**
/// - It equals what playing the timeline from tick 0 up to the position would have left
///   sounding, with no transport loop and no launched clips.
/// - It holds the regions and notes that started before the position and end after it.
/// - Things that start exactly at the position are not reported: playing from there
///   starts them.
/// - Things that end exactly there are not reported either.
/// - Every automated parameter is reported with its value at the position.
///
/// Each list is sorted by lane id, then region id, then note id.
#[derive(Clone, Debug)]
pub struct Chase {
    snap: Snapshot,
    tick: Ticks,
    regions: Vec<ChasedRegion>,
    notes: Vec<ChasedNote>,
    params: Vec<ChasedParam>,
}

impl Chase {
    /// Buffers for any timeline a sequencer created with `caps` can hold.
    pub fn with_caps(caps: &Caps) -> Self {
        Self {
            snap: Snapshot::new(caps),
            tick: 0,
            regions: Vec::with_capacity(caps.lanes),
            notes: Vec::with_capacity(caps.notes),
            params: Vec::with_capacity(caps.lanes),
        }
    }

    /// The timeline position last chased.
    pub fn tick(&self) -> Ticks {
        self.tick
    }

    /// The regions sounding across the position.
    pub fn regions(&self) -> &[ChasedRegion] {
        &self.regions
    }

    /// The notes held across the position.
    pub fn notes(&self) -> &[ChasedNote] {
        &self.notes
    }

    /// Every automated parameter at the position.
    pub fn params(&self) -> &[ChasedParam] {
        &self.params
    }

    /// Fills it with the arrangement's state at `at`, moved into `[0, MAX_TICKS]`. Never
    /// allocates.
    pub(crate) fn fill<M: TimeMap + ?Sized>(&mut self, flat: &Flat, map: &M, at: Ticks) {
        let at = at.clamp(0, MAX_TICKS);
        let pos = Segment::new(map, map.frame_at(at), at, at, None).start();
        let view = View {
            flat,
            map,
            modes: None,
        };
        self.snap.capture(&view, pos, false);
        self.tick = at;
        self.regions.clear();
        self.notes.clear();
        self.params.clear();
        for r in self.snap.regions.iter().filter(|r| !r.ending) {
            self.regions.push(ChasedRegion {
                lane: r.lane_id,
                region: r.id,
                source: r.source,
            });
        }
        for n in self.snap.notes.iter().filter(|n| !n.ending) {
            self.notes.push(ChasedNote {
                lane: n.lane_id,
                region: n.region,
                note: n.id,
                key: n.key,
                velocity: n.velocity,
                ends_at: n.off,
            });
        }
        for p in &self.snap.params {
            let towards = match (p.run.shape, p.run.until) {
                (Curve::Hold, _) | (_, None) => None,
                (shape, Some(u)) => Some((u, p.run.to, shape)),
            };
            self.params.push(ChasedParam {
                lane: p.lane_id,
                param: p.param,
                value: p.run.value,
                towards,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AudioId, AudioSource, Clip, Lane, Note, Region, Source, Timeline, Window};
    use crate::testmap::TestMap;
    use crate::time::PPQ;

    fn installed(tl: &Timeline) -> Flat {
        let mut flat = Flat::new(&Caps::fitting(tl));
        flat.load(tl).expect("valid timeline");
        flat
    }

    /// The position of `tick` when playing from tick 0 at frame 0.
    fn at(map: &TestMap, tick: Ticks) -> Position {
        Segment::new(map, 0, 0, 0, None).at_elapsed(map, tick)
    }

    /// One note lane: region 10 over [0, 8 beats), looping 4 beats of content.
    ///
    /// The notes:
    /// - note 1 at 0 for a beat;
    /// - note 2 at ½ beat for 4 beats, cut at each wrap;
    /// - note 3 at 3 beats for a beat, ending exactly at the wrap.
    fn notes_timeline() -> Timeline {
        let notes = vec![
            Note::new(NoteId(1), 0, PPQ, 60, 100),
            Note::new(NoteId(2), PPQ / 2, 4 * PPQ, 62, 100),
            Note::new(NoteId(3), 3 * PPQ, PPQ, 64, 100),
        ];
        let region = Region::new(
            RegionId(10),
            0,
            8 * PPQ,
            Source::Notes {
                notes,
                len: 4 * PPQ,
                window: Window::looped(0, 0, 4 * PPQ),
            },
        );
        Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
            ..Timeline::default()
        }
    }

    fn held(snap: &Snapshot) -> Vec<(u32, Ticks, bool)> {
        snap.notes
            .iter()
            .map(|n| (n.id.0, n.off, n.ending))
            .collect()
    }

    #[test]
    fn held_notes_follow_the_rule() {
        let tl = notes_timeline();
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let mut snap = Snapshot::new(&Caps::fitting(&tl));

        // Note 2 starts here: it is not held, playback starts it.
        snap.capture(&view, at(&map, PPQ / 2), true);
        assert_eq!(held(&snap), [(1, PPQ, false)]);

        snap.capture(&view, at(&map, 2 * PPQ), true);
        assert_eq!(held(&snap), [(2, 4 * PPQ, false)]);

        // At the wrap: notes 2 and 3 end here; note 1 starts here.
        snap.capture(&view, at(&map, 4 * PPQ), true);
        assert_eq!(held(&snap), [(2, 4 * PPQ, true), (3, 4 * PPQ, true)]);
        let r = snap.regions[0];
        assert_eq!(
            (r.source, r.wraps_here, r.ending),
            (SourcePos::Tick(0), true, false)
        );

        snap.capture(&view, at(&map, 5 * PPQ), true);
        assert_eq!(held(&snap), [(1, 5 * PPQ, true), (2, 8 * PPQ, false)]);

        // At the region's end: everything ends here.
        snap.capture(&view, at(&map, 8 * PPQ), true);
        assert_eq!(held(&snap), [(2, 8 * PPQ, true), (3, 8 * PPQ, true)]);
        assert!(snap.regions[0].ending);

        snap.capture(&view, at(&map, 8 * PPQ + 1), true);
        assert!(snap.regions.is_empty() && snap.notes.is_empty());
    }

    #[test]
    fn a_clip_runs_on_elapsed_time() {
        let clip = Clip::new(
            RegionId(30),
            Some(2 * PPQ),
            Source::Notes {
                notes: vec![Note::new(NoteId(1), 0, 4 * PPQ, 60, 90)],
                len: 4 * PPQ,
                window: Window::at(0),
            },
        );
        let tl = Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_clip(clip)],
            ..Timeline::default()
        };
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let modes = [LaneMode::Clip {
            clip: 0,
            launched: 10 * PPQ,
            frame: 0,
        }];
        let view = View {
            flat: &flat,
            map: &map,
            modes: Some(&modes),
        };
        let pos = Segment::new(&map, 0, 0, 10 * PPQ, None).at_elapsed(&map, 11 * PPQ);
        assert_eq!(pos.tick, PPQ);
        let mut snap = Snapshot::new(&Caps::fitting(&tl));
        snap.capture(&view, pos, true);
        let r = snap.regions[0];
        assert_eq!(r.at, RegionRef::Clip(0));
        assert_eq!(
            (r.origin, r.end, r.source),
            (10 * PPQ, Some(12 * PPQ), SourcePos::Tick(PPQ))
        );
        assert_eq!(held(&snap), [(1, 12 * PPQ, false)]);
    }

    #[test]
    fn public_chase_leaves_out_what_ends_or_starts_here() {
        let tl = notes_timeline();
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let mut chase = Chase::with_caps(&Caps::fitting(&tl));
        chase.fill(&flat, &map, 5 * PPQ);
        assert_eq!(chase.tick(), 5 * PPQ);
        assert_eq!(
            chase.regions(),
            &[ChasedRegion {
                lane: LaneId(1),
                region: RegionId(10),
                source: SourcePos::Tick(PPQ),
            }]
        );
        assert_eq!(
            chase.notes(),
            &[ChasedNote {
                lane: LaneId(1),
                region: RegionId(10),
                note: NoteId(2),
                key: 62,
                velocity: 100,
                ends_at: 8 * PPQ,
            }]
        );
        chase.fill(&flat, &map, 4 * PPQ);
        assert!(chase.notes().is_empty());
        assert_eq!(chase.regions().len(), 1);
        chase.fill(&flat, &map, -5);
        assert_eq!((chase.tick(), chase.regions().len()), (0, 0));
    }

    fn spec(splice: bool, mark: Option<TransportMark>, cause: Cause, restart: bool) -> BurstSpec {
        BurstSpec {
            splice,
            mark,
            cause,
            restart_placed: restart,
        }
    }

    #[test]
    fn bursts_take_the_graph_from_one_state_to_the_other() {
        let tl = notes_timeline();
        let caps = Caps::fitting(&tl);
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let lane = LaneId(1);
        let region = RegionId(10);
        let off = |n: u32, cause| Body::NoteOff {
            lane,
            region,
            note: NoteId(n),
            cause,
        };
        let (mut old, mut new) = (Snapshot::new(&caps), Snapshot::new(&caps));
        let mut burst = Burst::new(&caps);

        // An edit that changes nothing keeps the region and note 2. It re-emits the
        // retracted off of note 1, which ends here.
        let p5 = at(&map, 5 * PPQ);
        old.capture(&view, p5, true);
        new.capture(&view, p5, true);
        burst.build(
            &spec(true, None, Cause::Edit, false),
            &old,
            &new,
            &map,
            p5.frame,
        );
        assert_eq!(burst.frame(), p5.frame);
        assert_eq!(burst.bodies(), &[Body::Splice, off(1, Cause::Edit)]);

        // A jump restarts the arrangement and chases note 2.
        let p2 = at(&map, 2 * PPQ);
        new.capture(&view, p2, true);
        let jumped = TransportMark::Jumped {
            from: 5 * PPQ,
            to: 2 * PPQ,
        };
        burst.build(
            &spec(false, Some(jumped), Cause::Transport, true),
            &old,
            &new,
            &map,
            p5.frame,
        );
        let want = [
            Body::Transport(jumped),
            off(1, Cause::Transport),
            off(2, Cause::Transport),
            Body::RegionStop {
                lane,
                region,
                cause: Cause::Transport,
            },
            Body::RegionStart {
                lane,
                region,
                source: SourcePos::Tick(2 * PPQ),
                cause: Cause::Transport,
            },
            Body::NoteOn {
                lane,
                region,
                note: NoteId(2),
                key: 62,
                velocity: 100,
                chased: true,
            },
        ];
        assert_eq!(burst.bodies(), &want);

        // Drained in pieces, it resumes where it stopped.
        let mut plan = Plan::with_capacity(4);
        assert_eq!(burst.drain(&mut plan, Generation(3)), 4);
        assert!(!burst.is_done());
        plan.clear();
        assert_eq!(burst.drain(&mut plan, Generation(3)), 2);
        assert!(burst.is_done());
        assert_eq!(plan.events()[1].body, want[5]);
        assert_eq!(plan.events()[1].generation, Generation(3));

        // A stop ends everything.
        let mut empty = Snapshot::new(&caps);
        empty.clear();
        let stopped = TransportMark::Stopped { at: 2 * PPQ };
        burst.build(
            &spec(false, Some(stopped), Cause::Transport, false),
            &new,
            &empty,
            &map,
            p2.frame,
        );
        assert_eq!(
            burst.bodies(),
            &[
                Body::Transport(stopped),
                off(2, Cause::Transport),
                Body::RegionStop {
                    lane,
                    region,
                    cause: Cause::Transport,
                },
            ]
        );

        // Playing from a wrap starts the region at the loop start; the notes ending there
        // are not chased.
        let p4 = at(&map, 4 * PPQ);
        new.capture(&view, p4, true);
        let started = TransportMark::Started { at: 4 * PPQ };
        burst.build(
            &spec(false, Some(started), Cause::Transport, false),
            &empty,
            &new,
            &map,
            p4.frame,
        );
        assert_eq!(
            burst.bodies(),
            &[
                Body::Transport(started),
                Body::RegionStart {
                    lane,
                    region,
                    source: SourcePos::Tick(0),
                    cause: Cause::Transport,
                },
            ]
        );
    }

    #[test]
    fn a_region_wrapping_at_an_edit_is_restarted() {
        let tl = notes_timeline();
        let caps = Caps::fitting(&tl);
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let p4 = at(&map, 4 * PPQ);
        let (mut old, mut new) = (Snapshot::new(&caps), Snapshot::new(&caps));
        old.capture(&view, p4, true);
        new.capture(&view, p4, true);
        let mut burst = Burst::new(&caps);
        burst.build(
            &spec(true, None, Cause::Edit, false),
            &old,
            &new,
            &map,
            p4.frame,
        );
        let kinds: Vec<&str> = burst
            .bodies()
            .iter()
            .map(|b| match b {
                Body::Splice => "splice",
                Body::NoteOff { .. } => "off",
                Body::RegionStop { .. } => "stop",
                Body::RegionStart { .. } => "start",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["splice", "off", "off", "stop", "start"]);
    }

    /// An automation lane with a region over [1, 5 beats).
    ///
    /// The content ramps linearly from 0 to 1 over two beats, then holds 1. The tempo drops
    /// to 60 bpm at beat 2.
    fn automation() -> (Timeline, TestMap) {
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
        let tl = Timeline {
            lanes: vec![lane],
            ..Timeline::default()
        };
        (
            tl,
            TestMap::new(48_000, 120_000).with_tempo(2 * PPQ, 60_000),
        )
    }

    #[test]
    fn automation_runs_split_where_they_must() {
        let (tl, map) = automation();
        let flat = installed(&tl);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let run = |tick, split| param_run(&view, 0, &at(&map, tick), split);

        assert_eq!(run(0, true), ParamRun::hold(0.5, Some(PPQ)));

        let r = run(PPQ, true);
        assert_eq!(
            r,
            ParamRun {
                value: 0.0,
                until: Some(2 * PPQ),
                to: 0.5,
                shape: Curve::Linear
            }
        );
        let pos = at(&map, PPQ);
        assert_eq!(
            r.ramp(&map, LaneMode::Arrangement, &pos.pass),
            Ramp::Linear {
                until: 48_000,
                to: 0.5
            }
        );
        assert_eq!(run(PPQ, false).until, Some(3 * PPQ));
        assert_eq!(run(PPQ, false).to, 1.0);

        let r = run(2 * PPQ, true);
        assert_eq!((r.value, r.until, r.to), (0.5, Some(3 * PPQ), 1.0));
        let pos = at(&map, 2 * PPQ);
        assert_eq!(
            r.ramp(&map, LaneMode::Arrangement, &pos.pass),
            Ramp::Linear {
                until: 96_000,
                to: 1.0
            }
        );

        assert_eq!(run(4 * PPQ, true), ParamRun::hold(1.0, Some(5 * PPQ)));
        assert_eq!(run(6 * PPQ, true), ParamRun::hold(1.0, None));

        let modes = [LaneMode::Stopped];
        let stopped = View {
            flat: &flat,
            map: &map,
            modes: Some(&modes),
        };
        assert_eq!(
            param_run(&stopped, 0, &at(&map, 2 * PPQ), true),
            ParamRun::hold(0.5, None)
        );
    }

    #[test]
    fn chased_params_report_the_ramp_in_progress() {
        let (tl, map) = automation();
        let flat = installed(&tl);
        let mut chase = Chase::with_caps(&Caps::fitting(&tl));
        chase.fill(&flat, &map, 2 * PPQ);
        assert_eq!(
            chase.params(),
            &[ChasedParam {
                lane: LaneId(4),
                param: ParamId(5),
                value: 0.5,
                towards: Some((3 * PPQ, 1.0, Curve::Linear)),
            }]
        );
        chase.fill(&flat, &map, 0);
        assert_eq!(chase.params()[0].towards, None);
        assert_eq!(chase.params()[0].value, 0.5);
    }

    #[test]
    fn audio_positions_and_wraps() {
        let region = Region::new(
            RegionId(20),
            0,
            4 * PPQ,
            Source::Audio {
                id: AudioId(1),
                window: Window::looped(0, 0, 24_000),
            },
        );
        let tl = Timeline {
            lanes: vec![Lane::new(LaneId(2), LaneKind::Audio).with_region(region)],
            sources: vec![AudioSource {
                id: AudioId(1),
                frames: 48_000,
                sample_rate: 48_000,
            }],
            ..Timeline::default()
        };
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let mut snap = Snapshot::new(&Caps::fitting(&tl));
        let frame = |w| SourcePos::Frame(crate::event::SourceFrame::from_whole(w));
        snap.capture(&view, at(&map, PPQ / 2), true);
        assert_eq!(
            (snap.regions[0].source, snap.regions[0].wraps_here),
            (frame(12_000), false)
        );
        snap.capture(&view, at(&map, PPQ), true);
        assert_eq!(
            (snap.regions[0].source, snap.regions[0].wraps_here),
            (frame(0), true)
        );
        snap.capture(&view, at(&map, 2 * PPQ), true);
        assert_eq!(
            (snap.regions[0].source, snap.regions[0].wraps_here),
            (frame(0), true)
        );
        snap.capture(&view, at(&map, 3 * PPQ), true);
        assert_eq!(
            (snap.regions[0].source, snap.regions[0].wraps_here),
            (frame(0), true)
        );
        snap.capture(&view, at(&map, 3 * PPQ + PPQ / 4), true);
        assert_eq!(
            (snap.regions[0].source, snap.regions[0].wraps_here),
            (frame(6_000), false)
        );
    }

    #[test]
    fn capturing_never_grows_a_buffer() {
        let tl = notes_timeline();
        let flat = installed(&tl);
        let map = TestMap::new(48_000, 120_000);
        let view = View {
            flat: &flat,
            map: &map,
            modes: None,
        };
        let mut snap = Snapshot::new(&Caps::fitting(&tl));
        let before = snap.capacities();
        for k in 0..40 {
            snap.capture(&view, at(&map, k * PPQ / 4), true);
            assert_eq!(snap.capacities(), before);
        }
    }
}
