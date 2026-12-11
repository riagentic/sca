# Changelog

All notable changes to this project. Versions before 0.8.0 were never tagged;
their entries summarize what each version introduced.

## [Unreleased]

- Publish as the `sca-compress` package on crates.io; the binary stays `sca`
  (the crates.io name `sca` belongs to an unrelated project).
- Golden files pin every engine's payload (`tests/golden/engines/`) and every
  reachable archive selection (store, cm2, transpose, delta), so the decode
  contract is checked against committed bytes, not regenerated output.
- Lib/bin split: the decode paths live in the `sca-compress` library and are
  reached by three cargo-fuzz targets (container header, engine payload,
  delta apply) under `fuzz/`.
- CI: fmt, clippy, tests, MSRV 1.99, fuzz smoke, and a release-build smoke.

## [0.10.0] - 2026-12-11

- New engine `cm2`: two stage-1 mixers with per-mixer local training, a
  stage-2 mixer, and verification; decode-only replacement for `cm` is gone —
  `cm2` is what the policy picks.
- Built-in prior: two 64 KiB synthetic shards; cm2 self-measures them per
  segment and records the choice in the payload.
- `cm` (engine 6) stays decodable; new archives use `cm2` (engine 7).
- Count eight context models, not seven.

## [0.9.1] - 2026-12-10

- Keep the progress line honest during long phases: report actual phase
  progress instead of an estimated total.

## [0.9.0] - 2026-12-09

- Live progress line while packing and unpacking.

## [0.8.0] - 2026-12-08

- Pack and unpack without holding the archive in memory (streaming).
- Deterministic fuzzing of delta encode/apply roundtrips.
- Do not probe every engine on incompressible large segments.
- Open the reference tree once; share file handles while decoding deltas.

## [0.7.0]

- Store a small edit as a delta instead of re-storing the whole chunk.

## [0.6.0]

- Compress and decompress on every core, with progress and `-j`.
- Decode a single-file archive back to a file.

## [0.5.0]

- Show where every run's bytes went (the receipt).
- Never lose to zstd-19: the safety net compares against zstd-19 and falls
  back when a native engine underperforms.

## [0.4.0]

- Transpose structured text (CSV-like) into columns before compression.

## [0.3.0]

- `sca-cm`, the native context-mixing engine.

## [0.2.0]

- Delta mode against a reference tree; the manifest is compressed.

## [0.1.0]

- First release: container format, content-defined dedupe, per-segment policy.
