//! Typed errors. Every fallible call changes nothing when it returns an error.

use std::error::Error;
use std::fmt;

use crate::model::{AudioId, LaneId, NoteId, ParamId, RegionId, SceneId};
use crate::time::{Frame, Ticks};

/// A capacity set at creation in [`crate::Caps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cap {
    /// [`crate::Caps::lanes`].
    Lanes,
    /// [`crate::Caps::regions`].
    Regions,
    /// [`crate::Caps::clips`].
    Clips,
    /// [`crate::Caps::notes`].
    Notes,
    /// [`crate::Caps::points`].
    Points,
    /// [`crate::Caps::scenes`].
    Scenes,
    /// [`crate::Caps::slots`].
    Slots,
    /// [`crate::Caps::sources`].
    Sources,
    /// [`crate::Caps::pending_launches`].
    PendingLaunches,
}

impl fmt::Display for Cap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Cap::Lanes => "lanes",
            Cap::Regions => "regions",
            Cap::Clips => "clips",
            Cap::Notes => "notes",
            Cap::Points => "automation points",
            Cap::Scenes => "scenes",
            Cap::Slots => "scene slots",
            Cap::Sources => "audio sources",
            Cap::PendingLaunches => "pending launches",
        })
    }
}

/// A timeline that cannot be installed. The installed timeline is left unchanged.
///
/// "Region" in these variants means a region or a clip; both share the [`RegionId`] space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineError {
    /// The timeline holds more of something than the sequencer was created for.
    OverCap {
        /// Which capacity.
        cap: Cap,
        /// The capacity.
        max: usize,
        /// How many the timeline holds.
        got: usize,
    },
    /// A position, length or offset is beyond [`crate::MAX_TICKS`].
    TooLarge {
        /// The offending region.
        region: RegionId,
    },
    /// A region's or clip's length is zero or negative.
    NonPositiveLength {
        /// The offending region.
        region: RegionId,
    },
    /// A region starts before tick 0.
    NegativeStart {
        /// The offending region.
        region: RegionId,
    },
    /// A note or automation source has a content length of zero or less.
    NonPositiveContentLength {
        /// The offending region.
        region: RegionId,
    },
    /// The window's offset lies outside the source.
    OffsetOutsideSource {
        /// The offending region.
        region: RegionId,
    },
    /// The loop does not lie inside the source.
    LoopOutsideSource {
        /// The offending region.
        region: RegionId,
    },
    /// The loop's end is not after its start.
    EmptyLoop {
        /// The offending region.
        region: RegionId,
    },
    /// The window's offset is at or after the loop's end.
    OffsetPastLoopEnd {
        /// The offending region.
        region: RegionId,
    },
    /// Two regions of a lane overlap. Abutting regions are fine.
    OverlappingRegions {
        /// The lane.
        lane: LaneId,
        /// The earlier region.
        first: RegionId,
        /// The region that starts before `first` ends.
        second: RegionId,
    },
    /// A region's content does not match its lane's kind.
    KindMismatch {
        /// The lane.
        lane: LaneId,
        /// The offending region.
        region: RegionId,
    },
    /// Two lanes share an id.
    DuplicateLane(LaneId),
    /// Two regions or clips share an id.
    DuplicateRegion(RegionId),
    /// Two notes of one region share an id.
    DuplicateNote {
        /// The region.
        region: RegionId,
        /// The repeated id.
        note: NoteId,
    },
    /// Two automation lanes drive the same parameter.
    DuplicateParam(ParamId),
    /// Two scenes share an id.
    DuplicateScene(SceneId),
    /// Two sources share an id.
    DuplicateSource(AudioId),
    /// A scene lists a lane twice.
    DuplicateSlot {
        /// The scene.
        scene: SceneId,
        /// The repeated lane.
        lane: LaneId,
    },
    /// An audio region refers to a sound not listed in [`crate::Timeline::sources`].
    UnknownAudio {
        /// The region.
        region: RegionId,
        /// The missing sound.
        audio: AudioId,
    },
    /// A scene refers to a lane that does not exist.
    UnknownLane {
        /// The scene.
        scene: SceneId,
        /// The missing lane.
        lane: LaneId,
    },
    /// A scene launches a clip that is not a clip of the lane it names.
    UnknownClip {
        /// The scene.
        scene: SceneId,
        /// The missing clip.
        clip: RegionId,
    },
    /// A note's key is above 127.
    KeyOutOfRange {
        /// The region.
        region: RegionId,
        /// The note.
        note: NoteId,
    },
    /// A note's length is zero or negative.
    NonPositiveNoteLength {
        /// The region.
        region: RegionId,
        /// The note.
        note: NoteId,
    },
    /// A note starts outside `[0, len)` of its content.
    NoteOutsideContent {
        /// The region.
        region: RegionId,
        /// The note.
        note: NoteId,
    },
    /// An automation source has no points.
    NoPoints {
        /// The region.
        region: RegionId,
    },
    /// Automation points are not in strictly increasing order.
    PointsUnsorted {
        /// The region.
        region: RegionId,
        /// The index of the first point out of order.
        index: usize,
    },
    /// An automation point lies outside `[0, len]` of its content.
    PointOutsideContent {
        /// The region.
        region: RegionId,
        /// The index of the point.
        index: usize,
    },
    /// An automation value is NaN or infinite.
    NonFiniteValue {
        /// The region.
        region: RegionId,
        /// The index of the point.
        index: usize,
    },
    /// An automation lane's default value is NaN or infinite.
    NonFiniteDefault(LaneId),
    /// An exponential segment starts or ends at zero, or changes sign.
    ExponentialThroughZero {
        /// The region.
        region: RegionId,
        /// The index of the point that starts the segment.
        index: usize,
    },
    /// A sound's native sample rate is zero.
    ZeroSampleRate(AudioId),
}

