//! The control-thread compiler: commands, launches and compilation.
//!
//! # State
//!
//! The sequencer keeps the commands it is given as a *journal* of state changes, each at
//! an effective frame, on top of a *base* state. The stream is a pure function of three
//! things:
//! - the base;
//! - the journal;
//! - the launches.
//!
//! Compiling produces a prefix of that stream.
//!
//! - **Latest.** The state after every command. A new command finds its effective frame on
//!   the latest path, and launches are quantised on it.
//! - **Active.** The state at the compile position, which the lane generators run on.
//! - **Folding.** Once the stamp passes an entry that compiling has also passed, no change
//!   can land before it. It is folded into the base and dropped from the journal.
//!
//! # Boundaries
//!
//! Compiling stops at every frame where something happens to the transport or the lanes:
//! - a journal entry;
//! - a launch;
//! - a transport loop jump.
//!
//! Everything at one frame is applied together: commands in the order given, then launches
//! in the order requested. The result is one burst, from the state left by the events
//! before the frame to the state after it.
//!
//! # Position at a boundary
//!
//! Several whole ticks can sound at one frame. At 48 kHz and 120 bpm, ticks 26 879 and
//! 26 880 both sound at frame 24 000. The burst is built at one tick on the path:
//! - **At a loop jump**, the loop end in the old pass and the loop start in the new one.
//! - **Where only launches happen**, the launches' quantised tick, the one shown in
//!   [`Scheduled`]. If launches of different ticks share the frame, the earliest is used.
//!   Ticks before it that sound at the same frame are played from the old state first.
//! - **Where a command happens**, the first tick sounding at the frame. That is the
//!   position the command was given when it was stamped.
//!
//! # Retraction
//!
//! A change at a frame that compiling has already passed:
//! 1. rebuilds the active state at that frame from the base and the journal;
//! 2. re-seeds the generators one tick before it, discarding what they produce before the
//!    frame;
//! 3. has the next compile emit a [`Body::Splice`] there.
//!
//! The events that follow are exactly those a compile that had not yet passed the frame
//! would produce. So the resolved stream does not depend on how commands and compile calls
//! interleave.
//!
//! # Memory
//!
//! Everything [`Sequencer::compile`] touches is allocated at creation. Commands allocate in
//! one rare case only:
//! - A timeline change made while three timelines are needed at once takes one more
//!   timeline buffer. That happens when an edit is made before compiling has passed the
//!   previous edit.
//! - The buffer is kept for reuse.

use std::ops::Range;
use std::sync::Arc;

use crate::config::Config;
use crate::error::{CompileError, ConfigError, LaunchError, TimelineError, TransportError};
use crate::event::{Body, Cause, Compiled, Event, Plan, TransportMark};
use crate::flat::Flat;
use crate::follow::{Play, Watched};
use crate::lanegen::{Gens, Stop};
use crate::model::{Generation, LaneId, LoopRange, RegionId, SceneId, Timeline};
use crate::schedule::{self, Bound, Launch, Schedule};
use crate::snapshot::{Burst, BurstSpec, Chase, LaneMode, Snapshot, View};
use crate::time::{Frame, MAX_TICKS, Quantise, Ticks, TimeMap};
use crate::transport::{self, Position, Segment};

/// Room for events the generators produce while being repositioned, which are discarded.
const SCRATCH_EVENTS: usize = 64;

/// Initial room in the journal. It is exceeded only if several changes share frames that
/// compiling has not reached.
const JOURNAL_ENTRIES: usize = 8;

/// Initial room in the list of free timeline buffers.
const FREE_SLOTS: usize = 4;

/// A launch or stop request: when the user acted, and the earliest frame it may take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Request {
    /// The audio frame at which the user acted. The boundary is strictly after it.
    pub requested: Frame,
    /// The earliest frame at which it may take effect, normally
    /// [`Sequencer::earliest`] of the audio thread's current frame. A boundary before it
    /// is skipped to the next one.
    pub earliest: Frame,
}

/// When a launch or stop takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scheduled {
    /// The output frame.
    pub frame: Frame,
    /// The timeline tick of the boundary.
    pub tick: Ticks,
}

/// What a launch does to a lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LaunchAction {
    /// Play this clip of the lane, overriding its arrangement.
    Play(RegionId),
    /// Silence the lane. An automation lane holds its default value.
    Stop,
    /// Return the lane to its arrangement.
    ToArrangement,
}

/// A launch or stop that has been requested and has not yet passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PendingLaunch {
    /// The lane.
    pub lane: LaneId,
    /// What happens to it.
    pub action: LaunchAction,
    /// When it takes effect, or `None` while it waits for the transport to play.
    pub at: Option<Scheduled>,
}

/// What a transport command, a tempo-map change or a timeline change did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChangeReport {
    /// The frame at which it takes effect.
    ///
    /// This is the stamped frame, moved forward to the latest stamp already given. While
    /// the transport runs, it is also moved up to the next whole tick.
    pub effective: Frame,
    /// The frame of the [`Body::Splice`] the next compile emits, if this change retracts
    /// events already compiled.
    pub retracted_from: Option<Frame>,
    /// The generation that events compiled from now on carry.
    pub generation: Generation,
}

/// What a launch or stop request did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Launched {
    /// When it takes effect, or `None` if the transport is stopped.
    ///
    /// A launch made while stopped waits, and takes effect at the first boundary at or
    /// after the position where the transport next starts.
    pub at: Option<Scheduled>,
    /// The frame of the [`Body::Splice`] the next compile emits, if its boundary has
    /// already been compiled.
    pub retracted_from: Option<Frame>,
    /// The generation that events compiled from now on carry.
    pub generation: Generation,
}

/// The transport's state from a frame on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Transport {
    /// The segment being played, or `None` while stopped.
    playing: Option<Segment>,
    /// The transport loop.
    looping: Option<LoopRange<Ticks>>,
    /// The playhead while stopped.
    rest: Ticks,
    /// Elapsed transport ticks at the last stop.
    elapsed: Ticks,
}

/// What kinds of change happen at a frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Flags {
    /// Play, stop, seek, a loop change or a loop jump.
    transport: bool,
    /// A timeline or tempo-map change.
    edit: bool,
    /// The playhead does not continue: play, stop, seek or a loop jump.
    discontinuity: bool,
    /// The transport stopped: clip lanes return to their arrangement.
    reset_clips: bool,
}

impl Flags {
    fn merge(&mut self, other: Self) {
        self.transport |= other.transport;
        self.edit |= other.edit;
        self.discontinuity |= other.discontinuity;
        self.reset_clips |= other.reset_clips;
    }
}

/// The transport, tempo map and timeline in effect.
struct State<M> {
    transport: Transport,
    map: Arc<M>,
    /// The timeline's index in the sequencer's buffer pool.
    flat: usize,
}

impl<M> Clone for State<M> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport,
            map: Arc::clone(&self.map),
            flat: self.flat,
        }
    }
}

/// A journal entry: the state from `frame` on, after every command at that frame.
struct Entry<M> {
    frame: Frame,
    state: State<M>,
    flags: Flags,
    /// Compiling has applied it.
    done: bool,
}

/// The next frame at which compiling must stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Boundary {
    frame: Frame,
    /// The tick in the current pass before which the generators stop.
    tick: Ticks,
    /// It is a transport loop jump.
    jump: bool,
}

/// The lanes a launch request affects.
#[derive(Clone, Copy, Debug)]
enum Batch {
    One(LaneId, LaunchAction),
    Scene { index: usize, stop: bool },
}

fn batch_len(flat: &Flat, batch: &Batch) -> usize {
    match *batch {
        Batch::One(..) => 1,
        Batch::Scene { index, .. } => {
            let s = flat.scenes[index].slots;
            (s.end - s.start) as usize
        }
    }
}

