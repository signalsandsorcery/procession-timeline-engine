//! Follow rules: what plays after a clip or a scene, and that it starts on the exact tick.
//!
//! At 48 kHz and 120 bpm in 4/4 a bar is 96 000 frames.

use std::sync::Arc;

use procession::{
    Body, Caps, Clip, Config, Event, Follower, Frame, Grid, Lane, LaneId, LaneKind, LaunchError,
    LoopRange, Note, NoteId, PPQ, Plan, Play, Quantise, RegionId, Request, Scene, SceneId,
    Sequencer, Slot, Source, Step, TestMap, Then, Ticks, Timeline, Window,
};

const RATE: u32 = 48_000;
const BLOCK: Frame = 256;
const BAR: Ticks = 4 * PPQ;
const BAR_FRAMES: Frame = 96_000;

/// Two lanes with clips 11, 12, 13 and 21, 22, 23; scene `n` plays the `n`th clip of both.
fn timeline() -> Timeline {
    let lane = |l: u32| {
        let mut lane = Lane::new(LaneId(l), LaneKind::Notes);
        for c in 1..=3 {
            let source = Source::Notes {
                notes: vec![Note::new(NoteId(1), 0, PPQ / 2, 60, 100)],
                len: BAR,
                window: Window::looped(0, 0, BAR),
            };
            lane = lane.with_clip(Clip::new(RegionId(10 * l + c), None, source));
        }
        lane
    };
    let scenes = (1..=3)
        .map(|n| Scene {
            id: SceneId(n),
            slots: vec![
                (LaneId(1), Slot::Play(RegionId(10 + n))),
                (LaneId(2), Slot::Play(RegionId(20 + n))),
            ],
            quantise: Quantise::Grid(Grid::Bar),
        })
        .collect();
    Timeline {
        lanes: vec![lane(1), lane(2)],
        scenes,
        ..Timeline::default()
    }
}

fn scene(n: u32, bars: Ticks, then: Then) -> Step {
    Step {
        play: Play::Scene(SceneId(n)),
        length: bars * BAR,
        then,
    }
}

fn clip(n: u32, length: Ticks, then: Then) -> Step {
    Step {
        play: Play::Clip {
            lane: LaneId(1),
            clip: RegionId(10 + n),
            quantise: Quantise::Grid(Grid::Bar),
        },
        length,
        then,
    }
}

/// A sequencer, a follower and the block loop a host has.
struct Host {
    seq: Sequencer<TestMap>,
    follower: Follower,
    now: Frame,
    events: Vec<Event>,
    /// Blocks between two calls of the control thread.
    every: Frame,
}

impl Host {
    fn new(steps: Vec<Step>) -> Self {
        let tl = timeline();
        let config = Config::defaults(RATE, BLOCK as u32, Caps::fitting(&tl));
        let map = Arc::new(TestMap::new(RATE, 120_000));
        let mut seq = Sequencer::new(config, map).expect("valid configuration");
        seq.set_timeline(&tl, 0).expect("valid timeline");
        seq.play(0).expect("plays");
        Self {
            seq,
            follower: Follower::new(steps, 7),
            now: 0,
            events: Vec::new(),
            every: 1,
        }
    }

    fn request(&self) -> Request {
        Request {
            requested: self.now,
            earliest: self.seq.earliest(self.now),
        }
    }

    fn start(&mut self, step: usize) {
        let r = self.request();
        self.follower
            .start(&mut self.seq, step, r)
            .expect("the step launches");
    }

    fn compile(&mut self) {
        let mut plan = Plan::with_capacity(64);
        let until = self.seq.horizon(self.now).max(self.seq.compiled_until());
        loop {
            plan.clear();
            let c = self.seq.compile(until, &mut plan).expect("compiles");
            self.events.extend_from_slice(plan.events());
            if c.complete {
                return;
            }
        }
    }

    fn run(&mut self, until: Frame) {
        while self.now < until {
            self.follower
                .tick(&mut self.seq, self.now)
                .expect("the follow is scheduled");
            self.compile();
            self.now += self.every * BLOCK;
        }
    }

    /// Where each clip of `lane` started, as frame and clip.
    fn starts(&self, lane: u32) -> Vec<(Frame, u32)> {
        Event::resolve(&self.events)
            .iter()
            .filter_map(|e| match e.body {
                Body::RegionStart {
                    lane: l, region, ..
                } if l == LaneId(lane) => Some((e.frame, region.0)),
                _ => None,
            })
            .collect()
    }
}

