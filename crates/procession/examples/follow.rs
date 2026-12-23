//! Two scenes that take turns: four bars of a verse, two of a chorus. Prints each start.
use std::sync::Arc;

use procession::{
    Body, Caps, Clip, Config, Follower, Grid, Lane, LaneId, LaneKind, Note, NoteId, PPQ, Plan,
    Play, Quantise, RegionId, Request, Scene, SceneId, Sequencer, Slot, Source, Step, TestMap,
    Then, Timeline, Window,
};

const BAR: i64 = 4 * PPQ;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One lane with two clips, and a scene for each. A clip loops its bar until it is stopped.
    let mut lane = Lane::new(LaneId(1), LaneKind::Notes);
    let mut scenes = Vec::new();
    for (n, key) in [(1, 48), (2, 60)] {
        let source = Source::Notes {
            notes: vec![Note::new(NoteId(1), 0, PPQ, key, 40_000)],
            len: BAR,
            window: Window::looped(0, 0, BAR),
        };
        lane = lane.with_clip(Clip::new(RegionId(n), None, source));
        scenes.push(Scene {
            id: SceneId(n),
            slots: vec![(LaneId(1), Slot::Play(RegionId(n)))],
            quantise: Quantise::Grid(Grid::Bar),
        });
    }
    let timeline = Timeline {
        lanes: vec![lane],
        scenes,
        ..Timeline::default()
    };
    let config = Config::defaults(48_000, 256, Caps::fitting(&timeline));
    let mut seq = Sequencer::new(config, Arc::new(TestMap::new(48_000, 120_000)))?;
    seq.set_timeline(&timeline, 0)?;
    seq.play(0)?;

    let step = |n, bars| Step {
        play: Play::Scene(SceneId(n)),
        length: bars * BAR,
        then: Then::Next,
    };
    let mut follower = Follower::new(vec![step(1, 4), step(2, 2)], 0);
    let request = Request {
        requested: 0,
        earliest: seq.earliest(0),
    };
    follower.start(&mut seq, 0, request)?;

    let mut plan = Plan::with_capacity(256);
    // The control thread, once per block for 16 bars. An audio thread plays the plan.
    for now in (0..16 * 96_000).step_by(256) {
        follower.tick(&mut seq, now)?;
        loop {
            plan.clear();
            let compiled = seq.compile(seq.horizon(now), &mut plan)?;
            for e in plan.events() {
                if let Body::RegionStart { region, .. } = e.body {
                    println!("bar {:>2}: scene {}", e.frame / 96_000 + 1, region.0);
                }
            }
            if compiled.complete {
                break;
            }
        }
    }
    Ok(())
}