fn batch_item(flat: &Flat, batch: &Batch, k: usize) -> (LaneId, LaunchAction) {
    match *batch {
        Batch::One(lane, action) => (lane, action),
        Batch::Scene { index, stop } => {
            let slot = flat.slots[flat.scenes[index].slots.start as usize + k];
            let lane = flat.lanes[slot.lane as usize].id;
            let action = match slot.clip {
                Some(c) if !stop => LaunchAction::Play(flat.clips[c as usize].id),
                _ => LaunchAction::Stop,
            };
            (lane, action)
        }
    }
}

fn in_batch(flat: &Flat, batch: &Batch, lane: LaneId) -> bool {
    (0..batch_len(flat, batch)).any(|k| batch_item(flat, batch, k).0 == lane)
}

/// Whether a new launch at `at` on the same lane replaces `l`.
///
/// It replaces launches that wait, and launches at or after its own frame.
fn cancels(l: &Launch, at: Option<Bound>) -> bool {
    !l.folded
        && match (l.at, at) {
            (None, _) => true,
            (Some(old), Some(new)) => old.frame >= new.frame,
            (Some(_), None) => false,
        }
}

/// Whether a launch can still apply to a timeline.
fn still_valid(flat: &Flat, l: &Launch) -> bool {
    match flat.find_lane(l.lane) {
        None => false,
        Some(lane) => match l.action {
            LaunchAction::Play(id) => flat.find_clip(lane, id).is_some(),
            LaunchAction::Stop | LaunchAction::ToArrangement => true,
        },
    }
}

/// Carries lane modes from one timeline to another by lane id and clip id.
///
/// The rules:
/// - A new lane plays its arrangement.
/// - A lane whose clip disappears is stopped.
fn remap(old: &Flat, new: &Flat, modes: &mut Vec<LaneMode>, scratch: &mut Vec<LaneMode>) {
    scratch.clear();
    for (j, lane) in new.lanes.iter().enumerate() {
        let mode = match old.find_lane(lane.id).map(|i| modes[i]) {
            None => LaneMode::Arrangement,
            Some(LaneMode::Clip {
                clip,
                launched,
                frame,
            }) => {
                let id = old.clips[clip as usize].id;
                match new.find_clip(j, id) {
                    Some(k) => LaneMode::Clip {
                        clip: k as u32,
                        launched,
                        frame,
                    },
                    None => LaneMode::Stopped,
                }
            }
            Some(mode) => mode,
        };
        scratch.push(mode);
    }
    modes.clear();
    modes.extend_from_slice(scratch);
}

/// Applies a journal entry to a state and its lane modes.
fn apply_entry<M>(
    flats: &[Flat],
    state: &mut State<M>,
    modes: &mut Vec<LaneMode>,
    scratch: &mut Vec<LaneMode>,
    entry: &Entry<M>,
) {
    if entry.state.flat != state.flat {
        remap(&flats[state.flat], &flats[entry.state.flat], modes, scratch);
    }
    if entry.flags.reset_clips {
        for m in modes.iter_mut() {
            if matches!(m, LaneMode::Clip { .. }) {
                *m = LaneMode::Arrangement;
            }
        }
    }
    *state = entry.state.clone();
}

/// Applies a launch to lane modes. A launch whose lane or clip is gone does nothing.
fn apply_launch(flat: &Flat, modes: &mut [LaneMode], l: &Launch) {
    let (Some(b), Some(lane)) = (l.at, flat.find_lane(l.lane)) else {
        return;
    };
    modes[lane] = match l.action {
        LaunchAction::Play(id) => match flat.find_clip(lane, id) {
            Some(clip) => LaneMode::Clip {
                clip: clip as u32,
                launched: b.elapsed,
                frame: b.frame,
            },
            None => return,
        },
        LaunchAction::Stop => LaneMode::Stopped,
        LaunchAction::ToArrangement => LaneMode::Arrangement,
    };
}

/// Compiles a timeline and a transport into timed events, on a control thread ahead of the
/// audio thread.
///
/// **Commands.**
/// - Every command is stamped with the frame from which it may take effect, normally
///   [`Sequencer::earliest`] of the audio thread's current frame.
/// - A stamp before an earlier stamp is moved forward to it.
/// - While the transport runs, a change is also moved up to the next whole tick.
///
/// **Determinism.** For the same commands with the same stamps, the resolved stream (see
/// [`Event::resolve`]) is identical, however compile calls are cut and interleaved with
/// commands.
///
/// **Rules at a change.**
/// - **Timeline change.** Launched clips carry over by lane id and clip id. A lane whose
///   playing clip disappears is stopped.
/// - **Transport stop.** Every clip lane returns to its arrangement; stopped lanes stay
///   stopped.
/// - **Seek or loop change.** Pending launches are re-quantised from the new position,
///   including it.
/// - **Tempo-map change.** Pending launches keep their musical boundary.
/// - **Launch.** It takes effect at its quantised tick, the one reported in [`Scheduled`].
///
/// See the module documentation of the crate for the order of events within a frame.
pub struct Sequencer<M: TimeMap> {
    config: Config,
    /// Timeline buffers; referenced by index from the states.
    flats: Vec<Flat>,
    free: Vec<usize>,
    base: State<M>,
    base_modes: Vec<LaneMode>,
    journal: Vec<Entry<M>>,
    latest: State<M>,
    launches: Schedule,
    next_seq: u64,
    active: State<M>,
    modes: Vec<LaneMode>,
    remap_scratch: Vec<LaneMode>,
    /// Where the generators were last seeded, while playing.
    active_pos: Option<Position>,
    gens: Gens,
    burst: Burst,
    old_snap: Snapshot,
    new_snap: Snapshot,
    scratch: Plan,
    stamp: Frame,
    reached: Frame,
    /// The frame of the last boundary compiling processed.
    processed: Option<Frame>,
    /// The frame of the last event emitted.
    last_emitted: Option<Frame>,
    splice_due: Option<Frame>,
    generation: u32,
}

impl<M: TimeMap> Sequencer<M> {
    /// A stopped sequencer with an empty timeline. Everything compiling needs is
    /// allocated here.
    ///
    /// # Errors
    ///
    /// - Any error of [`Config::check`].
    /// - [`ConfigError::SampleRateMismatch`] if the map's rate differs from the
    ///   configuration's.
    pub fn new(config: Config, map: Arc<M>) -> Result<Self, ConfigError> {
        config.check()?;
        let rate = map.sample_rate();
        if rate != config.sample_rate {
            return Err(ConfigError::SampleRateMismatch {
                config: config.sample_rate,
                map: rate,
            });
        }
        let caps = config.caps;
        let mut free = Vec::with_capacity(FREE_SLOTS);
        free.push(1);
        let base = State {
            transport: Transport::default(),
            map,
            flat: 0,
        };
        Ok(Self {
            config,
            flats: vec![Flat::new(&caps), Flat::new(&caps)],
            free,
            latest: base.clone(),
            active: base.clone(),
            base,
            base_modes: Vec::with_capacity(caps.lanes),
            journal: Vec::with_capacity(JOURNAL_ENTRIES),
            launches: Schedule::new(caps.pending_launches),
            next_seq: 0,
            modes: Vec::with_capacity(caps.lanes),
            remap_scratch: Vec::with_capacity(caps.lanes),
            active_pos: None,
            gens: Gens::new(&caps),
            burst: Burst::new(&caps),
            old_snap: Snapshot::new(&caps),
            new_snap: Snapshot::new(&caps),
            scratch: Plan::with_capacity(SCRATCH_EVENTS),
            stamp: 0,
            reached: 0,
            processed: None,
            last_emitted: None,
            splice_due: None,
            generation: 0,
        })
    }