/// Bar numbers and clips as starts.
fn at_bars(want: &[(Frame, u32)]) -> Vec<(Frame, u32)> {
    want.iter().map(|(b, c)| (b * BAR_FRAMES, *c)).collect()
}

#[test]
fn scenes_follow_each_other_on_the_exact_frame() {
    let mut h = Host::new(vec![
        scene(1, 2, Then::Next),
        scene(2, 1, Then::Next),
        scene(3, 3, Then::Next),
    ]);
    h.run(1000);
    h.start(0);
    h.run(11 * BAR_FRAMES - BAR_FRAMES / 4);
    let want = [(1, 1), (3, 2), (4, 3), (7, 1), (9, 2), (10, 3)];
    for lane in 1..=2u32 {
        let clips: Vec<_> = want.iter().map(|(b, c)| (*b, 10 * lane + c)).collect();
        assert_eq!(h.starts(lane), at_bars(&clips), "lane {lane}");
    }
}

#[test]
fn a_follow_sounds_exactly_like_the_same_launch_by_hand() {
    let mut h = Host::new(vec![scene(1, 2, Then::Next), scene(2, 2, Then::PlayOn)]);
    h.start(0);
    h.run(6 * BAR_FRAMES);

    let mut by_hand = Host::new(Vec::new());
    for (at, n) in [(0, 1), (2 * BAR_FRAMES + BLOCK, 2)] {
        by_hand.run(at);
        let r = by_hand.request();
        by_hand.seq.launch_scene(SceneId(n), r).expect("launches");
    }
    by_hand.run(6 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11), (3, 12)]));
    assert_eq!(
        Event::resolve(&h.events),
        Event::resolve(&by_hand.events),
        "every note and region, both lanes"
    );
}

#[test]
fn every_rule_picks_its_step() {
    let order = |then, from| {
        let steps = (1..=3).map(|n| clip(n, BAR, then)).collect();
        let mut h = Host::new(steps);
        h.start(from);
        h.run(4 * BAR_FRAMES - BAR_FRAMES / 4);
        h.starts(1).iter().map(|(_, c)| c - 11).collect::<Vec<_>>()
    };
    assert_eq!(order(Then::Next, 1), [1, 2, 0]);
    assert_eq!(order(Then::Previous, 1), [1, 0, 2]);
    assert_eq!(order(Then::First, 1), [1, 0, 0]);
    assert_eq!(order(Then::Last, 1), [1, 2, 2]);
    assert_eq!(order(Then::Again, 1), [1, 1, 1]);
    assert_eq!(order(Then::Step(2), 0), [0, 2, 2]);
    assert_eq!(order(Then::PlayOn, 1), [1]);
}

#[test]
fn stop_silences_the_lane_and_ends_the_follower() {
    let mut h = Host::new(vec![clip(1, 2 * BAR, Then::Stop)]);
    h.start(0);
    h.run(8 * BAR_FRAMES);
    assert_eq!(h.follower.current(), None);
    let stops: Vec<_> = Event::resolve(&h.events)
        .iter()
        .filter(|e| matches!(e.body, Body::RegionStop { .. }))
        .map(|e| e.frame)
        .collect();
    assert_eq!(stops, [3 * BAR_FRAMES]);
}

#[test]
fn any_other_never_repeats_and_reaches_every_step() {
    let steps = |then| (1..=3).map(|n| clip(n, BAR, then)).collect::<Vec<_>>();
    let run = |seed| {
        let mut h = Host::new(Vec::new());
        h.follower = Follower::new(steps(Then::AnyOther), seed);
        h.start(0);
        h.run(40 * BAR_FRAMES - BAR_FRAMES / 4);
        h.starts(1)
    };
    let got = run(0);
    assert_eq!(got.len(), 39);
    assert!(got.windows(2).all(|w| w[0].1 != w[1].1));
    assert!((11..=13).all(|c| got.iter().filter(|s| s.1 == c).count() > 5));
    assert_eq!(got, run(0), "the same seed gives the same order");
    assert_ne!(got, run(1));
}

