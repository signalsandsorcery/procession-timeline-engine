//! Timed events, their fixed-size encoding, and the plan buffer they are compiled into.

use crate::error::DecodeError;
use crate::math;
use crate::model::{Generation, LaneId, NoteId, ParamId, RegionId};
use crate::time::{Frame, Ticks};

/// One timed event for the audio graph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    /// The output frame at which it takes effect.
    pub frame: Frame,
    /// How many retractions the sequencer had issued when it emitted this event.
    ///
    /// A [`Body::Splice`] of generation `g` discards queued events with a lower generation
    /// at or after its frame. The generation is a delivery stamp, not part of the resolved
    /// stream.
    pub generation: Generation,
    /// What happens.
    pub body: Body,
}

/// What an event does.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Body {
    /// Discard queued events with a lower generation whose frame is at or after this one.
    ///
    /// It is emitted only when a change retracts events already compiled, and it comes
    /// first among the events of its frame.
    Splice,
    /// The transport started, stopped or jumped at this frame.
    Transport(TransportMark),
    /// A region or clip starts sounding at this frame.
    RegionStart {
        /// Its lane.
        lane: LaneId,
        /// The region or clip.
        region: RegionId,
        /// Where in its source it starts.
        ///
        /// For audio this is a frame of the sound. For notes and automation it is a tick of
        /// the content.
        source: SourcePos,
        /// Why it starts.
        cause: Cause,
    },
    /// A region or clip stops sounding at this frame.
    RegionStop {
        /// Its lane.
        lane: LaneId,
        /// The region or clip.
        region: RegionId,
        /// Why it stops.
        cause: Cause,
    },
    /// A looped region wraps at this frame and continues from `source`, the loop's start.
    LoopWrap {
        /// Its lane.
        lane: LaneId,
        /// The region or clip.
        region: RegionId,
        /// Where in its source it continues from.
        source: SourcePos,
    },
    /// A note starts at this frame.
    NoteOn {
        /// Its lane.
        lane: LaneId,
        /// Its region or clip.
        region: RegionId,
        /// The note.
        note: NoteId,
        /// Its key.
        key: u8,
        /// Its velocity.
        velocity: u16,
        /// `true` if the note started before a seek, a start, a jump or an edit and is held
        /// across it.
        ///
        /// Chased notes are not meant to be sounded by default. A graph that skips them
        /// must ignore offs for notes it does not hold.
        chased: bool,
    },
    /// A note ends at this frame.
    NoteOff {
        /// Its lane.
        lane: LaneId,
        /// Its region or clip.
        region: RegionId,
        /// The note.
        note: NoteId,
        /// Why it ends.
        cause: Cause,
    },
    /// A parameter takes `value` at this frame, then follows `ramp`.
    Param {
        /// Its automation lane.
        lane: LaneId,
        /// The parameter.
        param: ParamId,
        /// Its value at this frame.
        value: f32,
        /// How it moves from here until the next `Param` event of the lane.
        ramp: Ramp,
    },
}

/// A transport discontinuity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransportMark {
    /// Started playing from a tick.
    Started {
        /// The tick it started from.
        at: Ticks,
    },
    /// Stopped at a tick.
    Stopped {
        /// The tick it stopped at.
        at: Ticks,
    },
    /// Jumped from one tick to another, by a seek or the transport loop.
    Jumped {
        /// The tick it left.
        from: Ticks,
        /// The tick it continues from.
        to: Ticks,
    },
}

/// Why a region starts or stops, or a note ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Cause {
    /// The timeline: a region's start or end, a note's end, or a loop pass's end.
    Timeline,
    /// A launch or a stop of a clip or scene.
    Launch,
    /// The transport: play, stop, seek or loop jump.
    Transport,
    /// An edit to the timeline or tempo map.
    Edit,
}

/// A position inside a region's source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SourcePos {
    /// A frame of an audio source, at the source's native rate.
    Frame(SourceFrame),
    /// A tick of note or automation content.
    Tick(Ticks),
}

/// A frame of an audio source in 32.32 fixed point: whole frames and a fraction in units of
/// 2⁻³².
///
/// It is exact when the source's rate equals the output rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SourceFrame {
    /// Whole frames.
    pub whole: u64,
    /// The fraction of a frame, in units of 2⁻³².
    pub frac: u32,
}

impl SourceFrame {
    /// A whole frame.
    pub const fn from_whole(whole: u64) -> Self {
        Self { whole, frac: 0 }
    }

