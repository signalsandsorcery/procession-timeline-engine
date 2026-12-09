//! An optional audio-thread consumer of compiled events: a fixed queue, splice handling,
//! and the sounding state needed to guarantee that no note or region is ever left stuck.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;

use crate::event::{Body, Cause, Event};
use crate::model::{Generation, LaneId, NoteId, RegionId};
use crate::time::Frame;

/// The capacities of a [`Player`], fixed at creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlayerCaps {
    /// Events queued and not yet due. Size it for the sequencer's lookahead.
    pub queued_events: usize,
    /// Notes sounding at once, across all lanes.
    pub held_notes: usize,
    /// Lanes with a region sounding at once.
    pub lanes: usize,
}

/// What a [`Player`] has had to work around since it was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PlayerStats {
    /// Splices that arrived after their frame had already been rendered.
    ///
    /// If this grows, raise the sequencer's margin.
    pub late_splices: u64,
    /// The largest lateness of a splice, in frames.
    pub worst_lateness: Frame,
    /// Events delivered after their frame, at offset 0 of a later block.
    pub late_events: u64,
    /// Note ons and region starts dropped because the held-note or lane table was full.
    ///
    /// A dropped start is never sounded, so it can never get stuck.
    pub overflowed: u64,
}

/// The queue of a [`Player`] is full.
///
/// The event was not queued. Render a block, then push it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Full;

impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the player's event queue is full")
    }
}

impl Error for Full {}

/// A note the player has passed on and not yet ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldNote {
    lane: LaneId,
    region: RegionId,
    note: NoteId,
    /// The frame of its note-on event.
    on: Frame,
    /// A late splice retracted its note-on: end it at the next block.
    doomed: bool,
}

/// A region the player has passed on and not yet stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SoundingRegion {
    lane: LaneId,
    region: RegionId,
    /// The frame of its start event.
    on: Frame,
    /// A late splice retracted its start: stop it at the next block.
    doomed: bool,
}

/// The audio-thread side of the crate.
///
/// The player queues compiled events, applies splices, and hands each block's events to the
/// graph with their offsets inside the block. It is optional: an application may apply events
/// itself, following the rules below.
///
/// # Use
///
/// 1. [`Player::push`] every event of every [`crate::Plan`], in the order compiled. This may
///    run on the audio thread after taking events from the application's queue.
/// 2. Call [`Player::render`] once per block, with blocks in increasing order.
///
/// Neither method ever allocates; everything is sized in [`Player::new`].
///
/// # Rules
///
/// **Splices.**
/// - A [`Body::Splice`] at frame `F` discards every queued event at or after `F`, exactly as
///   [`Event::resolve`] does. It is consumed and never reaches the sink.
/// - A splice that arrives after `F` has been rendered is *late*. Every note and region
///   started at or after `F` is ended at the start of the next block, by a synthesised
///   [`Body::NoteOff`] or [`Body::RegionStop`] with [`Cause::Edit`]. The corrected events
///   that follow are then delivered late, at offset 0.
/// - Onsets in the late window may sound late, but no note or region is ever left stuck.
///
/// **Late events.**
/// - An event whose frame is before the block is delivered at offset 0, keeping its own
///   `frame`.
/// - The graph can advance a starting source by `block_start − event.frame`. The player
///   cannot do it, because it knows neither the sound's rate nor the tempo map.
///
/// **Notes.**
/// - Chased note ons are not passed on by default, and are not tracked. See
///   [`Player::set_sound_chased`].
/// - An off for a note the player does not hold is dropped.
/// - A note-on for a note already held first ends it with a synthesised off.
///
/// **Regions.**
/// - A stop or wrap for a region not sounding on its lane is dropped.
/// - A start on a lane where another region still sounds first stops that one with a
///   synthesised stop.
///
/// **Overflow.** When the held-note or lane table is full, a further note-on or region start
/// is dropped and counted in [`PlayerStats::overflowed`].
///
/// Synthesised events carry the frame at which they are applied and the latest generation
/// seen.
#[derive(Clone, Debug)]
pub struct Player {
    queue: VecDeque<Event>,
    queue_cap: usize,
    notes: Vec<HeldNote>,
    note_cap: usize,
    regions: Vec<SoundingRegion>,
    region_cap: usize,
    /// Every frame below this has been rendered.
    played: Frame,
    generation: Generation,
    sound_chased: bool,
    stats: PlayerStats,
}

