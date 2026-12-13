# Changelog

All notable changes to this project. Versions before 0.8.0 were never tagged;
their entries summarize what each version introduced.

## [1.0.0] - 2026-12-13

- Install from GitHub: release binaries or `cargo install --git`. It is not on
  crates.io, where the name `sca` belongs to an unrelated project.
- Golden files pin every engine's payload (`tests/golden/engines/`) and every
  reachable archive selection (store, cm2, transpose, delta), so the decode
  contract is checked against committed bytes, not regenerated output.
- Lib/bin split: the decode paths live in a library and are
  reached by three cargo-fuzz targets (container header, engine payload,
  delta apply) under `fuzz/`.
- CI: fmt, clippy, tests and a pack/unpack smoke on Linux, macOS and Windows;
  MSRV 1.99; fuzz smoke. Pushing a version tag builds release binaries for
  Linux (x86_64, aarch64), macOS (x86_64, arm64) and Windows (x86_64).

### Added

- Several inputs in one archive: `sca *` and `sca dir1 dir2 file` write
  `<folder>.sca`. On Windows `sca` expands `*` and `?` itself.
- `-o <name>` names the archive.
- `sca *.sca` unpacks, tests or lists each archive. `--` ends the options.

### Changed

- `sca bench` is now `sca --bench`, so that `sca *` works in a folder that
  holds something called `bench`.
- `-f` no longer deletes a directory that is in the way of the new archive.
- `-t` and `-l` refuse a path that is not an archive instead of packing it.
- Segments follow file boundaries (16 MiB at most) and hold one kind of data;
  every segment is probed with every engine and compressed by the winner on
  all cores. A run stays whole only when far-apart repeats or a whole-run
  column transpose are worth more. Silesia (202 MiB, 32 threads): default
  121 s to 41 s at the same size, unpack 3.1 s to 0.3 s; `--size` 46.5 MiB
  in 504 s to 44.1 MiB in 149 s; `--time` 69.8 MiB in 1.2 s to 63.4 MiB in
  0.5 s.
- New xz candidates: the x86 filter and `lc=0 lp=2`. Both are plain xz
  streams, so the container and older decoders are unchanged.
- The default keeps `cm2` to segments of 1 MiB or less, because it unpacks as
  slowly as it packs; `--size` uses it up to 16 MiB. Archives of large text
  or logs made with the default are therefore larger than in 0.10.0 where
  `cm2` used to win, and unpack much faster.
- `--time` uses zstd-3 (was zstd-1) on 4 MiB segments.
- Data that zstd-1 cannot shrink by 1% is stored without further measuring.
- Reading a tree of many small files no longer allocates megabytes per file
  (`--time` on 14,600 source files: 3.6 s to 0.4 s).

### Security

- Unpacking no longer writes outside the output directory: entry names with
  `..`, absolute names, and entries below a symlink of the same archive are
  rejected. Archives written by `sca` never contain them.
- Restoring a symlink no longer changes the mode and mtime of the file it
  points at.
- Hostile length claims are bounded: segments and chunks above 256 MiB are
  rejected, no engine expands past the recorded length, and `cm`/`cm2` stop
  when the stream ends instead of working for as long as the claim says.

### Fixed

- `sca abc/` wrote `abc/.sca` inside the directory instead of `abc.sca`.
- A directory named `*.sca` was taken for an archive.
- A path argument that is not UTF-8 aborted argument parsing.
- Windows: parallel decoding could read the wrong bytes from the archive;
  an archive packed on Windows unpacked on Unix with mode 000; the progress
  line could print escape codes as text.
- Windows and macOS: the worker count is sized from real memory instead of a
  fixed 4 GiB guess.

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