    /// The position as a float, for display. The `u64` to `f64` conversion rounds above
    /// 2⁵³ frames.
    pub fn as_f64(self) -> f64 {
        self.whole as f64 + f64::from(self.frac) / (1u64 << 32) as f64
    }

    /// `num / den` frames, rounded down to 32.32. `den` must be non-zero and below 2⁹⁶.
    pub(crate) fn from_fraction(num: u128, den: u128) -> Self {
        let whole = num / den;
        let rem = num % den;
        Self {
            whole: whole as u64,
            frac: ((rem << 32) / den) as u32,
        }
    }
}

/// How a parameter moves after a [`Body::Param`] event.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Ramp {
    /// It holds its value.
    Step,
    /// It moves linearly in frames, reaching `to` at frame `until`.
    Linear {
        /// The frame at which it reaches `to`.
        until: Frame,
        /// Its value at `until`.
        to: f32,
    },
    /// It moves by a constant ratio per frame, reaching `to` at frame `until`.
    ///
    /// The start value and `to` are non-zero and of the same sign.
    Exponential {
        /// The frame at which it reaches `to`.
        until: Frame,
        /// Its value at `until`.
        to: f32,
    },
}

impl Ramp {
    /// The value at frame `at`, for a ramp that starts at frame `start` with value `from`.
    ///
    /// Behaviour at the ends and at boundary cases:
    /// - Before `start` the value is `from`.
    /// - At or after `until` the value is `to`.
    /// - An exponential ramp whose ends touch zero or differ in sign is evaluated linearly.
    ///
    /// The result is bit-identical on every platform.
    pub fn value_at(&self, start: Frame, from: f32, at: Frame) -> f32 {
        let (exponential, until, to) = match *self {
            Ramp::Step => return from,
            Ramp::Linear { until, to } => (false, until, to),
            Ramp::Exponential { until, to } => (true, until, to),
        };
        if at <= start {
            return from;
        }
        if at >= until {
            return to;
        }
        math::interpolate(exponential, from, to, at - start, until - start)
    }
}

const TAG_SPLICE: u8 = 0;
const TAG_TRANSPORT: u8 = 1;
const TAG_REGION_START: u8 = 2;
const TAG_REGION_STOP: u8 = 3;
const TAG_LOOP_WRAP: u8 = 4;
const TAG_NOTE_ON: u8 = 5;
const TAG_NOTE_OFF: u8 = 6;
const TAG_PARAM: u8 = 7;

impl Event {
    /// The length of [`Event::encode`]'s output, in bytes.
    pub const ENCODED_LEN: usize = 40;