#[test]
fn a_tempo_change_a_seek_and_the_loop_move_no_follow_in_played_time() {
    // The length is no whole bar, so a grid would show.
    let steps = || {
        vec![
            clip(1, BAR + PPQ, Then::Next),
            clip(2, BAR + PPQ, Then::First),
        ]
    };
    let beat = BAR_FRAMES / 4;

    // Tempo halves at bar 2 (one bar into the first clip): one beat is left, twice as long.
    let mut h = Host::new(steps());
    h.start(0);
    h.run(BAR_FRAMES + beat);
    let slow = TestMap::new(RATE, 120_000).with_tempo(2 * BAR, 60_000);
    h.seq
        .set_time_map(Arc::new(slow), h.seq.earliest(h.now))
        .expect("a valid map");
    h.run(5 * BAR_FRAMES);
    let first = 2 * BAR_FRAMES + 2 * beat;
    assert_eq!(
        h.starts(1),
        [(BAR_FRAMES, 11), (first, 12), (first + 10 * beat, 11)]
    );

    // A seek in the middle of the first clip, off the beat.
    let mut h = Host::new(steps());
    h.start(0);
    h.run(BAR_FRAMES + beat);
    h.seq
        .seek(9 * BAR + 77, h.seq.earliest(h.now))
        .expect("seeks");
    h.run(3 * BAR_FRAMES);
    let new: Vec<_> = h.starts(1).into_iter().filter(|s| s.1 == 12).collect();
    assert_eq!(new.len(), 1);
    assert!(
        new[0].0.abs_diff(2 * BAR_FRAMES + beat) <= 1,
        "{new:?}: a whole tick, rounded to a frame"
    );

    // A transport loop of three beats.
    let mut h = Host::new(steps());
    h.start(0);
    h.run(BAR_FRAMES + beat);
    let looping = Some(LoopRange {
        start: BAR,
        end: BAR + 3 * PPQ,
    });
    h.seq
        .set_loop(looping, h.seq.earliest(h.now))
        .expect("loops");
    h.run(4 * BAR_FRAMES);
    let starts = h.starts(1);
    assert!(starts.contains(&(2 * BAR_FRAMES + beat, 12)), "{starts:?}");
    assert!(
        starts.contains(&(3 * BAR_FRAMES + 2 * beat, 11)),
        "{starts:?}"
    );
}

#[test]
fn a_slow_control_thread_changes_nothing() {
    let run = |every| {
        let mut h = Host::new(vec![scene(1, 1, Then::Next), scene(2, 2, Then::Next)]);
        h.start(0);
        h.every = every;
        h.run(12 * BAR_FRAMES + BAR_FRAMES / 2);
        h.starts(1)
    };
    let starts = run(1);
    assert_eq!(starts.len(), 8);
    assert_eq!(run(3), starts);
    assert_eq!(run(100), starts);
}

#[test]
fn a_late_follow_starts_at_once_and_the_next_is_back_on_the_beat() {
    // The follower is not called for a bar and a beat.
    let late = 2 * BAR_FRAMES + BAR_FRAMES / 4;
    let mut h = Host::new(vec![clip(1, BAR, Then::Next), clip(2, BAR, Then::Next)]);
    h.start(0);
    while h.now < late {
        h.compile();
        h.now += BLOCK;
    }
    h.run(5 * BAR_FRAMES - BAR_FRAMES / 4);
    let starts = h.starts(1);
    assert_eq!(starts[0], (BAR_FRAMES, 11));
    assert_eq!(starts[1].1, 12);
    assert!(starts[1].0 >= late && starts[1].0 < late + 8 * BLOCK);
    assert_eq!(starts[2..], at_bars(&[(3, 11), (4, 12)]));
}

#[test]
fn the_application_has_the_last_word() {
    let steps = || vec![scene(1, 4, Then::Next), scene(2, 4, Then::Next)];
    // Another scene before the follow: it stays, and the follower is done.
    let mut h = Host::new(steps());
    h.start(0);
    h.run(2 * BAR_FRAMES + BLOCK);
    let r = h.request();
    h.seq.launch_scene(SceneId(3), r).expect("launches");
    h.run(12 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11), (3, 13)]));
    assert_eq!(h.follower.current(), None);

    // Asked for before the first scene has even begun, for a later bar.
    let mut h = Host::new(vec![scene(1, 1, Then::Next), scene(2, 4, Then::Next)]);
    h.start(0);
    let r = Request {
        requested: BAR_FRAMES + 10,
        earliest: BAR_FRAMES + 10,
    };
    h.seq.launch_scene(SceneId(3), r).expect("launches");
    h.run(8 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11), (2, 13)]));

    // The transport stops: every clip is over, and no follow comes after the next play.
    let mut h = Host::new(steps());
    h.start(0);
    h.run(2 * BAR_FRAMES);
    h.seq.stop(h.seq.earliest(h.now)).expect("stops");
    h.run(3 * BAR_FRAMES);
    assert_eq!(h.follower.current(), None);
    h.seq.play(h.seq.earliest(h.now)).expect("plays");
    h.run(12 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11)]));
}