impl Player {
    /// A player with the given capacities. This is its only allocation.
    pub fn new(caps: PlayerCaps) -> Self {
        Self {
            queue: VecDeque::with_capacity(caps.queued_events),
            queue_cap: caps.queued_events,
            notes: Vec::with_capacity(caps.held_notes),
            note_cap: caps.held_notes,
            regions: Vec::with_capacity(caps.lanes),
            region_cap: caps.lanes,
            played: 0,
            generation: Generation(0),
            sound_chased: false,
            stats: PlayerStats::default(),
        }
    }

    /// Chooses whether chased note ons are passed to the sink. The default is `false`.
    ///
    /// When `true`, chased notes are passed on and tracked like any other note, so their offs
    /// are passed on too.
    pub fn set_sound_chased(&mut self, yes: bool) {
        self.sound_chased = yes;
    }

    /// Whether chased note ons are passed to the sink.
    pub fn sounds_chased(&self) -> bool {
        self.sound_chased
    }

    /// Queues an event, or applies it at once if it is a splice.
    ///
    /// Events must be pushed in the order the sequencer compiled them.
    ///
    /// # Errors
    ///
    /// [`Full`] if the queue holds [`PlayerCaps::queued_events`] events. A splice never
    /// fails, since it takes no room.
    pub fn push(&mut self, e: Event) -> Result<(), Full> {
        if matches!(e.body, Body::Splice) {
            self.splice(e.frame, e.generation);
            return Ok(());
        }
        if self.queue.len() >= self.queue_cap {
            return Err(Full);
        }
        self.generation = e.generation;
        self.queue.push_back(e);
        Ok(())
    }

    /// Hands the sink the events of the block `[start, start + len)`.
    ///
    /// It calls `sink(offset, &event)` for each event in order, with `offset` the event's
    /// position inside the block. It first delivers:
    /// - offs and stops synthesised by late splices;
    /// - events whose frame is before `start`, at offset 0.
    ///
    /// Blocks must not move backwards. A gap between blocks is allowed: events in it are
    /// delivered late.
    pub fn render(&mut self, start: Frame, len: u32, sink: &mut impl FnMut(u32, &Event)) {
        let end = start.saturating_add(Frame::from(len));
        self.end_doomed(start, sink);
        while let Some(&e) = self.queue.front() {
            if e.frame >= end {
                break;
            }
            self.queue.pop_front();
            if e.frame < start {
                self.stats.late_events += 1;
            }
            let offset = e.frame.saturating_sub(start) as u32;
            self.deliver(e.frame.max(start), offset, e, sink);
        }
        self.played = self.played.max(end);
    }

    /// What the player has had to work around.
    pub fn stats(&self) -> PlayerStats {
        self.stats
    }

    /// How many events are queued.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// How many notes are sounding.
    pub fn held_notes(&self) -> usize {
        self.notes.len()
    }

    /// Every frame below this has been rendered.
    pub fn played_until(&self) -> Frame {
        self.played
    }