    /// A fixed 40-byte little-endian form, for crossing a `postMessage` boundary or a
    /// byte ring.
    ///
    /// Layout:
    ///
    /// | Bytes | Content |
    /// |---|---|
    /// | 0..8 | frame |
    /// | 8..12 | generation |
    /// | 12 | kind |
    /// | 13.. | the body's fields in declaration order |
    ///
    /// Within the body:
    /// - ids are 4 bytes;
    /// - an `f32` is its bit pattern;
    /// - a [`SourcePos`] is a kind byte followed by 12 bytes;
    /// - unused bytes are zero.
    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut w = Writer {
            bytes: [0; Self::ENCODED_LEN],
            at: 0,
        };
        w.put(self.frame.to_le_bytes());
        w.put(self.generation.0.to_le_bytes());
        match self.body {
            Body::Splice => w.byte(TAG_SPLICE),
            Body::Transport(mark) => {
                w.byte(TAG_TRANSPORT);
                let (kind, a, b) = match mark {
                    TransportMark::Started { at } => (0, at, 0),
                    TransportMark::Stopped { at } => (1, at, 0),
                    TransportMark::Jumped { from, to } => (2, from, to),
                };
                w.byte(kind);
                w.put(a.to_le_bytes());
                w.put(b.to_le_bytes());
            }
            Body::RegionStart {
                lane,
                region,
                source,
                cause,
            } => {
                w.byte(TAG_REGION_START);
                w.put(lane.0.to_le_bytes());
                w.put(region.0.to_le_bytes());
                w.source(source);
                w.byte(cause_tag(cause));
            }
            Body::RegionStop {
                lane,
                region,
                cause,
            } => {
                w.byte(TAG_REGION_STOP);
                w.put(lane.0.to_le_bytes());
                w.put(region.0.to_le_bytes());
                w.byte(cause_tag(cause));
            }
            Body::LoopWrap {
                lane,
                region,
                source,
            } => {
                w.byte(TAG_LOOP_WRAP);
                w.put(lane.0.to_le_bytes());
                w.put(region.0.to_le_bytes());
                w.source(source);
            }
            Body::NoteOn {
                lane,
                region,
                note,
                key,
                velocity,
                chased,
            } => {
                w.byte(TAG_NOTE_ON);
                w.put(lane.0.to_le_bytes());
                w.put(region.0.to_le_bytes());
                w.put(note.0.to_le_bytes());
                w.byte(key);
                w.put(velocity.to_le_bytes());
                w.byte(u8::from(chased));
            }
            Body::NoteOff {
                lane,
                region,
                note,
                cause,
            } => {
                w.byte(TAG_NOTE_OFF);
                w.put(lane.0.to_le_bytes());
                w.put(region.0.to_le_bytes());
                w.put(note.0.to_le_bytes());
                w.byte(cause_tag(cause));
            }
            Body::Param {
                lane,
                param,
                value,
                ramp,
            } => {
                w.byte(TAG_PARAM);
                w.put(lane.0.to_le_bytes());
                w.put(param.0.to_le_bytes());
                w.put(value.to_bits().to_le_bytes());
                let (kind, until, to) = match ramp {
                    Ramp::Step => (0, 0, 0.0),
                    Ramp::Linear { until, to } => (1, until, to),
                    Ramp::Exponential { until, to } => (2, until, to),
                };
                w.byte(kind);
                w.put(until.to_le_bytes());
                w.put(to.to_bits().to_le_bytes());
            }
        }
        w.bytes
    }

    /// Reads the form written by [`Event::encode`]. `decode(&e.encode()) == Ok(e)` for every
    /// event, including NaN values bit for bit.
    ///
    /// # Errors
    ///
    /// - [`DecodeError::BadTag`] for an unknown event kind.
    /// - [`DecodeError::Malformed`] for an unknown value in a field: a transport mark,
    ///   cause, source kind, ramp kind or flag.
    pub fn decode(bytes: &[u8; Self::ENCODED_LEN]) -> Result<Self, DecodeError> {
        let mut r = Reader { bytes, at: 0 };
        let frame = r.u64();
        let generation = Generation(r.u32());
        let tag = r.byte();
        let body = match tag {
            TAG_SPLICE => Body::Splice,
            TAG_TRANSPORT => {
                let at = r.at;
                let kind = r.byte();
                let a = r.i64();
                let b = r.i64();
                Body::Transport(match kind {
                    0 => TransportMark::Started { at: a },
                    1 => TransportMark::Stopped { at: a },
                    2 => TransportMark::Jumped { from: a, to: b },
                    value => return Err(DecodeError::Malformed { at, value }),
                })
            }
            TAG_REGION_START => Body::RegionStart {
                lane: LaneId(r.u32()),
                region: RegionId(r.u32()),
                source: r.source()?,
                cause: r.cause()?,
            },
            TAG_REGION_STOP => Body::RegionStop {
                lane: LaneId(r.u32()),
                region: RegionId(r.u32()),
                cause: r.cause()?,
            },
            TAG_LOOP_WRAP => Body::LoopWrap {
                lane: LaneId(r.u32()),
                region: RegionId(r.u32()),
                source: r.source()?,
            },
            TAG_NOTE_ON => Body::NoteOn {
                lane: LaneId(r.u32()),
                region: RegionId(r.u32()),
                note: NoteId(r.u32()),
                key: r.byte(),
                velocity: u16::from_le_bytes(r.take()),
                chased: r.flag()?,
            },
            TAG_NOTE_OFF => Body::NoteOff {
                lane: LaneId(r.u32()),
                region: RegionId(r.u32()),
                note: NoteId(r.u32()),
                cause: r.cause()?,
            },
            TAG_PARAM => {
                let lane = LaneId(r.u32());
                let param = ParamId(r.u32());
                let value = f32::from_bits(r.u32());
                let at = r.at;
                let kind = r.byte();
                let until = r.u64();
                let to = f32::from_bits(r.u32());
                let ramp = match kind {
                    0 => Ramp::Step,
                    1 => Ramp::Linear { until, to },
                    2 => Ramp::Exponential { until, to },
                    value => return Err(DecodeError::Malformed { at, value }),
                };
                Body::Param {
                    lane,
                    param,
                    value,
                    ramp,
                }
            }
            other => return Err(DecodeError::BadTag(other)),
        };
        Ok(Event {
            frame,
            generation,
            body,
        })
    }

    /// The resolved stream of a delivered stream.
    ///
    /// For each [`Body::Splice`], every earlier event at or after its frame is discarded.
    /// The splice markers themselves are dropped, and every generation is set to 0.
    ///
    /// Two deliveries of the same commands resolve to the same stream, however they were
    /// cut. This allocates; it is for tests and tools, not for the audio thread.
    pub fn resolve(stream: &[Event]) -> Vec<Event> {
        let mut out: Vec<Event> = Vec::with_capacity(stream.len());
        for e in stream {
            if matches!(e.body, Body::Splice) {
                let from = e.frame;
                out.retain(|k| k.frame < from);
            } else {
                out.push(Event {
                    generation: Generation(0),
                    ..*e
                });
            }
        }
        out
    }
}

