//! Follow rules: what plays after a clip or a scene.
//!
//! # Time
//!
//! A step's length is counted in played ticks from the boundary where it started. That is
//! the clock launched clips run on, so a follow lands exactly where the clip has played for
//! that long, whatever tempo changes, seeks and loop jumps came between. It is not
//! quantised again.
//!
//! # One step ahead
//!
//! [`Follower::tick`] schedules the next step as soon as the current one can no longer be
//! changed. So a control thread may be late by almost a whole step before anything is
//! heard. A follow that is late anyway takes effect as soon as it can, and the step after it
//! is counted from where it should have been.

use std::ops::Range;

use crate::error::LaunchError;
use crate::model::{LaneId, RegionId, SceneId};
use crate::sequencer::{Launched, Request, Sequencer};
use crate::time::{Frame, MIN_LOOP_TICKS, Quantise, Ticks, TimeMap};

/// What a [`Step`] plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Play {
    /// A scene.
    Scene(SceneId),
    /// One clip on its lane.
    Clip {
        /// The lane.
        lane: LaneId,
        /// The clip.
        clip: RegionId,
        /// Where it starts when [`Follower::start`] launches it. A follow is not quantised.
        quantise: Quantise,
    },
}

/// What happens when a [`Step`] has played for its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Then {
    /// Nothing: it plays on, and the follower is done.
    PlayOn,
    /// Its lanes stop, and the follower is done.
    Stop,
    /// It starts again.
    Again,
    /// The step after it in the list. After the last comes the first.
    Next,
    /// The step before it in the list. Before the first comes the last.
    Previous,
    /// The first step of the list.
    First,
    /// The last step of the list.
    Last,
    /// Any other step, by chance. With one step in the list, that step again.
    AnyOther,
    /// The step at this index.
    Step(usize),
}

/// A scene or a clip, how long it plays, and what follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Step {
    /// What it plays.
    pub play: Play,
    /// How long it plays, in played ticks. Less than [`MIN_LOOP_TICKS`] counts as that.
    pub length: Ticks,
    /// What follows.
    pub then: Then,
}

/// The step that is on, or waits for its start.
#[derive(Clone, Debug)]
struct Current {
    step: usize,
    /// Its launches in the sequencer.
    launches: Range<u64>,
    /// Where it should have started, if it is a follow.
    due: Option<Ticks>,
}

/// Plays a list of scenes or clips, each followed by what its rule says.
///
/// Start it with [`Follower::start`] and call [`Follower::tick`] from the control thread,
/// where it compiles. Use one follower for a list of scenes, or one for each lane's clips.
///
/// It gives way to the application: a launch or a stop on the same lanes before the next
/// follow replaces that follow, and the follower is done. So does stopping the transport,
/// which returns every clip lane to its arrangement.
#[derive(Clone, Debug)]
pub struct Follower {
    steps: Vec<Step>,
    current: Option<Current>,
    random: u64,
}

impl Follower {
    /// A follower for these steps, with nothing started.
    ///
    /// `seed` picks the sequence of [`Then::AnyOther`]: the same seed gives the same one.
    pub fn new(steps: Vec<Step>, seed: u64) -> Self {
        Self {
            steps,
            current: None,
            random: seed,
        }
    }

    /// The steps.
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// The step launched last, or `None` if the follower is done.
    ///
    /// Near the end of a step this is already the next one, which waits for its frame.
    pub fn current(&self) -> Option<usize> {
        self.current.as_ref().map(|c| c.step)
    }

    /// Launches a step, at its scene's or clip's boundary, and follows on from there.
    ///
    /// A follow of this follower that was scheduled at or after that boundary is withdrawn.
    ///
    /// # Errors
    ///
    /// [`LaunchError::UnknownStep`], or as for [`Sequencer::launch_scene`] and
    /// [`Sequencer::launch_clip`]. Nothing changes.
    pub fn start<M: TimeMap>(
        &mut self,
        seq: &mut Sequencer<M>,
        step: usize,
        request: Request,
    ) -> Result<Launched, LaunchError> {
        let play = self
            .steps
            .get(step)
            .ok_or(LaunchError::UnknownStep(step))?
            .play;
        let (launched, launches) = seq.launch_watched(&play, request)?;
        if let Some(old) = self.current.take() {
            seq.withdraw_after(&old.launches, &launches);
        }
        self.current = Some(Current {
            step,
            launches,
            due: None,
        });
        Ok(launched)
    }