    /// The configuration it was created with.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The tempo map after every command given.
    pub fn map(&self) -> &Arc<M> {
        &self.latest.map
    }

    /// Whether the transport plays, after every command given.
    pub fn is_playing(&self) -> bool {
        self.latest.transport.playing.is_some()
    }

    /// `audio_now` plus the margin: the earliest safe frame for a change.
    pub fn earliest(&self, audio_now: Frame) -> Frame {
        audio_now.saturating_add(self.config.margin)
    }

    /// `audio_now` plus the lookahead: how far to compile.
    pub fn horizon(&self, audio_now: Frame) -> Frame {
        audio_now.saturating_add(self.config.lookahead)
    }

    /// Every event with a frame below this has been emitted.
    ///
    /// It moves back when a change retracts compiled events.
    pub fn compiled_until(&self) -> Frame {
        self.reached
    }

    /// The generation that events compiled from now on carry.
    pub fn generation(&self) -> Generation {
        Generation(self.generation)
    }

    /// Installs a timeline from frame `at` on.
    ///
    /// # Errors
    ///
    /// Any [`TimelineError`]. Nothing changes.
    pub fn set_timeline(
        &mut self,
        timeline: &Timeline,
        at: Frame,
    ) -> Result<ChangeReport, TimelineError> {
        // Folding is invisible; it lets the buffer the previous edit left behind be reused.
        self.fold(at.max(self.stamp));
        self.collect();
        let slot = self.take_slot();
        if let Err(e) = self.flats[slot].load(timeline) {
            self.free.push(slot);
            return Err(e);
        }
        let (x, _) = self.begin(at);
        let retracted = self.retract_to(x);
        self.latest.flat = slot;
        let flat = &self.flats[slot];
        self.launches.list.retain(|l| {
            let affected = !l.done && !l.folded && l.at.is_none_or(|b| b.frame >= x);
            !affected || still_valid(flat, l)
        });
        let flags = Flags {
            edit: true,
            ..Flags::default()
        };
        self.record(x, self.latest.transport, flags);
        Ok(self.report(x, retracted))
    }

    /// Replaces the tempo and meter map from frame `at` on.
    ///
    /// The playhead keeps its tick at the change, and every later frame follows the new
    /// map.
    ///
    /// # Errors
    ///
    /// [`TransportError::SampleRateMismatch`] if the map's rate differs. Nothing changes.
    pub fn set_time_map(&mut self, map: Arc<M>, at: Frame) -> Result<ChangeReport, TransportError> {
        let got = map.sample_rate();
        if got != self.config.sample_rate {
            return Err(TransportError::SampleRateMismatch {
                expected: self.config.sample_rate,
                got,
            });
        }
        let (x, pos) = self.begin(at);
        let retracted = self.retract_to(x);
        let mut t = self.latest.transport;
        if let Some(p) = pos {
            let seg = Segment::new(&*map, p.frame, p.tick, p.elapsed(), t.looping);
            t.playing = Some(seg);
            for l in &mut self.launches.list {
                if l.done || l.folded {
                    continue;
                }
                if let Some(b) = l.at
                    && b.frame >= x
                {
                    l.at = Some(Bound::of(&seg.at_elapsed(&*map, b.elapsed)));
                }
            }
        }
        self.latest.map = map;
        let flags = Flags {
            edit: true,
            ..Flags::default()
        };
        self.record(x, t, flags);
        Ok(self.report(x, retracted))
    }

    /// Starts the transport at frame `at` from the playhead. Does nothing while playing.
    ///
    /// Launches waiting for play are quantised from the playhead, including it.
    ///
    /// # Errors
    ///
    /// None in this version; the `Result` leaves room for future checks.
    pub fn play(&mut self, at: Frame) -> Result<ChangeReport, TransportError> {
        let (x, _) = self.begin(at);
        if self.latest.transport.playing.is_some() {
            return Ok(self.report(x, None));
        }
        let retracted = self.retract_to(x);
        let mut t = self.latest.transport;
        let map = Arc::clone(&self.latest.map);
        let seg = Segment::new(&*map, x, t.rest, t.elapsed, t.looping);
        t.playing = Some(seg);
        let from = seg.snap(&*map, x);
        self.requantise(&seg, &*map, from, |l| l.at.is_none());
        let flags = Flags {
            transport: true,
            discontinuity: true,
            ..Flags::default()
        };
        self.record(x, t, flags);
        Ok(self.report(x, retracted))
    }

    /// Stops the transport at frame `at`. Does nothing while stopped.
    ///
    /// Every note is ended and every region stopped. Clip lanes return to their
    /// arrangement. Launches not yet passed wait for the next play; a [`crate::Follower`]'s
    /// next step is dropped.
    ///
    /// # Errors
    ///
    /// None in this version.
    pub fn stop(&mut self, at: Frame) -> Result<ChangeReport, TransportError> {
        let (x, pos) = self.begin(at);
        let Some(p) = pos else {
            return Ok(self.report(x, None));
        };
        let retracted = self.retract_to(x);
        let mut t = self.latest.transport;
        t.playing = None;
        t.rest = p.tick;
        t.elapsed = p.elapsed();
        self.launches.list.retain_mut(|l| {
            if !l.done && !l.folded && l.at.is_some_and(|b| b.frame >= x) {
                l.at = None;
                // The clip a follow comes after has stopped.
                return !l.pinned;
            }
            true
        });
        let flags = Flags {
            transport: true,
            discontinuity: true,
            reset_clips: true,
            ..Flags::default()
        };
        self.record(x, t, flags);
        Ok(self.report(x, retracted))
    }

    /// Moves the playhead to tick `to` at frame `at`.
    ///
    /// While playing, play continues from `to` at that frame, and pending launches are
    /// re-quantised from there.
    ///
    /// # Errors
    ///
    /// [`TransportError::PositionOutOfRange`]. Nothing changes.
    pub fn seek(&mut self, to: Ticks, at: Frame) -> Result<ChangeReport, TransportError> {
        transport::check_position(to)?;
        let (x, pos) = self.begin(at);
        let retracted = self.retract_to(x);
        let mut t = self.latest.transport;
        let flags = match pos {
            Some(p) => {
                let map = Arc::clone(&self.latest.map);
                let seg = Segment::new(&*map, p.frame, to, p.elapsed(), t.looping);
                t.playing = Some(seg);
                let from = seg.snap(&*map, p.frame);
                self.requantise(&seg, &*map, from, |l| l.at.is_some_and(|b| b.frame >= x));
                Flags {
                    transport: true,
                    discontinuity: true,
                    ..Flags::default()
                }
            }
            None => {
                t.rest = to;
                Flags {
                    transport: true,
                    ..Flags::default()
                }
            }
        };
        self.record(x, t, flags);
        Ok(self.report(x, retracted))
    }

    /// Sets or clears the transport loop from frame `at` on.
    ///
    /// A loop whose end is at or before the playhead does not apply until a seek moves the
    /// playhead before its end.
    ///
    /// # Errors
    ///
    /// [`TransportError::BadLoop`]. Nothing changes.
    pub fn set_loop(
        &mut self,
        range: Option<LoopRange<Ticks>>,
        at: Frame,
    ) -> Result<ChangeReport, TransportError> {
        if let Some(r) = range {
            transport::check_loop(r)?;
        }
        let (x, pos) = self.begin(at);
        let retracted = self.retract_to(x);
        let mut t = self.latest.transport;
        t.looping = range;
        if let Some(p) = pos {
            let map = Arc::clone(&self.latest.map);
            let seg = Segment::new(&*map, p.frame, p.tick, p.elapsed(), range);
            t.playing = Some(seg);
            let from = seg.snap(&*map, p.frame);
            self.requantise(&seg, &*map, from, |l| l.at.is_some_and(|b| b.frame >= x));
        }
        let flags = Flags {
            transport: true,
            ..Flags::default()
        };
        self.record(x, t, flags);
        Ok(self.report(x, retracted))
    }

