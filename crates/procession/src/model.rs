//! The timeline: plain data the application builds and hands to the sequencer.

use crate::time::{Quantise, Ticks};

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u32);
    };
}

id_type! {
    /// Identifies a lane. Unique within a timeline.
    LaneId
}
id_type! {
    /// Identifies a region or a clip. Unique within a timeline, across all lanes.
    ///
    /// Keep it stable across edits for seamless splices.
    RegionId
}
id_type! {
    /// Identifies a note. Unique within its region or clip.
    NoteId
}
id_type! {
    /// Identifies an automated parameter of the audio graph. Unique within a timeline.
    ParamId
}
id_type! {
    /// Identifies a sound the application resolves.
    AudioId
}
id_type! {
    /// Identifies a scene. Unique within a timeline.
    SceneId
}
id_type! {
    /// A delivery stamp: how many retractions the sequencer had issued when it emitted an
    /// event. It is not part of the resolved stream.
    Generation
}

/// Everything the sequencer plays.
///
/// The sequencer copies it into preallocated arrays when it is installed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    /// The lanes, in the order their events are ordered within a tick.
    pub lanes: Vec<Lane>,
    /// Groups of clips that launch together.
    pub scenes: Vec<Scene>,
    /// Lengths and rates of the sounds audio regions use, for validation and timing.
    pub sources: Vec<AudioSource>,
}

/// A sound's length and native rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSource {
    /// The sound.
    pub id: AudioId,
    /// Its length, in frames of the sound.
    pub frames: u64,
    /// Its native sample rate. Unwarped audio plays at this rate.
    pub sample_rate: u32,
}

/// A track: regions on the timeline plus launchable clips, all of one kind.
#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    /// Unique within the timeline.
    pub id: LaneId,
    /// What every region and clip on this lane holds.
    pub kind: LaneKind,
    /// Regions placed on the timeline. They must not overlap; abutting is fine.
    pub regions: Vec<Region>,
    /// Launchable regions, not placed on the timeline.
    pub clips: Vec<Clip>,
}

impl Lane {
    /// A lane with no regions and no clips.
    pub fn new(id: LaneId, kind: LaneKind) -> Self {
        Self {
            id,
            kind,
            regions: Vec::new(),
            clips: Vec::new(),
        }
    }

    /// Adds a region on the timeline.
    pub fn with_region(mut self, region: Region) -> Self {
        self.regions.push(region);
        self
    }

    /// Adds a launchable clip.
    pub fn with_clip(mut self, clip: Clip) -> Self {
        self.clips.push(clip);
        self
    }
}

/// What a lane holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LaneKind {
    /// Audio regions.
    Audio,
    /// Note regions.
    Notes,
    /// Automation of one parameter.
    Automation {
        /// The parameter driven.
        param: ParamId,
        /// Its value before any region on the lane has sounded, and while the lane is
        /// stopped.
        default: f32,
    },
}

/// A region on the timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    /// Unique within the timeline. Keep it stable across edits.
    pub id: RegionId,
    /// Where it starts on the timeline. Must not be negative.
    pub start: Ticks,
    /// How long it sounds. Must be positive.
    pub length: Ticks,
    /// Bump this when the content changes, so an edit restarts the region.
    pub version: u32,
    /// What it plays.
    pub source: Source,
}

impl Region {
    /// A region at version 0.
    pub fn new(id: RegionId, start: Ticks, length: Ticks, source: Source) -> Self {
        Self {
            id,
            start,
            length,
            version: 0,
            source,
        }
    }
}

/// A launchable region: it starts where it is launched and runs on transport time.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    /// Unique within the timeline, across regions and clips.
    pub id: RegionId,
    /// How long it sounds after launch. `None` means until it is stopped.
    pub length: Option<Ticks>,
    /// Bump this when the content changes, so an edit restarts the clip.
    pub version: u32,
    /// What it plays.
    pub source: Source,
}