fn cause_tag(cause: Cause) -> u8 {
    match cause {
        Cause::Timeline => 0,
        Cause::Launch => 1,
        Cause::Transport => 2,
        Cause::Edit => 3,
    }
}

/// Writes fields at increasing offsets into a zeroed array.
struct Writer {
    bytes: [u8; Event::ENCODED_LEN],
    at: usize,
}

impl Writer {
    fn byte(&mut self, v: u8) {
        self.bytes[self.at] = v;
        self.at += 1;
    }

    fn put<const N: usize>(&mut self, v: [u8; N]) {
        self.bytes[self.at..self.at + N].copy_from_slice(&v);
        self.at += N;
    }

    fn source(&mut self, s: SourcePos) {
        match s {
            SourcePos::Frame(f) => {
                self.byte(0);
                self.put(f.whole.to_le_bytes());
                self.put(f.frac.to_le_bytes());
            }
            SourcePos::Tick(t) => {
                self.byte(1);
                self.put(t.to_le_bytes());
                self.put([0u8; 4]);
            }
        }
    }
}

/// Reads fields at increasing offsets.
struct Reader<'a> {
    bytes: &'a [u8; Event::ENCODED_LEN],
    at: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        out.copy_from_slice(&self.bytes[self.at..self.at + N]);
        self.at += N;
        out
    }

    fn byte(&mut self) -> u8 {
        let v = self.bytes[self.at];
        self.at += 1;
        v
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }

    fn i64(&mut self) -> i64 {
        i64::from_le_bytes(self.take())
    }

    fn flag(&mut self) -> Result<bool, DecodeError> {
        let at = self.at;
        match self.byte() {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(DecodeError::Malformed { at, value }),
        }
    }

    fn cause(&mut self) -> Result<Cause, DecodeError> {
        let at = self.at;
        match self.byte() {
            0 => Ok(Cause::Timeline),
            1 => Ok(Cause::Launch),
            2 => Ok(Cause::Transport),
            3 => Ok(Cause::Edit),
            value => Err(DecodeError::Malformed { at, value }),
        }
    }

    fn source(&mut self) -> Result<SourcePos, DecodeError> {
        let at = self.at;
        match self.byte() {
            0 => {
                let whole = self.u64();
                let frac = self.u32();
                Ok(SourcePos::Frame(SourceFrame { whole, frac }))
            }
            1 => {
                let t = self.i64();
                let _padding: [u8; 4] = self.take();
                Ok(SourcePos::Tick(t))
            }
            value => Err(DecodeError::Malformed { at, value }),
        }
    }
}

/// A fixed-capacity buffer that [`crate::Sequencer::compile`] appends events to.
///
/// It is allocated once and never grows. Read [`Plan::events`], hand them on, then
/// [`Plan::clear`] it before the next compile.
#[derive(Clone, Debug)]
pub struct Plan {
    events: Vec<Event>,
    cap: usize,
}

impl Plan {
    /// A plan holding at most `events` events. This is the only allocation.
    pub fn with_capacity(events: usize) -> Self {
        Self {
            events: Vec::with_capacity(events),
            cap: events,
        }
    }

    /// The events compiled since the last [`Plan::clear`], in delivery order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// How many events it holds.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether it holds no events.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Whether it holds as many events as it can.
    pub fn is_full(&self) -> bool {
        self.events.len() >= self.cap
    }

    /// The most events it holds.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Removes every event, keeping the allocation.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// Appends an event if there is room. Never reallocates.
    pub(crate) fn push(&mut self, e: Event) -> bool {
        if self.events.len() < self.cap {
            self.events.push(e);
            true
        } else {
            false
        }
    }

    /// How many more events fit.
    pub(crate) fn remaining(&self) -> usize {
        self.cap - self.events.len()
    }
}