    /// Launches a scene: every slot's clip plays, or its lane stops, at the scene's
    /// boundary.
    ///
    /// # Errors
    ///
    /// [`LaunchError::UnknownScene`], [`LaunchError::TooManyPending`] or
    /// [`LaunchError::NoBoundary`]. Nothing changes.
    pub fn launch_scene(
        &mut self,
        scene: SceneId,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        self.scene_batch(scene, false, request)
    }

    /// Stops every lane a scene lists, at the scene's boundary.
    ///
    /// # Errors
    ///
    /// As for [`Sequencer::launch_scene`].
    pub fn stop_scene(
        &mut self,
        scene: SceneId,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        self.scene_batch(scene, true, request)
    }

    /// Launches a clip on its lane.
    ///
    /// # Errors
    ///
    /// [`LaunchError::UnknownLane`], [`LaunchError::UnknownClip`],
    /// [`LaunchError::TooManyPending`] or [`LaunchError::NoBoundary`]. Nothing changes.
    pub fn launch_clip(
        &mut self,
        lane: LaneId,
        clip: RegionId,
        quantise: Quantise,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        let flat = &self.flats[self.latest.flat];
        let index = flat.find_lane(lane).ok_or(LaunchError::UnknownLane(lane))?;
        if flat.find_clip(index, clip).is_none() {
            return Err(LaunchError::UnknownClip { lane, clip });
        }
        self.schedule(
            Batch::One(lane, LaunchAction::Play(clip)),
            quantise,
            request,
        )
    }

    /// Silences a lane.
    ///
    /// # Errors
    ///
    /// [`LaunchError::UnknownLane`], [`LaunchError::TooManyPending`] or
    /// [`LaunchError::NoBoundary`]. Nothing changes.
    pub fn stop_lane(
        &mut self,
        lane: LaneId,
        quantise: Quantise,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        self.lane_batch(lane, LaunchAction::Stop, quantise, request)
    }

    /// Returns a lane to its arrangement.
    ///
    /// # Errors
    ///
    /// As for [`Sequencer::stop_lane`].
    pub fn return_to_arrangement(
        &mut self,
        lane: LaneId,
        quantise: Quantise,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        self.lane_batch(lane, LaunchAction::ToArrangement, quantise, request)
    }