impl fmt::Display for TimelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use TimelineError as E;
        match self {
            E::OverCap { cap, max, got } => {
                write!(f, "timeline holds {got} {cap}, more than the {max} allowed")
            }
            E::TooLarge { region } => write!(f, "{region:?}: a position or length is too large"),
            E::NonPositiveLength { region } => write!(f, "{region:?}: length must be positive"),
            E::NegativeStart { region } => write!(f, "{region:?}: starts before tick 0"),
            E::NonPositiveContentLength { region } => {
                write!(f, "{region:?}: content length must be positive")
            }
            E::OffsetOutsideSource { region } => {
                write!(f, "{region:?}: offset lies outside the source")
            }
            E::LoopOutsideSource { region } => {
                write!(f, "{region:?}: loop lies outside the source")
            }
            E::EmptyLoop { region } => write!(f, "{region:?}: loop end is not after loop start"),
            E::OffsetPastLoopEnd { region } => {
                write!(f, "{region:?}: offset is at or after the loop end")
            }
            E::OverlappingRegions {
                lane,
                first,
                second,
            } => write!(f, "{lane:?}: {second:?} overlaps {first:?}"),
            E::KindMismatch { lane, region } => {
                write!(f, "{lane:?}: {region:?} does not match the lane's kind")
            }
            E::DuplicateLane(id) => write!(f, "duplicate lane {id:?}"),
            E::DuplicateRegion(id) => write!(f, "duplicate region or clip {id:?}"),
            E::DuplicateNote { region, note } => write!(f, "{region:?}: duplicate note {note:?}"),
            E::DuplicateParam(id) => write!(f, "parameter {id:?} is driven by two lanes"),
            E::DuplicateScene(id) => write!(f, "duplicate scene {id:?}"),
            E::DuplicateSource(id) => write!(f, "duplicate audio source {id:?}"),
            E::DuplicateSlot { scene, lane } => write!(f, "{scene:?} lists {lane:?} twice"),
            E::UnknownAudio { region, audio } => {
                write!(f, "{region:?}: unknown audio source {audio:?}")
            }
            E::UnknownLane { scene, lane } => write!(f, "{scene:?}: unknown lane {lane:?}"),
            E::UnknownClip { scene, clip } => {
                write!(f, "{scene:?}: {clip:?} is not a clip of that lane")
            }
            E::KeyOutOfRange { region, note } => {
                write!(f, "{region:?}: {note:?} has a key above 127")
            }
            E::NonPositiveNoteLength { region, note } => {
                write!(f, "{region:?}: {note:?} has a non-positive length")
            }
            E::NoteOutsideContent { region, note } => {
                write!(f, "{region:?}: {note:?} starts outside the content")
            }
            E::NoPoints { region } => write!(f, "{region:?}: automation has no points"),
            E::PointsUnsorted { region, index } => {
                write!(
                    f,
                    "{region:?}: point {index} is not after the previous point"
                )
            }
            E::PointOutsideContent { region, index } => {
                write!(f, "{region:?}: point {index} lies outside the content")
            }
            E::NonFiniteValue { region, index } => {
                write!(f, "{region:?}: point {index} has a non-finite value")
            }
            E::NonFiniteDefault(lane) => write!(f, "{lane:?}: default value is not finite"),
            E::ExponentialThroughZero { region, index } => write!(
                f,
                "{region:?}: exponential segment from point {index} touches zero or changes sign"
            ),
            E::ZeroSampleRate(id) => write!(f, "audio source {id:?} has a sample rate of zero"),
        }
    }
}

impl Error for TimelineError {}

