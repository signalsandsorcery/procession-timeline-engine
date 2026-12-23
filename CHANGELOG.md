# Changelog

Procession is pre-1.0: a minor release may change the public API. Each such change is listed here.

## 0.1.0 (unreleased)

### Added

- `procession`: compiles a timeline and a transport into exactly-timed events for an audio engine. Regions, notes and
  automation ramps; loops, seeks and tempo changes to the frame; chase; quantised launches; splices for edits while
  playing; an optional audio-side `Player`; and `Event::encode` for a byte queue.
- `Follower`: what plays after a clip or a scene, on the exact tick. Adds `LaunchError::UnknownStep`.
- `TimeMap`, implemented for `orrery_time::TempoMap` (Orrery 0.5) and by `TestMap`.