    /// Forgets every queued event and all sounding state, keeping the statistics.
    ///
    /// Use it after the application has silenced the graph itself, for example when the
    /// device restarts.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.notes.clear();
        self.regions.clear();
    }

    /// Applies a splice at frame `at` of generation `g`.
    fn splice(&mut self, at: Frame, g: Generation) {
        self.generation = g;
        self.queue.retain(|e| e.frame < at);
        if at < self.played {
            self.stats.late_splices += 1;
            self.stats.worst_lateness = self.stats.worst_lateness.max(self.played - at);
            for n in &mut self.notes {
                if n.on >= at {
                    n.doomed = true;
                }
            }
            for r in &mut self.regions {
                if r.on >= at {
                    r.doomed = true;
                }
            }
        }
    }

    /// Ends every note and region a late splice retracted, at offset 0 of the block.
    ///
    /// Notes end first, then regions, each in table order.
    fn end_doomed(&mut self, start: Frame, sink: &mut impl FnMut(u32, &Event)) {
        let generation = self.generation;
        self.notes.retain(|n| {
            if n.doomed {
                let off = Event {
                    frame: start,
                    generation,
                    body: Body::NoteOff {
                        lane: n.lane,
                        region: n.region,
                        note: n.note,
                        cause: Cause::Edit,
                    },
                };
                sink(0, &off);
            }
            !n.doomed
        });
        self.regions.retain(|r| {
            if r.doomed {
                let stop = Event {
                    frame: start,
                    generation,
                    body: Body::RegionStop {
                        lane: r.lane,
                        region: r.region,
                        cause: Cause::Edit,
                    },
                };
                sink(0, &stop);
            }
            !r.doomed
        });
    }

    /// An event the player makes itself, applied at frame `at`.
    fn synth(&self, at: Frame, body: Body) -> Event {
        Event {
            frame: at,
            generation: self.generation,
            body,
        }
    }

    fn note_index(&self, lane: LaneId, region: RegionId, note: NoteId) -> Option<usize> {
        self.notes
            .iter()
            .position(|n| n.lane == lane && n.region == region && n.note == note)
    }

    fn lane_index(&self, lane: LaneId) -> Option<usize> {
        self.regions.iter().position(|r| r.lane == lane)
    }

    /// Tracks one event and passes it on if it should sound. `at` is the frame at which it
    /// is applied.
    fn deliver(&mut self, at: Frame, offset: u32, e: Event, sink: &mut impl FnMut(u32, &Event)) {
        match e.body {
            // Splices are applied in `push` and never queued.
            Body::Splice => {}
            Body::Transport(_) | Body::Param { .. } => sink(offset, &e),
            Body::NoteOn {
                lane,
                region,
                note,
                chased,
                ..
            } => {
                if chased && !self.sound_chased {
                    return;
                }
                if let Some(i) = self.note_index(lane, region, note) {
                    let off = self.synth(
                        at,
                        Body::NoteOff {
                            lane,
                            region,
                            note,
                            cause: Cause::Edit,
                        },
                    );
                    sink(offset, &off);
                    self.notes[i].on = e.frame;
                    self.notes[i].doomed = false;
                    sink(offset, &e);
                    return;
                }
                if self.notes.len() >= self.note_cap {
                    self.stats.overflowed += 1;
                    return;
                }
                self.notes.push(HeldNote {
                    lane,
                    region,
                    note,
                    on: e.frame,
                    doomed: false,
                });
                sink(offset, &e);
            }
            Body::NoteOff {
                lane, region, note, ..
            } => {
                if let Some(i) = self.note_index(lane, region, note) {
                    self.notes.swap_remove(i);
                    sink(offset, &e);
                }
            }
            Body::RegionStart { lane, region, .. } => {
                let entry = SoundingRegion {
                    lane,
                    region,
                    on: e.frame,
                    doomed: false,
                };
                if let Some(i) = self.lane_index(lane) {
                    let old = self.regions[i];
                    let stop = self.synth(
                        at,
                        Body::RegionStop {
                            lane,
                            region: old.region,
                            cause: Cause::Edit,
                        },
                    );
                    sink(offset, &stop);
                    self.regions[i] = entry;
                    sink(offset, &e);
                    return;
                }
                if self.regions.len() >= self.region_cap {
                    self.stats.overflowed += 1;
                    return;
                }
                self.regions.push(entry);
                sink(offset, &e);
            }
            Body::RegionStop { lane, region, .. } => {
                if let Some(i) = self.lane_index(lane)
                    && self.regions[i].region == region
                {
                    self.regions.swap_remove(i);
                    sink(offset, &e);
                }
            }
            Body::LoopWrap { lane, region, .. } => {
                if self
                    .lane_index(lane)
                    .is_some_and(|i| self.regions[i].region == region)
                {
                    sink(offset, &e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{SourcePos, TransportMark};

    fn ev(frame: Frame, generation: u32, body: Body) -> Event {
        Event {
            frame,
            generation: Generation(generation),
            body,
        }
    }

    fn on(note: u32) -> Body {
        Body::NoteOn {
            lane: LaneId(1),
            region: RegionId(1),
            note: NoteId(note),
            key: 60,
            velocity: 100,
            chased: false,
        }
    }

    fn player() -> Player {
        Player::new(PlayerCaps {
            queued_events: 8,
            held_notes: 4,
            lanes: 2,
        })
    }

    fn collect(p: &mut Player, start: Frame, len: u32) -> Vec<(u32, Event)> {
        let mut out = Vec::new();
        p.render(start, len, &mut |o, e| out.push((o, *e)));
        out
    }

    #[test]
    fn splices_cut_the_tail_and_never_grow_the_queue() {
        let mut p = player();
        let cap = p.queue.capacity();
        for k in 0..8 {
            p.push(ev(
                k * 10,
                0,
                Body::Transport(TransportMark::Started { at: 0 }),
            ))
            .expect("room");
        }
        assert_eq!(p.push(ev(90, 0, on(1))), Err(Full));
        p.push(ev(35, 1, Body::Splice)).expect("splices never fail");
        assert_eq!(p.queued(), 4);
        assert_eq!(p.queue.capacity(), cap);
        assert_eq!(p.stats().late_splices, 0);
    }

    #[test]
    fn a_late_splice_ends_what_it_retracted() {
        let mut p = player();
        p.push(ev(10, 0, on(1))).expect("room");
        p.push(ev(50, 0, on(2))).expect("room");
        assert_eq!(collect(&mut p, 0, 64).len(), 2);
        p.push(ev(40, 1, Body::Splice)).expect("splices never fail");
        p.push(ev(40, 1, on(3))).expect("room");
        let got = collect(&mut p, 64, 64);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            (
                0,
                ev(
                    64,
                    1,
                    Body::NoteOff {
                        lane: LaneId(1),
                        region: RegionId(1),
                        note: NoteId(2),
                        cause: Cause::Edit
                    }
                )
            )
        );
        assert_eq!(got[1], (0, ev(40, 1, on(3))));
        let s = p.stats();
        assert_eq!(
            (s.late_splices, s.worst_lateness, s.late_events),
            (1, 24, 1)
        );
        assert_eq!(p.held_notes(), 2);
    }

    #[test]
    fn chased_notes_and_stray_offs_are_filtered() {
        let mut p = player();
        let chased = Body::NoteOn {
            lane: LaneId(1),
            region: RegionId(1),
            note: NoteId(7),
            key: 60,
            velocity: 1,
            chased: true,
        };
        let off = Body::NoteOff {
            lane: LaneId(1),
            region: RegionId(1),
            note: NoteId(7),
            cause: Cause::Timeline,
        };
        p.push(ev(0, 0, chased)).expect("room");
        p.push(ev(5, 0, off)).expect("room");
        assert!(collect(&mut p, 0, 16).is_empty());
        p.set_sound_chased(true);
        p.push(ev(20, 0, chased)).expect("room");
        p.push(ev(25, 0, off)).expect("room");
        assert_eq!(collect(&mut p, 16, 16).len(), 2);
    }

    #[test]
    fn region_events_need_a_sounding_region() {
        let mut p = player();
        let start = |r| Body::RegionStart {
            lane: LaneId(1),
            region: RegionId(r),
            source: SourcePos::Tick(0),
            cause: Cause::Timeline,
        };
        let wrap = Body::LoopWrap {
            lane: LaneId(1),
            region: RegionId(9),
            source: SourcePos::Tick(0),
        };
        p.push(ev(0, 0, wrap)).expect("room");
        p.push(ev(1, 0, start(1))).expect("room");
        p.push(ev(2, 0, start(2))).expect("room");
        let got = collect(&mut p, 0, 8);
        let kinds: Vec<_> = got
            .iter()
            .map(|(_, e)| match e.body {
                Body::RegionStart { region, .. } => ("start", region.0),
                Body::RegionStop { region, .. } => ("stop", region.0),
                _ => ("other", 0),
            })
            .collect();
        assert_eq!(kinds, [("start", 1), ("stop", 1), ("start", 2)]);
    }
}
