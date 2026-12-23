//! Compiles a timeline and a transport into exactly-timed events.
//!
//! `procession` is the timing layer of an audio engine. The application builds a
//! [`Timeline`]: lanes of regions holding audio, notes or automation, plus scenes of
//! launchable clips. It also drives a transport. A [`Sequencer`] runs on a control thread
//! ahead of the audio thread and compiles that into [`Event`]s, each stamped with the exact
//! output frame at which it takes effect. The crate does no audio processing and owns no
//! device; its events feed the application's audio graph.
//!
//! # Flow
//!
//! 1. Create a [`Sequencer`] from a [`Config`] (with its [`Caps`]) and a tempo map
//!    implementing [`TimeMap`]. Everything the crate will ever need is allocated here.
//! 2. Install a timeline and drive the transport with [`Sequencer::set_timeline`],
//!    [`Sequencer::play`], [`Sequencer::seek`], [`Sequencer::set_loop`] and the launch
//!    methods. Each call is stamped with the frame from which it may take effect,
//!    normally [`Sequencer::earliest`] of the audio thread's current frame.
//! 3. Every 25 ms or so, call [`Sequencer::compile`] up to
//!    [`Sequencer::horizon`] and send the [`Plan`]'s events to the audio thread through
//!    the application's own queue.
//! 4. On the audio thread, push them into a [`Player`] and call [`Player::render`]
//!    once per block, or apply them directly.
//!
//! # Time
//!
//! - Timeline positions are integer [`Ticks`] at [`PPQ`] ticks per quarter note.
//! - Output time is a monotonic [`Frame`] counter.
//! - The tempo map gives the frame of every tick ([`TimeMap::frame_at`]): the first frame at
//!   or after the tick's exact time, so an event never sounds early.
//! - While the transport runs from tick `T₀` at frame `O₀`, tick `t` sounds at
//!   `O₀ + frame_at(t) − frame_at(T₀)`. This is pure integer arithmetic from absolute
//!   positions, so nothing drifts. A tempo change inside a block moves every later event,
//!   to the frame.
//! - Musical time comes from the [`TimeMap`] trait. It is implemented for
//!   `orrery_time::TempoMap`, the map an application uses, and by [`TestMap`], a small
//!   implementation with constant tempo, tempo changes and meter changes for tests and
//!   examples. The two give the same frames for the same map.
//!
//! # Order within a frame
//!
//! Events are delivered in frame order. Within one frame:
//!
//! 1. The *boundary burst* comes first, if a change or a loop jump happens at that frame.
//!    It contains, in order: a [`Body::Splice`] (only when events are retracted), a
//!    transport mark, note offs, region stops, region starts, parameter values and chased
//!    note ons.
//! 2. Timeline events follow, ordered by tick, then by kind (note off, region stop, loop
//!    wrap, region start, parameter, note on), then by lane, then by note.
//!
//! So within one frame, things end before things begin.
//!
//! # Changes, splices and stable identity
//!
//! **Effective frame.**
//! - Every change takes effect at a frame: the stamped frame, moved up to the next whole
//!   tick while the transport runs.
//! - A change stamped earlier than a stamp already given is moved forward to it.
//!
//! **Retraction.**
//! - If the change's frame has already been compiled, the next [`Sequencer::compile`]
//!   emits a [`Body::Splice`] at that frame, then the corrected events.
//! - A consumer discards queued events at or after the splice frame that carry an older
//!   [`Event::generation`]. [`Player`] does this, and also handles a splice that arrives
//!   after its frame has played. It counts these in [`PlayerStats::late_splices`].
//!
//! **Seamless edits need stable identity.**
//! - Keep [`RegionId`]s stable across edits, and bump [`Region::version`] when a region's
//!   content changes.
//! - A region whose id, version and source position are unchanged at the edit keeps
//!   sounding untouched.
//! - Any other sounding region is stopped and restarted at the edit.
//! - An application that regenerates ids on every edit restarts every sounding region on
//!   every edit.
//!
//! # Determinism
//!
//! For the same timeline, tempo map, commands and stamped frames, the *resolved* stream is
//! identical whatever the compile spans, plan capacities and render blocks. The resolved
//! stream is the events left after applying splices, without the `generation` stamp and
//! without the `Splice` markers themselves.
//!
//! - The crate reads no clock and no random source.
//! - All positions are integers.
//! - Floating-point values use only correctly rounded basic operations, including the
//!   crate's own `exp2` and `log2`.
//!
//! # Chase and notes
//!
//! - **Notes are never started part-way through.** A note sounds only if its start is
//!   played.
//! - **Truncation.** A note is ended at the earliest of:
//!   - its own end;
//!   - its region's end;
//!   - the end of the loop pass it started in;
//!   - a transport discontinuity.
//! - **Chase reports held notes.** A seek, a start, a loop jump or an edit still reports
//!   notes held across the position, as note ons flagged `chased`.
//! - **Chased notes are not sounded by default.** The application decides; a graph that
//!   ignores them must ignore offs for notes it does not hold, and [`Player`] does this.
//! - **[`Sequencer::chase`]** reports the state at any timeline position. It always equals
//!   what playing from the beginning would have left sounding.
//!
//! # Launches
//!
//! - **Boundary.** A launch or stop takes effect at the first boundary of its grid strictly
//!   after the request whose frame is not before the request's `earliest`. A closer
//!   boundary is skipped to the next one.
//! - **[`Grid::Bars`]** counts bars from the last meter change.
//! - **While stopped.** A launch requested while the transport is stopped does not start
//!   it. The launch waits and takes effect at the first boundary at or after the position
//!   where the transport is next started.
//! - **[`Follower`]** plays what comes after: each clip or scene has a length and a rule, such
//!   as the next one, any other or stop. A follow lands on the exact tick where that length
//!   has been played.
//!
//! # Limits of this version
//!
//! - Audio is unwarped: a sound plays at its own rate, and a tempo change alters how much
//!   of it is heard, not how fast it plays.
//! - Positions are never negative.
//! - There is no per-note expression. [`Body`] and the other event enums are
//!   `#[non_exhaustive]` so that it can be added.
//!
//! # Platforms and threads
//!
//! **General.**
//! - The crate uses only `std`, contains no `unsafe` code and needs no CPU feature.
//! - It runs on macOS, Windows, Linux, wasm32, Android and iOS.
//! - [`Sequencer::compile`], [`Sequencer::chase`] and every [`Player`] method never
//!   allocate.
//!
//! **Web.**
//! - Main-thread timers are throttled in background tabs, so run the sequencer in a
//!   dedicated Worker, or drive it on demand from the AudioWorklet by messages.
//! - Without cross-origin isolation, events cross by `postMessage`. [`Event::encode`]
//!   gives each a fixed 40-byte form for that purpose.
//!
//! **Mobile.** Backgrounded apps raise the same concern; keep the sequencer on a thread the
//! system keeps running with the audio.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod error;
mod event;
mod flat;
mod follow;
mod geometry;
mod lanegen;
mod math;
mod model;
mod orrery;
mod player;
mod schedule;
mod sequencer;
mod snapshot;
mod testmap;
mod time;
mod transport;

pub use config::{Caps, Config};
pub use error::{
    Cap, CompileError, ConfigError, DecodeError, LaunchError, TimelineError, TransportError,
};
pub use event::{Body, Cause, Compiled, Event, Plan, Ramp, SourceFrame, SourcePos, TransportMark};
pub use follow::{Follower, Play, Step, Then};
pub use model::{
    AudioId, AudioSource, Clip, Curve, Generation, Lane, LaneId, LaneKind, LoopRange, Note, NoteId,
    ParamId, Point, Region, RegionId, Scene, SceneId, Slot, Source, Timeline, Window,
};
pub use player::{Full, Player, PlayerCaps, PlayerStats};
pub use sequencer::{
    ChangeReport, LaunchAction, Launched, PendingLaunch, Request, Scheduled, Sequencer,
};
pub use snapshot::{Chase, ChasedNote, ChasedParam, ChasedRegion};
pub use testmap::TestMap;
pub use time::{Frame, Grid, MAX_TICKS, MIN_LOOP_TICKS, PPQ, Quantise, Ticks, TimeMap};
