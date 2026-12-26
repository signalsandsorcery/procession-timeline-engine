![Procession](docs/images/timeline-engine.png)

# Procession

**The timeline engine: what plays in each interval, and a conductor for clip and scene launching.**

Procession is the component that decides which regions, notes, automation and launches fall inside each block of
audio. It is part of
[Signals & Sorcery](https://signalsandsorcery.com/), a platform for creating and playing interactive music, and one of the open-source audio
components its apps are built from. It works on its own in your application.

**Status: [Ready to use](https://signalsandsorcery.com/components/#what-the-status-means).** Tested automatically on macOS, Windows and Linux, and at work in our [example apps](https://signalsandsorcery.com/examples/), such as the drum machine
and the piano roll. [`procession`](crates/procession) plays regions, notes, automation, loops, seeks, tempo changes, quantised launches, and
follow rules for what plays after a clip or scene.

**Documentation:** [signalsandsorcery.com/components/procession-timeline-engine](https://signalsandsorcery.com/components/procession-timeline-engine/) · [all components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

[Grimoire](https://github.com/signalsandsorcery/grimoire-daw-engine) is the GitHub entry point for the
ecosystem. [Lab](https://github.com/signalsandsorcery/studio) is the desktop DAW.

## What it does

Between "the project says this clip starts at bar 9" and "the sampler starts this voice at frame 37 of this block"
there is a layer of careful timing work. Procession is that layer.

- **Regions.** Which audio regions overlap a block, and at which sample offset each starts and
  stops.
- **Notes.** Which MIDI notes start and end in a block, at exact offsets, including notes already sounding when
  playback starts or jumps.
- **Automation.** Curve values at block and sub-block resolution, delivered as timed parameter changes.
- **Loops, seeks and tempo changes.** A block that crosses a loop end, a seek or a tempo change is split at the right
  sample, so nothing drifts.
- **The conductor.** Quantised launching of clips and scenes: a launch requested now takes effect on the next bar,
  beat or grid line. Follow rules (from 0.2.0) say what plays after it.

Its input is a **compact playback description**: regions, notes, curves and launch rules. That is much smaller than a
full project, so a simple stem player, a game's music system or a sequencer can use Procession without any session
model at all.

## What exists now

- **Exact timing.** Every event carries its output frame, computed from absolute positions, so nothing drifts. A
  tempo change inside a block moves every later event to the frame.
- **Compiled ahead, played on time.** A control thread compiles events up to a horizon ahead of the audio thread. An
  edit is spliced in about 10 ms ahead, with a generation counter, so a retraction is never ambiguous.
- **Notes, regions and automation.** Notes are cut at region ends and loop wraps and never start part-way through.
  Automation is sent as ramps (step, linear or exponential), only where something changes.
- **Chase.** A seek reports the notes, regions and parameters held at the new position, flagged, and chase always
  equals what playback would have played.
- **Quantised launches** on the next beat, bar or `n` bars, counted from the last meter change.
- **Follow rules (from 0.2.0):** a `Follower` plays a list of clips or scenes. Each has a length and a rule: next, previous, first,
  last, again, any other, a given one, stop, or play on. The next one starts on the exact tick, through tempo changes,
  seeks and loops. `cargo run -p procession --example follow` shows two scenes taking turns.
- **Musical time from [Orrery](https://github.com/signalsandsorcery/orrery-musical-time).** The sequencer reads a `TimeMap`
  trait. It is implemented for `orrery_time::TempoMap`, and by `TestMap` for tests.
- **An optional audio-side `Player`** that takes the events through a byte queue and calls back with each event's
  offset in the block.
- **Fast:** a dense second of 200,000 events compiles in about 13 ms on an Intel Core i7-7700.

### Current scope & limits

- **Fixed capacities:** everything is pre-allocated from `Caps` when a `Sequencer` is created. Use `Caps::fitting_with_headroom` when planning live edits; exceeding a capacity returns `TooMany` and requires creating a new sequencer.
- **Note model:** `Note` currently carries `(id, start, dur, pitch, velocity)` without MIDI channel, CC or MPE fields, and overlapping notes on one lane are trimmed at region and loop boundaries.

## How to use it

You need [Rust](https://rustup.rs) 1.99.1 or later. On Windows, its installer also offers the C++ build tools that it needs. On a new Linux
machine, also install a C linker (`sudo apt install build-essential` on Ubuntu). Then, in your project's folder (`cargo new my-app` makes one):

```sh
cargo add procession orrery-time
```

`orrery-time` makes the tempo map. Both are on crates.io ([procession](https://crates.io/crates/procession), [orrery-time](https://crates.io/crates/orrery-time)). This page describes the main branch: "from 0.2.0" marks what
0.1.0 does not have yet. To follow the main branch, add `--git https://github.com/signalsandsorcery/procession-timeline-engine`
to a `cargo add procession` of its own.

This whole `src/main.rs` plays eight notes over four beats. From a clone, `cargo run -p procession --example basic` runs it:

```rust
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
```

A note's velocity is a whole number up to 65,535. Where a sampler wants 0 to 1, as Cantrips' does, divide by that. Both
crates have a `Note` and a `NoteId`, so give one of them another name: `use cantrips::sampler::Note as Voice;`.

## Design principles

- **Sample-accurate.** Every event carries an offset inside its block. Edge cases (a region starting on the last
  sample, a loop of one block, a tempo change mid-block) are tested.
- **Realtime safety.** The audio side never allocates or locks: the `Player` only reads events it was handed. The
  timeline is compiled on a control thread, into memory allocated once when the sequencer is made.
- **Deterministic.** The same description and the same positions give the same events, live or offline.
- **Small input.** It takes a playback description, not a whole project, so it is useful without anything above it.
- **No global state.** A playback is a value; run as many as you have transports.
- **Headless.** No user interface and no devices.
- **Platforms.** CI is configured to test the pure Rust engine on macOS, Windows and Linux and cross-build
  the library for WebAssembly, Android and iOS.

## How it fits

Procession is in the "musical structure" row of Signals & Sorcery, beside
[Tapestry](https://github.com/signalsandsorcery/tapestry-session-model). It depends on
[Orrery](https://github.com/signalsandsorcery/orrery-musical-time) for tempo maps, and on nothing else. Its events drive the players in
[Leyline](https://github.com/signalsandsorcery/leyline-audio-graph)'s graph and the sources in
[Scriptorium](https://github.com/signalsandsorcery/scriptorium-audio-media). Above it,
[Grimoire](https://github.com/signalsandsorcery/grimoire-daw-engine) builds the playback description from a Tapestry project
and runs one playback per transport. Tapestry and Procession don't depend on each other.

What Procession deliberately doesn't do:

- **No editing.** It plays a description; changing one is Tapestry's job.
- **No audio processing.** It says when; Leyline and Cantrips make the sound.
- **No file reading.** It asks Scriptorium for ranges.
- **No time-stretch algorithm.** It maps clip time to timeline time; a specialist crate does the stretching.

## The Signals & Sorcery components

Signals & Sorcery is a platform for creating and playing interactive music
([signalsandsorcery.com](https://signalsandsorcery.com)). An artist writes a song in the desktop app and exports one
`.sasplay` file, and a listener chooses a path through it in the Minstrel player. The desktop app ships on the web at [Web Lab](https://signalsandsorceryapi.com/lab/) and on desktop as Lab
(Lab is its planned name) and exports linear audio. Interactive export and the player are in development.

The apps are built from the open-source components below. Each one is useful on its own, and together they make a
complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain data
types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role |
|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/signalsandsorcery/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/signalsandsorcery/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/signalsandsorcery/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/signalsandsorcery/aethergate-audio-platform) | Audio devices: CoreAudio, cpal, WASAPI and simulated devices (shared-memory meters planned) |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/signalsandsorcery/leyline-audio-graph) | A realtime audio graph with delay compensation and frame-timed events |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/signalsandsorcery/cantrips-audio-dsp) | Effects, a sampler, time-stretch, meters and a synth kit, on plain audio buffers |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/signalsandsorcery/scriptorium-audio-media) | WAV, AIFF, FLAC and MIDI files, crash-safe recording, streaming from disk and a sample store |
| [Tapestry](https://signalsandsorcery.com/components/tapestry-session-model/) | [tapestry-session-model](https://github.com/signalsandsorcery/tapestry-session-model) | A crash-safe project store (tracks, clips, scenes and undo planned) |
| [Procession](https://signalsandsorcery.com/components/procession-timeline-engine/) | [procession-timeline-engine](https://github.com/signalsandsorcery/procession-timeline-engine) | What plays in each block: regions, notes, automation, launches |
| [Grimoire](https://signalsandsorcery.com/components/grimoire-daw-engine/) | [grimoire-daw-engine](https://github.com/signalsandsorcery/grimoire-daw-engine) | The assembled engine and its headless JSON-RPC protocol |
| [Familiar](https://signalsandsorcery.com/components/familiar-plugin-sdk/) | [familiar-plugin-sdk](https://github.com/signalsandsorcery/familiar-plugin-sdk) | Extension SDK: processors, instruments and panel permission checks (next: a panel API) |
| [Glyphwork](https://signalsandsorcery.com/components/glyphwork-audio-ui/) | [glyphwork-audio-ui](https://github.com/signalsandsorcery/glyphwork-audio-ui) | Audio widgets for web pages: knobs, faders, meters, piano keys, a piano roll, waveforms |

The interactive side has its own repositories.
[Wayfinder](https://github.com/signalsandsorcery/wayfinder-interactive-music) chooses and times the change from one
part of a song to the next, [Minstrel](https://github.com/signalsandsorcery/minstrel-audio-player) is the player,
a developer preview, and the [`.sasplay` contract](https://github.com/signalsandsorcery/runepact-contract) defines the file
between them.

Dependencies point down, never up. A component may depend on components in the rows below it, never on one above
it, and most need far less than everything below them.

```text
Extend and display   Familiar, Glyphwork
The engine           Grimoire
Musical structure    Tapestry, Procession
Signal flow          Leyline
Sound and devices    Cantrips, Scriptorium, Aethergate, Summoner
The floor            Runecraft, Orrery
```

## Licence

MIT. See [LICENSE](LICENSE).