/// A transport command that cannot be applied. The transport is left unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// A loop range with a negative start, an end beyond [`crate::MAX_TICKS`], or a length
    /// under [`crate::MIN_LOOP_TICKS`].
    BadLoop {
        /// The requested start.
        start: Ticks,
        /// The requested end.
        end: Ticks,
    },
    /// A position that is negative or beyond [`crate::MAX_TICKS`].
    PositionOutOfRange(Ticks),
    /// A new tempo map whose sample rate differs from the sequencer's.
    SampleRateMismatch {
        /// The sequencer's sample rate.
        expected: u32,
        /// The new map's sample rate.
        got: u32,
    },
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::BadLoop { start, end } => {
                write!(f, "loop range {start}..{end} is not valid")
            }
            TransportError::PositionOutOfRange(t) => write!(f, "position {t} is out of range"),
            TransportError::SampleRateMismatch { expected, got } => {
                write!(
                    f,
                    "tempo map runs at {got} Hz, the sequencer at {expected} Hz"
                )
            }
        }
    }
}

impl Error for TransportError {}

/// A launch or stop that cannot be scheduled. Nothing is scheduled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// No scene has this id.
    UnknownScene(SceneId),
    /// No lane has this id.
    UnknownLane(LaneId),
    /// The lane has no clip with this id.
    UnknownClip {
        /// The lane.
        lane: LaneId,
        /// The missing clip.
        clip: RegionId,
    },
    /// A [`crate::Follower`] has no step at this index.
    UnknownStep(usize),
    /// Scheduling would exceed [`crate::Caps::pending_launches`].
    TooManyPending,
    /// No boundary of the grid lies within [`crate::MAX_TICKS`].
    NoBoundary,
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchError::UnknownScene(id) => write!(f, "unknown scene {id:?}"),
            LaunchError::UnknownLane(id) => write!(f, "unknown lane {id:?}"),
            LaunchError::UnknownClip { lane, clip } => write!(f, "{lane:?} has no clip {clip:?}"),
            LaunchError::UnknownStep(i) => write!(f, "the follower has no step {i}"),
            LaunchError::TooManyPending => f.write_str("too many pending launches"),
            LaunchError::NoBoundary => f.write_str("no grid boundary within range"),
        }
    }
}

impl Error for LaunchError {}

/// A compile call that cannot run. Nothing is emitted and the sequencer's state is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileError {
    /// `until` is before the frame compilation has already reached.
    UntilBeforeReached {
        /// The requested end.
        until: Frame,
        /// The frame already reached.
        reached: Frame,
    },
    /// The plan is already full. Clear it first.
    NoRoom,
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompileError::UntilBeforeReached { until, reached } => write!(
                f,
                "cannot compile until frame {until}: already reached frame {reached}"
            ),
            CompileError::NoRoom => f.write_str("the plan is full"),
        }
    }
}

impl Error for CompileError {}

/// A configuration the sequencer cannot be created with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// A capacity that must not be zero is zero. Only [`Cap::Lanes`] must be non-zero.
    ZeroCap(Cap),
    /// A capacity is above [`crate::Caps::MAX`].
    CapTooLarge {
        /// Which capacity.
        cap: Cap,
        /// The largest accepted value.
        max: usize,
    },
    /// The sample rate is zero.
    ZeroSampleRate,
    /// The largest block is zero frames.
    ZeroBlock,
    /// The margin is shorter than one block, so a change could land in a block being
    /// rendered.
    MarginBelowBlock {
        /// The margin, in frames.
        margin: Frame,
        /// The largest block, in frames.
        max_block: u32,
    },
    /// The margin is not shorter than the lookahead.
    MarginNotBelowLookahead {
        /// The margin, in frames.
        margin: Frame,
        /// The lookahead, in frames.
        lookahead: Frame,
    },
    /// The tempo map's sample rate differs from the configuration's.
    SampleRateMismatch {
        /// The configuration's rate.
        config: u32,
        /// The map's rate.
        map: u32,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::ZeroCap(cap) => write!(f, "capacity for {cap} must not be zero"),
            ConfigError::CapTooLarge { cap, max } => {
                write!(f, "capacity for {cap} is above the limit of {max}")
            }
            ConfigError::ZeroSampleRate => f.write_str("sample rate must not be zero"),
            ConfigError::ZeroBlock => f.write_str("largest block must not be zero"),
            ConfigError::MarginBelowBlock { margin, max_block } => write!(
                f,
                "margin of {margin} frames is shorter than a block of {max_block}"
            ),
            ConfigError::MarginNotBelowLookahead { margin, lookahead } => write!(
                f,
                "margin of {margin} frames is not shorter than lookahead of {lookahead}"
            ),
            ConfigError::SampleRateMismatch { config, map } => {
                write!(
                    f,
                    "configured for {config} Hz but the tempo map runs at {map} Hz"
                )
            }
        }
    }
}

impl Error for ConfigError {}

/// Bytes that are not an encoded [`crate::Event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The event-kind byte (offset 12) is unknown.
    BadTag(u8),
    /// A byte inside the event holds a value that its field cannot take.
    Malformed {
        /// The byte's offset.
        at: usize,
        /// Its value.
        value: u8,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::BadTag(t) => write!(f, "unknown event tag {t}"),
            DecodeError::Malformed { at, value } => {
                write!(f, "byte {at} holds {value}, which its field cannot take")
            }
        }
    }
}

impl Error for DecodeError {}