    /// Schedules what follows, when it is time to. Returns what it launched or stopped.
    ///
    /// `now` is the audio thread's current frame. Call it at least once per step, and
    /// before other commands given at the same moment.
    ///
    /// # Errors
    ///
    /// As for [`Sequencer::launch_scene`] and [`Sequencer::launch_clip`], or
    /// [`LaunchError::UnknownStep`]. After [`LaunchError::TooManyPending`] the next call
    /// tries again. After any other error the follower is done and the step plays on.
    pub fn tick<M: TimeMap>(
        &mut self,
        seq: &mut Sequencer<M>,
        now: Frame,
    ) -> Result<Option<Launched>, LaunchError> {
        let Some(current) = self.current.clone() else {
            return Ok(None);
        };
        let earliest = seq.earliest(now);
        let started = match seq.watched(&current.launches, earliest) {
            Watched::Waiting => return Ok(None),
            Watched::Replaced => {
                self.finish(seq, &current);
                return Ok(None);
            }
            Watched::Started(at) => at,
        };
        let step = self.steps[current.step];
        let length = step.length.max(MIN_LOOP_TICKS);
        // A late follow keeps the beat of the one before, unless a whole step was missed.
        let from = match current.due {
            Some(due) if started.saturating_sub(due) < length => due,
            _ => started,
        };
        let due = from.saturating_add(length);
        let random = self.random;
        let next = match self.pick(current.step, step.then) {
            Pick::Nothing => {
                self.finish(seq, &current);
                return Ok(None);
            }
            Pick::Stop => None,
            Pick::Step(i) => Some(i),
        };
        let play = match next {
            None => step.play,
            Some(i) => match self.steps.get(i) {
                Some(s) => s.play,
                None => {
                    self.finish(seq, &current);
                    return Err(LaunchError::UnknownStep(i));
                }
            },
        };
        match seq.follow_at(&play, next.is_none(), due, earliest) {
            Ok((launched, launches)) => {
                self.finish(seq, &current);
                self.current = next.map(|step| Current {
                    step,
                    launches,
                    due: Some(due),
                });
                Ok(Some(launched))
            }
            Err(LaunchError::TooManyPending) => {
                self.random = random;
                Err(LaunchError::TooManyPending)
            }
            Err(e) => {
                self.finish(seq, &current);
                Err(e)
            }
        }
    }

    /// Ends the follower at the audio thread's current frame. A step that waits is withdrawn
    /// if there is still time; what plays goes on playing.
    pub fn cancel<M: TimeMap>(&mut self, seq: &mut Sequencer<M>, now: Frame) {
        if let Some(current) = self.current.take() {
            let earliest = seq.earliest(now);
            seq.withdraw(&current.launches, earliest);
        }
    }

    fn finish<M: TimeMap>(&mut self, seq: &mut Sequencer<M>, current: &Current) {
        seq.unwatch(&current.launches);
        self.current = None;
    }

    fn pick(&mut self, at: usize, then: Then) -> Pick {
        let n = self.steps.len();
        Pick::Step(match then {
            Then::PlayOn => return Pick::Nothing,
            Then::Stop => return Pick::Stop,
            Then::Again => at,
            Then::Next => (at + 1) % n,
            Then::Previous => (at + n - 1) % n,
            Then::First => 0,
            Then::Last => n - 1,
            Then::AnyOther if n < 2 => at,
            Then::AnyOther => (at + 1 + (self.next_random() % (n as u64 - 1)) as usize) % n,
            Then::Step(i) => i,
        })
    }

    /// SplitMix64: any seed will do, zero included.
    fn next_random(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// What a rule chose.
enum Pick {
    Nothing,
    Stop,
    Step(usize),
}

/// What became of the launches a follower waits for.
pub(crate) enum Watched {
    /// They have not taken effect, or could still be changed.
    Waiting,
    /// They took effect at this many played ticks.
    Started(Ticks),
    /// Other launches took their place, the transport stopped, or the clips are gone.
    Replaced,
}