#[test]
fn a_stop_and_play_between_two_ticks_ends_it_too() {
    let mut h = Host::new(vec![scene(1, 4, Then::Next), scene(2, 4, Then::Next)]);
    h.start(0);
    while h.now < 2 * BAR_FRAMES {
        h.compile();
        h.now += BLOCK;
    }
    let at = h.seq.earliest(h.now);
    h.seq.stop(at).expect("stops");
    h.seq.play(at + 5000).expect("plays");
    h.run(12 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11)]));
}

#[test]
fn starting_another_step_and_cancelling_withdraw_the_follow() {
    // The two steps use different lanes, so a launch alone would not replace the follow.
    let other = Step {
        play: Play::Clip {
            lane: LaneId(2),
            clip: RegionId(21),
            quantise: Quantise::Grid(Grid::Bar),
        },
        length: 8 * BAR,
        then: Then::PlayOn,
    };
    let steps = vec![
        clip(1, 4 * BAR, Then::Next),
        other,
        clip(3, BAR, Then::PlayOn),
    ];
    let mut h = Host::new(steps.clone());
    h.start(0);
    h.run(2 * BAR_FRAMES + BLOCK);
    assert_eq!(h.follower.current(), Some(1), "the follow is scheduled");
    h.start(2);
    h.run(10 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11), (3, 13)]));
    assert_eq!(h.starts(2), []);

    // Cancelled when its first event has been compiled already.
    let mut h = Host::new(steps);
    h.start(0);
    h.run(5 * BAR_FRAMES - 3 * BLOCK);
    assert!(h.seq.compiled_until() > 5 * BAR_FRAMES);
    assert_eq!(h.starts(2), at_bars(&[(5, 21)]));
    h.follower.cancel(&mut h.seq, h.now);
    h.run(10 * BAR_FRAMES);
    assert_eq!(h.starts(1), at_bars(&[(1, 11)]));
    assert_eq!(h.starts(2), []);
}

#[test]
fn a_launch_while_stopped_waits_and_then_follows() {
    let mut h = Host::new(vec![scene(1, 1, Then::Next), scene(2, 1, Then::PlayOn)]);
    h.seq.stop(1000).expect("stops");
    h.start(0);
    h.run(BAR_FRAMES);
    assert_eq!(h.follower.current(), Some(0));
    h.seq.seek(0, h.seq.earliest(h.now)).expect("seeks");
    let at = h.seq.play(h.seq.earliest(h.now)).expect("plays").effective;
    h.run(4 * BAR_FRAMES);
    assert_eq!(h.starts(1), [(at, 11), (at + BAR_FRAMES, 12)]);
}

#[test]
fn errors_end_the_follower_and_leave_the_music() {
    let mut h = Host::new(vec![clip(1, BAR, Then::Step(9)), clip(9, BAR, Then::Next)]);
    let r = h.request();
    let e = h.follower.start(&mut h.seq, 5, r);
    assert_eq!(e, Err(LaunchError::UnknownStep(5)));
    let e = h.follower.start(&mut h.seq, 1, r);
    assert!(matches!(e, Err(LaunchError::UnknownClip { .. })));
    assert_eq!(h.follower.current(), None);
    h.start(0);
    let mut errors = Vec::new();
    while h.now < 4 * BAR_FRAMES {
        errors.extend(h.follower.tick(&mut h.seq, h.now).err());
        h.compile();
        h.now += BLOCK;
    }
    assert_eq!(errors, [LaunchError::UnknownStep(9)]);
    assert_eq!(h.starts(1), at_bars(&[(1, 11)]));
}

#[test]
fn launches_that_have_passed_take_no_room() {
    // `Caps::fitting` has room for two launches of every lane.
    let mut h = Host::new(Vec::new());
    for n in 0..6u32 {
        let r = h.request();
        h.seq
            .launch_scene(SceneId(1 + n % 3), r)
            .expect("only launches still to come count");
        h.run(Frame::from(n + 1) * BAR_FRAMES);
    }
    assert_eq!(h.starts(1).len(), 6);
}

#[test]
fn a_start_is_remembered_through_other_commands() {
    let mut h = Host::new(vec![scene(1, 2, Then::Next), scene(2, 2, Then::PlayOn)]);
    h.start(0);
    // For a bar and a half the follower is not called, but the loop is changed all the time.
    while h.now < 2 * BAR_FRAMES + BAR_FRAMES / 2 {
        let at = h.seq.earliest(h.now);
        h.seq.set_loop(None, at).expect("a valid loop");
        h.compile();
        h.now += BLOCK;
    }
    h.run(4 * BAR_FRAMES);
    assert_eq!(h.starts(1).last(), Some(&(3 * BAR_FRAMES, 12)));
}