    /// The launches waiting for play, and those taking effect at or after `now`.
    ///
    /// A launch is kept for reporting until it is about one margin behind the latest
    /// stamp, which is roughly the audio thread's current frame.
    pub fn pending(&self, now: Frame) -> impl Iterator<Item = PendingLaunch> + '_ {
        self.launches
            .list
            .iter()
            .filter(move |l| l.at.is_none_or(|b| b.frame >= now))
            .map(|l| PendingLaunch {
                lane: l.lane,
                action: l.action,
                at: l.at.map(|b| b.scheduled()),
            })
    }

    /// Appends the events with frames below `until` to `out`, as far as it has room.
    /// Never allocates.
    ///
    /// If a change retracted compiled events, the first event is a [`Body::Splice`].
    /// When the plan fills, the call returns `complete: false`; clear the plan and call
    /// again to resume exactly where it stopped.
    ///
    /// # Errors
    ///
    /// - [`CompileError::UntilBeforeReached`] if `until` is before
    ///   [`Sequencer::compiled_until`].
    /// - [`CompileError::NoRoom`] if the plan is full.
    ///
    /// Nothing changes on error.
    pub fn compile(&mut self, until: Frame, out: &mut Plan) -> Result<Compiled, CompileError> {
        if until < self.reached {
            return Err(CompileError::UntilBeforeReached {
                until,
                reached: self.reached,
            });
        }
        if out.is_full() {
            return Err(CompileError::NoRoom);
        }
        let start = out.len();
        let generation = Generation(self.generation);
        if let Some(x) = self.splice_due.take() {
            let pushed = out.push(Event {
                frame: x,
                generation,
                body: Body::Splice,
            });
            debug_assert!(pushed, "room was checked");
            self.last_emitted = Some(x);
        }
        loop {
            if !self.burst.is_done() {
                if self.burst.drain(out, generation) > 0 {
                    self.last_emitted = Some(self.burst.frame());
                }
                if !self.burst.is_done() {
                    self.reached = self.burst.frame();
                    return Ok(Compiled {
                        emitted: out.len() - start,
                        reached: self.reached,
                        complete: false,
                    });
                }
            }
            let next = self.next_boundary();
            let mut stop = Stop::until(until);
            if let Some(b) = next {
                stop = stop.min(Stop::before(b.frame, b.tick));
            }
            let emitted = self.gens.emit(
                &self.flats[self.active.flat],
                &*self.active.map,
                stop,
                out,
                generation,
            );
            if emitted.count > 0 {
                self.last_emitted = out.events().last().map(|e| e.frame);
            }
            if emitted.full {
                self.reached = self.gens.peek().map_or(until, |k| k.frame);
                return Ok(Compiled {
                    emitted: out.len() - start,
                    reached: self.reached,
                    complete: false,
                });
            }
            match next {
                Some(b) if b.frame < until => self.process(b),
                _ => break,
            }
        }
        self.reached = until;
        Ok(Compiled {
            emitted: out.len() - start,
            reached: until,
            complete: true,
        })
    }

    /// The first timeline tick that sounds at or after output frame `frame`, if the
    /// transport plays then.
    ///
    /// When several ticks sound at one frame, this is the first of them. At 48 kHz and
    /// 120 bpm, frame 24 000 gives tick 26 879, which sounds there as well as the beat at
    /// 26 880. This is [`TimeMap::tick_at_or_after`] on the transport's path.
    ///
    /// Frames behind the oldest state still kept use that state.
    pub fn playhead_at(&self, frame: Frame) -> Option<Ticks> {
        let state = self
            .journal
            .iter()
            .rev()
            .find(|e| e.frame <= frame)
            .map_or(&self.base, |e| &e.state);
        state
            .transport
            .playing
            .map(|seg| seg.snap(&*state.map, frame).tick)
    }

    /// Fills `out` with the arrangement's state at tick `at`, using the timeline and tempo
    /// map after every command given. Never allocates if `out` was created with this
    /// sequencer's [`crate::Caps`].
    pub fn chase(&self, at: Ticks, out: &mut Chase) {
        out.fill(&self.flats[self.latest.flat], &*self.latest.map, at);
    }

    // ───────────────────────── commands ─────────────────────────

    /// Stamps a command and finds its effective frame, with its position while playing.
    fn begin(&mut self, at: Frame) -> (Frame, Option<Position>) {
        let f = at.max(self.stamp);
        self.stamp = f;
        self.fold(f);
        self.forget();
        let (x, pos) = match self.latest.transport.playing {
            Some(seg) => {
                let p = seg.snap(&*self.latest.map, f);
                (p.frame, Some(p))
            }
            None => (f, None),
        };
        // Later changes never land before this one.
        self.stamp = x;
        (x, pos)
    }

    /// Records the latest state from frame `x` on, merging with an entry at the same frame.
    fn record(&mut self, x: Frame, transport: Transport, flags: Flags) {
        self.latest.transport = transport;
        let state = self.latest.clone();
        if let Some(e) = self.journal.last_mut()
            && e.frame == x
        {
            debug_assert!(!e.done, "an entry at the change's frame was rewound");
            e.state = state;
            e.flags.merge(flags);
        } else {
            self.journal.push(Entry {
                frame: x,
                state,
                flags,
                done: false,
            });
        }
    }

    fn report(&self, effective: Frame, retracted_from: Option<Frame>) -> ChangeReport {
        ChangeReport {
            effective,
            retracted_from,
            generation: Generation(self.generation),
        }
    }

    /// Re-quantises the launches `pick` selects from `from` on a new path. A launch with
    /// no boundary left is dropped.
    fn requantise(
        &mut self,
        seg: &Segment,
        map: &M,
        from: Position,
        pick: impl Fn(&Launch) -> bool,
    ) {
        self.launches.list.retain_mut(|l| {
            if l.done || l.folded || !pick(l) {
                return true;
            }
            if l.pinned {
                l.at = l.at.map(|b| Bound::of(&seg.at_elapsed(map, b.elapsed)));
                return l.at.is_some();
            }
            match schedule::quantise(seg, map, l.quantise, from, true) {
                Ok(p) => {
                    l.at = Some(Bound::of(&p));
                    true
                }
                Err(_) => false,
            }
        });
    }

    fn lane_batch(
        &mut self,
        lane: LaneId,
        action: LaunchAction,
        quantise: Quantise,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        if self.flats[self.latest.flat].find_lane(lane).is_none() {
            return Err(LaunchError::UnknownLane(lane));
        }
        self.schedule(Batch::One(lane, action), quantise, request)
    }

    fn scene_batch(
        &mut self,
        scene: SceneId,
        stop: bool,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        let flat = &self.flats[self.latest.flat];
        let index = flat
            .find_scene(scene)
            .ok_or(LaunchError::UnknownScene(scene))?;
        let quantise = flat.scenes[index].quantise;
        self.schedule(Batch::Scene { index, stop }, quantise, request)
    }

    /// Schedules every launch of a batch at one boundary.
    fn schedule(
        &mut self,
        batch: Batch,
        quantise: Quantise,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        let earliest = request.earliest.max(self.stamp);
        let at = match self.latest.transport.playing {
            None => None,
            Some(seg) => {
                let map = &*self.latest.map;
                let asked = seg.snap(map, request.requested);
                let first = seg.snap(map, earliest.max(request.requested));
                let inclusive = first.elapsed() > asked.elapsed();
                let g = schedule::quantise(&seg, map, quantise, first, inclusive)?;
                Some(Bound::of(&g))
            }
        };
        self.place(batch, quantise, at, earliest, false)
    }

    /// Puts a batch at a known boundary, not before `earliest`.
    fn place(
        &mut self,
        batch: Batch,
        quantise: Quantise,
        at: Option<Bound>,
        earliest: Frame,
        pinned: bool,
    ) -> Result<Launched, LaunchError> {
        let flat = &self.flats[self.latest.flat];
        let n = batch_len(flat, &batch);
        // Counted here, dropped below once nothing can fail.
        let gone = self
            .launches
            .list
            .iter()
            .filter(|l| {
                (cancels(l, at) && in_batch(flat, &batch, l.lane)) || self.is_past(l, earliest)
            })
            .count();
        if self.launches.list.len() - gone + n > self.launches.cap() {
            return Err(LaunchError::TooManyPending);
        }

        self.stamp = earliest;
        self.fold(earliest);
        self.forget();
        let retracted = at.and_then(|b| self.retract_to(b.frame));
        let flat = &self.flats[self.latest.flat];
        self.launches
            .list
            .retain(|l| !(cancels(l, at) && in_batch(flat, &batch, l.lane)));
        for k in 0..n {
            let (lane, action) = batch_item(flat, &batch, k);
            self.launches.list.push(Launch {
                seq: self.next_seq,
                lane,
                action,
                quantise,
                at,
                pinned,
                watched: false,
                done: false,
                folded: false,
            });
            self.next_seq += 1;
        }
        Ok(Launched {
            at: at.map(|b| b.scheduled()),
            retracted_from: retracted,
            generation: Generation(self.generation),
        })
    }

    // ───────────────────────── follow rules ─────────────────────────

    /// Launches a step as the application would, and keeps its launches for the follower.
    pub(crate) fn launch_watched(
        &mut self,
        play: &Play,
        request: Request,
    ) -> Result<(Launched, Range<u64>), LaunchError> {
        let first = self.next_seq;
        let launched = match *play {
            Play::Scene(scene) => self.launch_scene(scene, request),
            Play::Clip {
                lane,
                clip,
                quantise,
            } => self.launch_clip(lane, clip, quantise, request),
        }?;
        Ok((launched, self.watch(first)))
    }

    /// Launches a step, or stops its lanes, at `due` elapsed ticks, or at `earliest` if that
    /// is later.
    pub(crate) fn follow_at(
        &mut self,
        play: &Play,
        stop: bool,
        due: Ticks,
        earliest: Frame,
    ) -> Result<(Launched, Range<u64>), LaunchError> {
        let flat = &self.flats[self.latest.flat];
        let batch = match *play {
            Play::Scene(scene) => Batch::Scene {
                index: flat
                    .find_scene(scene)
                    .ok_or(LaunchError::UnknownScene(scene))?,
                stop,
            },
            Play::Clip { lane, clip, .. } => {
                let index = flat.find_lane(lane).ok_or(LaunchError::UnknownLane(lane))?;
                if stop {
                    Batch::One(lane, LaunchAction::Stop)
                } else if flat.find_clip(index, clip).is_some() {
                    Batch::One(lane, LaunchAction::Play(clip))
                } else {
                    return Err(LaunchError::UnknownClip { lane, clip });
                }
            }
        };
        let earliest = earliest.max(self.stamp);
        let seg = self
            .latest
            .transport
            .playing
            .ok_or(LaunchError::NoBoundary)?;
        let map = &*self.latest.map;
        let exact = seg.at_elapsed(map, due);
        let soonest = seg.snap(map, earliest);
        let pos = if exact.elapsed() < soonest.elapsed() {
            soonest
        } else {
            exact
        };
        if pos.tick > MAX_TICKS {
            return Err(LaunchError::NoBoundary);
        }
        let first = self.next_seq;
        let at = Some(Bound::of(&pos));
        let launched = self.place(batch, Quantise::Immediate, at, earliest, true)?;
        Ok((launched, self.watch(first)))
    }

    fn watch(&mut self, first: u64) -> Range<u64> {
        let range = first..self.next_seq;
        for l in &mut self.launches.list {
            l.watched |= range.contains(&l.seq);
        }
        range
    }

    /// Lets go of launches a follower waited for.
    pub(crate) fn unwatch(&mut self, range: &Range<u64>) {
        for l in &mut self.launches.list {
            l.watched &= !range.contains(&l.seq);
        }
    }

    /// What became of a follower's launches, when no change can come before `earliest`.
    pub(crate) fn watched(&self, range: &Range<u64>, earliest: Frame) -> Watched {
        let list = &self.launches.list;
        let mut mine = list.iter().filter(|l| range.contains(&l.seq)).peekable();
        let Some(first) = mine.peek() else {
            return Watched::Replaced;
        };
        let Some(at) = first.at else {
            return Watched::Waiting;
        };
        if at.frame >= earliest.max(self.stamp) {
            return Watched::Waiting;
        }
        // The transport stopped after it, and so did its clips.
        let stopped = at.elapsed < self.latest.transport.elapsed;
        let replaced = mine.all(|l| list.iter().any(|o| o.lane == l.lane && o.seq >= range.end));
        if stopped || replaced {
            Watched::Replaced
        } else {
            Watched::Started(at.elapsed)
        }
    }

    /// Withdraws those of a follower's launches that `newer`, just placed, comes before.
    pub(crate) fn withdraw_after(&mut self, range: &Range<u64>, newer: &Range<u64>) {
        let newer = self.launches.list.iter().find(|l| newer.contains(&l.seq));
        if let Some(at) = newer.map(|l| l.at) {
            // Placing it took compiling back to its frame, so none of these is applied.
            self.launches
                .list
                .retain(|l| !(range.contains(&l.seq) && cancels(l, at)));
        }
        self.unwatch(range);
    }

    /// Withdraws a follower's launches that wait or lie at or after `earliest`.
    pub(crate) fn withdraw(&mut self, range: &Range<u64>, earliest: Frame) {
        let earliest = earliest.max(self.stamp);
        self.unwatch(range);
        let goes = |l: &Launch| {
            range.contains(&l.seq) && !l.folded && l.at.is_none_or(|b| b.frame >= earliest)
        };
        let Some(at) = self.launches.list.iter().find(|l| goes(l)).map(|l| l.at) else {
            return;
        };
        self.stamp = earliest;
        self.fold(earliest);
        if let Some(b) = at {
            self.retract_to(b.frame);
        }
        self.launches.list.retain(|l| !goes(l));
    }

    // ───────────────────────── base, journal and buffers ─────────────────────────

    /// Folds into the base every entry and launch that compiling has applied and that
    /// lies before frame `s`, in application order.
    fn fold(&mut self, s: Frame) {
        loop {
            let entry = self
                .journal
                .first()
                .filter(|e| e.done && e.frame < s)
                .map(|e| e.frame);
            let launch = self.launches.next_done_unfolded(s);
            let launch_frame = launch
                .and_then(|i| self.launches.list[i].at)
                .map(|b| b.frame);
            let take_entry = match (entry, launch_frame) {
                (Some(ef), Some(lf)) => ef <= lf,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_entry {
                let e = self.journal.remove(0);
                apply_entry(
                    &self.flats,
                    &mut self.base,
                    &mut self.base_modes,
                    &mut self.remap_scratch,
                    &e,
                );
            } else if let Some(i) = launch {
                let l = self.launches.list[i];
                apply_launch(&self.flats[self.base.flat], &mut self.base_modes, &l);
                self.launches.list[i].folded = true;
            }
        }
    }

    /// Whether a stamp at `stamp` drops this launch: compiling has applied it, no follower
    /// waits for it, and it is about one margin behind.
    fn is_past(&self, l: &Launch, stamp: Frame) -> bool {
        let behind = stamp.saturating_sub(self.config.margin);
        (l.done || l.folded) && !l.watched && l.at.is_some_and(|b| b.frame < behind)
    }

    /// Drops folded launches about one margin behind the stamp.
    fn forget(&mut self) {
        let mut list = std::mem::take(&mut self.launches.list);
        list.retain(|l| !(l.folded && self.is_past(l, self.stamp)));
        self.launches.list = list;
    }

    /// Marks every timeline buffer no state refers to as free.
    fn collect(&mut self) {
        for slot in 0..self.flats.len() {
            let used = slot == self.base.flat
                || slot == self.active.flat
                || slot == self.latest.flat
                || self.journal.iter().any(|e| e.state.flat == slot);
            if !used && !self.free.contains(&slot) {
                self.free.push(slot);
            }
        }
    }

    /// A free timeline buffer, allocating one only if none is free.
    fn take_slot(&mut self) -> usize {
        match self.free.pop() {
            Some(slot) => slot,
            None => {
                self.flats.push(Flat::new(&self.config.caps));
                self.flats.len() - 1
            }
        }
    }

    // ───────────────────────── retraction ─────────────────────────

    /// Prepares a change at frame `x`.
    ///
    /// If compiling has passed `x`, it rewinds there. If events at or after `x` were
    /// emitted, it schedules a splice and returns its frame.
    fn retract_to(&mut self, x: Frame) -> Option<Frame> {
        let emitted = self.last_emitted.is_some_and(|f| f >= x);
        let touched = emitted || x < self.reached || self.processed.is_some_and(|p| p >= x);
        if !touched {
            return None;
        }
        self.rewind(x);
        if !emitted {
            return None;
        }
        if self.splice_due.is_none() {
            self.generation = self.generation.wrapping_add(1);
        }
        let at = self.splice_due.map_or(x, |s| s.min(x));
        self.splice_due = Some(at);
        // Everything emitted at or after `x` is now retracted.
        self.last_emitted = x.checked_sub(1);
        Some(at)
    }

    /// Rebuilds the active state just before frame `x`: the base, then every entry and
    /// launch before `x`, in application order.
    fn rebuild(&mut self, x: Frame) {
        self.active = self.base.clone();
        self.modes.clear();
        self.modes.extend_from_slice(&self.base_modes);
        for e in &mut self.journal {
            e.done = false;
        }
        for l in &mut self.launches.list {
            if !l.folded {
                l.done = false;
            }
        }
        let mut j = 0;
        loop {
            let entry = self.journal.get(j).filter(|e| e.frame < x).map(|e| e.frame);
            let launch = self.launches.next_undone(Some(x));
            let launch_frame = launch
                .and_then(|i| self.launches.list[i].at)
                .map(|b| b.frame);
            let take_entry = match (entry, launch_frame) {
                (Some(ef), Some(lf)) => ef <= lf,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_entry {
                apply_entry(
                    &self.flats,
                    &mut self.active,
                    &mut self.modes,
                    &mut self.remap_scratch,
                    &self.journal[j],
                );
                self.journal[j].done = true;
                j += 1;
            } else if let Some(i) = launch {
                let l = self.launches.list[i];
                apply_launch(&self.flats[self.active.flat], &mut self.modes, &l);
                self.launches.list[i].done = true;
            }
        }
    }

    /// Moves compiling back to frame `x`.
    ///
    /// While playing, the generators are seeded at the last tick sounding before `x`.
    /// Everything they produce before `x` is discarded, since it was delivered already.
    /// That includes, at a transport loop jump, the events of ticks before the loop end
    /// that sound at `x` itself.
    fn rewind(&mut self, x: Frame) {
        self.rebuild(x);
        self.burst.clear();
        self.processed = None;
        self.reached = x;
        let map = Arc::clone(&self.active.map);
        let flat = &self.flats[self.active.flat];
        match self.active.transport.playing {
            // The segment began at a boundary before `x`, so `x > 0`.
            Some(seg) if x > 0 => {
                let pass = seg.pass_at(x - 1);
                let target = map
                    .frame_at(pass.from)
                    .saturating_add(x.saturating_sub(pass.frame));
                let first = map.tick_at_or_after(target).max(pass.from);
                let tick = (first - 1).max(pass.from);
                let p = Position {
                    pass,
                    tick,
                    frame: pass.frame_of(&*map, tick),
                };
                let view = View {
                    flat,
                    map: &*map,
                    modes: Some(self.modes.as_slice()),
                };
                self.new_snap.capture(&view, p, true);
                self.gens.seed(flat, &*map, &self.modes, &self.new_snap);
                loop {
                    self.scratch.clear();
                    let e = self.gens.emit(
                        flat,
                        &*map,
                        Stop::until(x),
                        &mut self.scratch,
                        Generation(0),
                    );
                    if !e.full {
                        break;
                    }
                }
                self.scratch.clear();
                self.active_pos = Some(p);
            }
            _ => {
                self.gens.clear();
                self.active_pos = None;
            }
        }
    }

    // ───────────────────────── boundaries ─────────────────────────

    /// The position on the active path where the launches at `frame` take effect, when
    /// only launches happen there.
    ///
    /// The rules:
    /// - It is the launches' quantised tick, recovered from its elapsed transport ticks.
    ///   If launches of different ticks share the frame, the earliest is used.
    /// - It is `None` if the transport is stopped, if a journal entry lies at `frame`, or
    ///   if no launch waits there. The boundary then uses the first tick sounding at the
    ///   frame.
    fn launch_position(&self, frame: Frame) -> Option<Position> {
        if self.journal.iter().any(|e| !e.done && e.frame == frame) {
            return None;
        }
        let seg = self.active.transport.playing?;
        let elapsed = self
            .launches
            .list
            .iter()
            .filter(|l| !l.done && !l.folded)
            .filter_map(|l| l.at)
            .filter(|b| b.frame == frame)
            .map(|b| b.elapsed)
            .min()?;
        let p = seg.at_elapsed(&*self.active.map, elapsed);
        debug_assert_eq!(p.frame, frame, "a launch's bound lies on the active path");
        (p.frame == frame).then_some(p)
    }

    /// The next frame at which compiling must stop.
    ///
    /// A transport loop jump comes before journal entries and launches at its own frame,
    /// and absorbs them.
    fn next_boundary(&self) -> Option<Boundary> {
        let entry = self.journal.iter().find(|e| !e.done).map(|e| e.frame);
        let launch = self.launches.next_frame();
        let items = match (entry, launch) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, None) => a,
            (None, b) => b,
        };
        if let Some(pos) = self.active_pos
            && let (Some(j), Some(end)) = (pos.pass.end_frame(), pos.pass.to)
            && items.is_none_or(|b| j <= b)
        {
            return Some(Boundary {
                frame: j,
                tick: end,
                jump: true,
            });
        }
        let frame = items?;
        let tick = match self.active.transport.playing {
            Some(seg) => match self.launch_position(frame) {
                Some(p) => p.tick,
                None => seg.snap(&*self.active.map, frame).tick,
            },
            None => 0,
        };
        Some(Boundary {
            frame,
            tick,
            jump: false,
        })
    }

    /// Applies everything at boundary `b`, builds its burst and re-seeds the generators.
    fn process(&mut self, b: Boundary) {
        let map0 = Arc::clone(&self.active.map);
        // Computed before anything is applied. If it is `Some`, no journal entry lies at
        // the frame, so the segment and map are the same before and after.
        let launch_pos = if b.jump {
            None
        } else {
            self.launch_position(b.frame)
        };
        let oldpos = match (self.active_pos, self.active.transport.playing) {
            (Some(pos), Some(seg)) => Some(if b.jump {
                Position {
                    pass: pos.pass,
                    tick: b.tick,
                    frame: b.frame,
                }
            } else {
                launch_pos.unwrap_or_else(|| seg.snap(&*map0, b.frame))
            }),
            _ => None,
        };
        match oldpos {
            Some(p) => {
                let view = View {
                    flat: &self.flats[self.active.flat],
                    map: &*map0,
                    modes: Some(self.modes.as_slice()),
                };
                self.old_snap.capture(&view, p, true);
            }
            None => self.old_snap.clear(),
        }

        let mut flags = Flags {
            transport: b.jump,
            discontinuity: b.jump,
            ..Flags::default()
        };
        for e in &mut self.journal {
            if e.done || e.frame != b.frame {
                continue;
            }
            apply_entry(
                &self.flats,
                &mut self.active,
                &mut self.modes,
                &mut self.remap_scratch,
                e,
            );
            flags.merge(e.flags);
            e.done = true;
        }
        let mut launched = false;
        while let Some(i) = self.launches.next_undone(None) {
            let l = self.launches.list[i];
            if l.at.is_none_or(|a| a.frame != b.frame) {
                break;
            }
            apply_launch(&self.flats[self.active.flat], &mut self.modes, &l);
            self.launches.list[i].done = true;
            launched = true;
        }

        let map1 = Arc::clone(&self.active.map);
        let is = self.active.transport;
        debug_assert!(
            is.playing
                .is_none_or(|s| s.looping().is_none() || s.looping() == is.looping),
            "a segment's loop is the transport's"
        );
        let newpos = is
            .playing
            .map(|seg| launch_pos.unwrap_or_else(|| seg.snap(&*map1, b.frame)));
        let flat = &self.flats[self.active.flat];
        match newpos {
            Some(p) => {
                let view = View {
                    flat,
                    map: &*map1,
                    modes: Some(self.modes.as_slice()),
                };
                self.new_snap.capture(&view, p, true);
            }
            None => self.new_snap.clear(),
        }

        let mark = match (oldpos, newpos) {
            (None, Some(n)) => Some(TransportMark::Started { at: n.tick }),
            (Some(_), None) => Some(TransportMark::Stopped { at: is.rest }),
            (Some(o), Some(n)) if flags.discontinuity => Some(TransportMark::Jumped {
                from: o.tick,
                to: n.tick,
            }),
            _ => None,
        };
        let cause = if flags.transport {
            Cause::Transport
        } else if flags.edit || !launched {
            Cause::Edit
        } else {
            Cause::Launch
        };
        let spec = BurstSpec {
            splice: false,
            mark,
            cause,
            restart_placed: flags.discontinuity,
        };
        self.burst
            .build(&spec, &self.old_snap, &self.new_snap, &*map1, b.frame);
        match newpos {
            Some(_) => self.gens.seed(flat, &*map1, &self.modes, &self.new_snap),
            None => self.gens.clear(),
        }
        self.active_pos = newpos;
        self.processed = Some(b.frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Caps;
    use crate::event::SourcePos;
    use crate::model::{Clip, Lane, LaneKind, Note, NoteId, Region, Source, Window};
    use crate::testmap::TestMap;
    use crate::time::{Grid, PPQ};

    fn note_timeline(notes: Vec<Note>, version: u32) -> Timeline {
        let mut region = Region::new(
            RegionId(1),
            0,
            2 * PPQ,
            Source::Notes {
                notes,
                len: 2 * PPQ,
                window: Window::at(0),
            },
        );
        region.version = version;
        Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_region(region)],
            ..Timeline::default()
        }
    }

    fn one_note() -> Timeline {
        note_timeline(vec![Note::new(NoteId(1), 0, PPQ, 60, 100)], 0)
    }

    fn two_notes() -> Timeline {
        note_timeline(
            vec![
                Note::new(NoteId(1), 0, PPQ, 60, 100),
                Note::new(NoteId(2), 3 * PPQ / 2, PPQ / 4, 62, 100),
            ],
            1,
        )
    }

    fn sequencer(caps_from: &Timeline) -> Sequencer<TestMap> {
        let config = Config::defaults(48_000, 256, Caps::fitting(caps_from));
        Sequencer::new(config, Arc::new(TestMap::new(48_000, 120_000))).expect("valid config")
    }

    fn run(seq: &mut Sequencer<TestMap>, until: Frame, out: &mut Vec<Event>) {
        let mut plan = Plan::with_capacity(16);
        loop {
            plan.clear();
            let c = seq.compile(until, &mut plan).expect("compiles");
            out.extend_from_slice(plan.events());
            if c.complete {
                return;
            }
        }
    }

    fn kinds(events: &[Event]) -> Vec<(Frame, &'static str)> {
        events
            .iter()
            .map(|e| {
                let k = match e.body {
                    Body::Splice => "splice",
                    Body::Transport(TransportMark::Started { .. }) => "started",
                    Body::Transport(_) => "transport",
                    Body::RegionStart { .. } => "start",
                    Body::RegionStop { .. } => "stop",
                    Body::LoopWrap { .. } => "wrap",
                    Body::NoteOn { .. } => "on",
                    Body::NoteOff { .. } => "off",
                    Body::Param { .. } => "param",
                };
                (e.frame, k)
            })
            .collect()
    }

    #[test]
    fn playing_from_the_start() {
        let tl = one_note();
        let mut seq = sequencer(&tl);
        seq.set_timeline(&tl, 0).expect("valid");
        seq.play(0).expect("plays");
        let mut got = Vec::new();
        run(&mut seq, 100_000, &mut got);
        assert_eq!(
            kinds(&got),
            [
                (0, "started"),
                (0, "start"),
                (0, "on"),
                (24_000, "off"),
                (48_000, "stop"),
            ]
        );
        assert_eq!(seq.compiled_until(), 100_000);
        // Ticks 26 879 and 26 880 both sound at frame 24 000, since
        // ⌈26 879 · 25/28⌉ = ⌈23 999.1⌉ = 24 000. The playhead is the first of them.
        assert_eq!(seq.playhead_at(24_000), Some(PPQ - 1));
        // The first tick after the beat: ⌈26 881 · 25/28⌉ = ⌈24 000.9⌉ = 24 001.
        assert_eq!(seq.playhead_at(24_001), Some(PPQ + 1));
    }

    #[test]
    fn a_launch_alone_takes_effect_at_its_quantised_tick() {
        // The bar line at tick 4 · PPQ shares frame 96 000 with tick 4 · PPQ − 1. The
        // arrangement returns at the bar line itself, not one tick before it.
        let tl = note_timeline(vec![Note::new(NoteId(1), 0, PPQ / 2, 60, 100)], 0);
        let mut tl = tl;
        if let Source::Notes { len, .. } = &mut tl.lanes[0].regions[0].source {
            *len = 8 * PPQ;
        }
        tl.lanes[0].regions[0].length = 8 * PPQ;
        let mut seq = sequencer(&tl);
        seq.set_timeline(&tl, 0).expect("valid");
        seq.play(0).expect("plays");
        let r = |at: Frame| Request {
            requested: at,
            earliest: at + 768,
        };
        seq.stop_lane(LaneId(1), Quantise::Grid(Grid::Beat), r(10_000))
            .expect("stops");
        let back = seq
            .return_to_arrangement(LaneId(1), Quantise::Grid(Grid::Bar), r(30_000))
            .expect("returns");
        assert_eq!(
            back.at,
            Some(Scheduled {
                frame: 96_000,
                tick: 4 * PPQ
            })
        );
        let mut got = Vec::new();
        run(&mut seq, 100_000, &mut got);
        let start = got
            .iter()
            .filter(|e| e.frame == 96_000)
            .find_map(|e| match e.body {
                Body::RegionStart { source, cause, .. } => Some((source, cause)),
                _ => None,
            });
        assert_eq!(start, Some((SourcePos::Tick(4 * PPQ), Cause::Launch)));
    }

    #[test]
    fn a_late_edit_is_spliced_and_resolves_like_an_early_one() {
        let (tl1, tl2) = (one_note(), two_notes());

        let mut late = sequencer(&tl2);
        late.set_timeline(&tl1, 0).expect("valid");
        late.play(0).expect("plays");
        let mut a = Vec::new();
        run(&mut late, 100_000, &mut a);
        let report = late.set_timeline(&tl2, 30_000).expect("valid");
        assert_eq!(report.effective, 30_000);
        assert_eq!(report.retracted_from, Some(30_000));
        assert_eq!(report.generation, Generation(1));
        run(&mut late, 200_000, &mut a);

        let mut early = sequencer(&tl2);
        early.set_timeline(&tl1, 0).expect("valid");
        early.play(0).expect("plays");
        let report = early.set_timeline(&tl2, 30_000).expect("valid");
        assert_eq!(report.retracted_from, None);
        let mut b = Vec::new();
        run(&mut early, 200_000, &mut b);

        assert!(a.iter().any(|e| matches!(e.body, Body::Splice)));
        assert!(!b.iter().any(|e| matches!(e.body, Body::Splice)));
        let resolved = Event::resolve(&a);
        assert_eq!(resolved, Event::resolve(&b));
        assert_eq!(
            kinds(&resolved),
            [
                (0, "started"),
                (0, "start"),
                (0, "on"),
                (24_000, "off"),
                (30_000, "stop"),
                (30_000, "start"),
                (36_000, "on"),
                (42_000, "off"),
                (48_000, "stop"),
            ]
        );
    }

    #[test]
    fn a_launch_while_stopped_waits_for_play() {
        let clip = Clip::new(
            RegionId(2),
            Some(PPQ),
            Source::Notes {
                notes: vec![Note::new(NoteId(1), 0, PPQ / 2, 60, 100)],
                len: PPQ,
                window: Window::at(0),
            },
        );
        let tl = Timeline {
            lanes: vec![Lane::new(LaneId(1), LaneKind::Notes).with_clip(clip)],
            ..Timeline::default()
        };
        let mut seq = sequencer(&tl);
        seq.set_timeline(&tl, 0).expect("valid");
        let request = Request {
            requested: 0,
            earliest: 0,
        };
        let quantise = Quantise::Grid(Grid::Bar);
        let launched = seq
            .launch_clip(LaneId(1), RegionId(2), quantise, request)
            .expect("launches");
        assert_eq!(launched.at, None);
        let waiting = PendingLaunch {
            lane: LaneId(1),
            action: LaunchAction::Play(RegionId(2)),
            at: None,
        };
        assert_eq!(seq.pending(0).collect::<Vec<_>>(), [waiting]);
        assert!(!seq.is_playing());

        seq.play(1_000).expect("plays");
        let at = seq.pending(0).next().and_then(|p| p.at);
        assert_eq!(
            at,
            Some(Scheduled {
                frame: 1_000,
                tick: 0
            })
        );
        let mut got = Vec::new();
        run(&mut seq, 50_000, &mut got);
        assert_eq!(
            kinds(&got),
            [
                (1_000, "started"),
                (1_000, "start"),
                (1_000, "on"),
                (13_000, "off"),
                (25_000, "stop"),
            ]
        );
        assert!(matches!(
            got[1].body,
            Body::RegionStart {
                region: RegionId(2),
                cause: Cause::Launch,
                ..
            }
        ));
    }

    #[test]
    fn a_refused_timeline_changes_nothing() {
        let tl = one_note();
        let mut a = sequencer(&tl);
        let mut b = sequencer(&tl);
        for s in [&mut a, &mut b] {
            s.set_timeline(&tl, 0).expect("valid");
            s.play(0).expect("plays");
        }
        let mut bad = one_note();
        let overlap = bad.lanes[0].regions[0].clone();
        bad.lanes[0].regions.push(Region {
            id: RegionId(9),
            start: PPQ,
            ..overlap
        });
        assert!(a.set_timeline(&bad, 10_000).is_err());
        let (mut ea, mut eb) = (Vec::new(), Vec::new());
        run(&mut a, 100_000, &mut ea);
        run(&mut b, 100_000, &mut eb);
        assert_eq!(ea, eb);
    }

    #[test]
    fn compile_errors() {
        let tl = one_note();
        let mut seq = sequencer(&tl);
        seq.set_timeline(&tl, 0).expect("valid");
        seq.play(0).expect("plays");
        let mut small = Plan::with_capacity(1);
        let c = seq.compile(100_000, &mut small).expect("compiles");
        assert_eq!((c.emitted, c.reached, c.complete), (1, 0, false));
        assert_eq!(seq.compile(100_000, &mut small), Err(CompileError::NoRoom));
        let mut big = Plan::with_capacity(64);
        assert!(seq.compile(100_000, &mut big).expect("compiles").complete);
        big.clear();
        assert_eq!(
            seq.compile(50, &mut big),
            Err(CompileError::UntilBeforeReached {
                until: 50,
                reached: 100_000
            })
        );
    }
}