/// What a compile call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Compiled {
    /// How many events it appended to the plan.
    pub emitted: usize,
    /// Every event with a frame below this has been emitted.
    pub reached: Frame,
    /// `true` if it reached the requested `until`.
    ///
    /// `false` if the plan filled first. Call again with a cleared plan; compilation resumes
    /// exactly where it stopped.
    pub complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_kinds() -> Vec<Event> {
        let lane = LaneId(7);
        let region = RegionId(9);
        let bodies = [
            Body::Splice,
            Body::Transport(TransportMark::Started { at: 5 }),
            Body::Transport(TransportMark::Stopped { at: 6 }),
            Body::Transport(TransportMark::Jumped { from: 100, to: -1 }),
            Body::RegionStart {
                lane,
                region,
                source: SourcePos::Frame(SourceFrame {
                    whole: 1 << 40,
                    frac: 3,
                }),
                cause: Cause::Edit,
            },
            Body::RegionStart {
                lane,
                region,
                source: SourcePos::Tick(12_345),
                cause: Cause::Timeline,
            },
            Body::RegionStop {
                lane,
                region,
                cause: Cause::Launch,
            },
            Body::LoopWrap {
                lane,
                region,
                source: SourcePos::Tick(1),
            },
            Body::NoteOn {
                lane,
                region,
                note: NoteId(3),
                key: 60,
                velocity: 65_535,
                chased: true,
            },
            Body::NoteOff {
                lane,
                region,
                note: NoteId(3),
                cause: Cause::Transport,
            },
            Body::Param {
                lane,
                param: ParamId(2),
                value: f32::NAN,
                ramp: Ramp::Step,
            },
            Body::Param {
                lane,
                param: ParamId(2),
                value: 0.5,
                ramp: Ramp::Exponential {
                    until: u64::MAX,
                    to: -0.0,
                },
            },
        ];
        bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| Event {
                frame: (i as u64) * 1_000_003,
                generation: Generation(i as u32),
                body,
            })
            .collect()
    }

    #[test]
    fn encode_round_trips_bit_for_bit() {
        for e in all_kinds() {
            let bytes = e.encode();
            let back = Event::decode(&bytes).expect("decodes");
            assert_eq!(back.encode(), bytes);
            if !matches!(e.body, Body::Param { value, .. } if value.is_nan()) {
                assert_eq!(back, e);
            }
        }
    }

    #[test]
    fn decode_refuses_bad_bytes() {
        let mut bytes = all_kinds()[0].encode();
        bytes[12] = 200;
        assert_eq!(Event::decode(&bytes), Err(DecodeError::BadTag(200)));
        let mut bytes = all_kinds()[9].encode();
        bytes[25] = 9;
        assert_eq!(
            Event::decode(&bytes),
            Err(DecodeError::Malformed { at: 25, value: 9 })
        );
    }

    #[test]
    fn plan_never_exceeds_capacity() {
        let mut plan = Plan::with_capacity(2);
        let e = all_kinds()[0];
        assert!(plan.push(e));
        assert!(plan.push(e));
        assert!(!plan.push(e));
        assert!(plan.is_full());
        assert_eq!(plan.remaining(), 0);
        plan.clear();
        assert_eq!(plan.remaining(), 2);
    }

    #[test]
    fn source_frame_from_fraction() {
        let s = SourceFrame::from_fraction(7, 2);
        assert_eq!(
            s,
            SourceFrame {
                whole: 3,
                frac: 1 << 31
            }
        );
    }

    #[test]
    fn ramp_ends_are_exact() {
        let r = Ramp::Linear {
            until: 100,
            to: 3.0,
        };
        assert_eq!(r.value_at(0, 1.0, 0).to_bits(), 1.0f32.to_bits());
        assert_eq!(r.value_at(0, 1.0, 100).to_bits(), 3.0f32.to_bits());
        assert_eq!(r.value_at(0, 1.0, 50).to_bits(), 2.0f32.to_bits());
        let x = Ramp::Exponential {
            until: 100,
            to: 4.0,
        };
        assert_eq!(x.value_at(0, 1.0, 50).to_bits(), 2.0f32.to_bits());
    }

    #[test]
    fn resolve_applies_splices() {
        let at = |frame, generation, body| Event {
            frame,
            generation: Generation(generation),
            body,
        };
        let mark = |t| Body::Transport(TransportMark::Started { at: t });
        let stream = [
            at(10, 0, mark(1)),
            at(20, 0, mark(2)),
            at(30, 0, mark(3)),
            at(20, 1, Body::Splice),
            at(25, 1, mark(4)),
        ];
        let resolved = Event::resolve(&stream);
        assert_eq!(resolved, vec![at(10, 0, mark(1)), at(25, 0, mark(4))]);
    }
}
