//! Plays eight notes over four beats and prints each event with its block offset.
use std::sync::Arc;

use orrery_time::{MeterChange, TempoChange, TempoMap};
use procession::{
    Caps, Config, Lane, LaneId, LaneKind, Note, NoteId, PPQ, Plan, Player, PlayerCaps, Region,
    RegionId, Sequencer, Source, Timeline, Window,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let notes = (0..8u32)
        .map(|i| {
            Note::new(
                NoteId(i),
                i64::from(i) * PPQ / 2,
                PPQ / 4,
                60 + i as u8,
                40_000,
            )
        })
        .collect();
    let source = Source::Notes {
        notes,
        len: 4 * PPQ,
        window: Window::at(0),
    };
    let region = Region::new(RegionId(1), 0, 4 * PPQ, source);
    let lane = Lane::new(LaneId(1), LaneKind::Notes).with_region(region);
    let timeline = Timeline {
        lanes: vec![lane],
        ..Timeline::default()
    };
    let config = Config::defaults(48_000, 256, Caps::fitting(&timeline));
    // 120 bpm in 4/4, from `orrery-time`.
    let map = TempoMap::new(
        48_000,
        &[TempoChange::new(0, 120_000)],
        &[MeterChange::new(0, 4, 4)],
    )?;
    let mut seq = Sequencer::new(config, Arc::new(map))?;
    seq.set_timeline(&timeline, 0)?;
    seq.play(0)?;
    let caps = PlayerCaps {
        queued_events: 1024,
        held_notes: 64,
        lanes: 4,
    };
    let mut player = Player::new(caps);
    let mut plan = Plan::with_capacity(256);
    let mut now = 0;
    while now < 2 * 48_000 {
        // Control thread: compile ahead and hand the events over.
        loop {
            plan.clear();
            let compiled = seq.compile(seq.horizon(now), &mut plan)?;
            for e in plan.events() {
                player.push(*e)?;
            }
            if compiled.complete {
                break;
            }
        }
        // Audio thread: one block.
        player.render(now, 256, &mut |offset, e| {
            println!("{:>6} +{offset:<3} {:?}", e.frame, e.body)
        });
        now += 256;
    }
    Ok(())
}