impl Clip {
    /// A clip at version 0.
    pub fn new(id: RegionId, length: Option<Ticks>, source: Source) -> Self {
        Self {
            id,
            length,
            version: 0,
            source,
        }
    }
}

/// The content of a region or clip, and the window into it that plays.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Unwarped audio. The window is in frames of the sound.
    Audio {
        /// The sound. It must be listed in [`Timeline::sources`].
        id: AudioId,
        /// Where playback starts in the sound, and the loop, if any.
        window: Window<u64>,
    },
    /// Notes. The window is in ticks of the content.
    Notes {
        /// The notes, in any order. They are sorted when installed.
        notes: Vec<Note>,
        /// The content's length. Notes must start before it.
        len: Ticks,
        /// Where playback starts in the content, and the loop, if any.
        window: Window<Ticks>,
    },
    /// Automation points. The window is in ticks of the content.
    Automation {
        /// The points, in strictly increasing order of [`Point::at`].
        points: Vec<Point>,
        /// The content's length.
        len: Ticks,
        /// Where playback starts in the content, and the loop, if any.
        window: Window<Ticks>,
    },
}

/// Where in its source a region starts, and an optional loop inside the source.
///
/// Rules:
/// - The first pass plays from `offset`.
/// - Each pass after the first plays the loop from its start.
/// - An offset before the loop start plays once into the loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window<T> {
    /// Where playback starts in the source. Must lie inside it, before the loop end.
    pub offset: T,
    /// A loop inside the source that repeats for the region's length.
    pub looping: Option<LoopRange<T>>,
}

impl<T> Window<T> {
    /// A window that starts at `offset` and does not loop.
    pub fn at(offset: T) -> Self {
        Self {
            offset,
            looping: None,
        }
    }

    /// A window that starts at `offset` and loops from `start` to `end`.
    pub fn looped(offset: T, start: T, end: T) -> Self {
        Self {
            offset,
            looping: Some(LoopRange { start, end }),
        }
    }
}

/// A half-open range `[start, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LoopRange<T> {
    /// The first position inside the range.
    pub start: T,
    /// The first position after the range.
    pub end: T,
}

/// A note, in ticks of its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Note {
    /// Unique within its region or clip.
    pub id: NoteId,
    /// Where it starts in the content. Must lie in `[0, len)`.
    pub start: Ticks,
    /// How long it lasts. Must be positive.
    pub length: Ticks,
    /// The MIDI key, `0..=127`.
    pub key: u8,
    /// Velocity, at MIDI 2.0 resolution.
    pub velocity: u16,
}

impl Note {
    /// A note.
    pub fn new(id: NoteId, start: Ticks, length: Ticks, key: u8, velocity: u16) -> Self {
        Self {
            id,
            start,
            length,
            key,
            velocity,
        }
    }
}

/// An automation point, in ticks of its content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Where it lies in the content. Must not be negative.
    pub at: Ticks,
    /// The parameter's value at this point. Must be finite.
    pub value: f32,
    /// How the value moves from this point to the next.
    pub curve: Curve,
}

impl Point {
    /// A point.
    pub fn new(at: Ticks, value: f32, curve: Curve) -> Self {
        Self { at, value, curve }
    }
}

/// How an automation value moves from one point to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Curve {
    /// The value stays at this point's value until the next point.
    Hold,
    /// Linear in musical time.
    Linear,
    /// A constant ratio per unit of musical time: `v₀ · (v₁/v₀)^u`.
    ///
    /// Use it for gain and frequency, which are heard logarithmically. Both ends must be
    /// non-zero and of the same sign.
    Exponential,
}

/// A group of clip launches and lane stops that happen together.
#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    /// Unique within the timeline.
    pub id: SceneId,
    /// What each listed lane does. Lanes not listed are left alone.
    pub slots: Vec<(LaneId, Slot)>,
    /// When the scene launches or stops.
    pub quantise: Quantise,
}

/// What a scene does to one lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// Launch this clip of the lane.
    Play(RegionId),
    /// Stop the lane.
    Stop,
}
