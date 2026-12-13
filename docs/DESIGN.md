# sca: design, measurements, limits

The long version of the [README](../README.md). The container itself is
specified in [FORMAT.md](FORMAT.md).

## Progress

On a terminal, a live line shows what is happening at this moment — the
current phase (reading, compressing, writing, verifying), the file or segment
being worked on, bytes done and percentage:

```text
⠹ compressing  3/17 segments  24.13 MiB / 87.02 MiB (27%)  4.2s
```

It is redrawn in place and never scrolls your output away. A percentage only
appears once there is real progress to report: until the first unit of a
phase finishes, the line shows the size of the work instead of a fake 0%,
and the spinner and clock keep moving while one long segment compresses.
`-q` hides it, `-v` replaces it with per-file lines, and piped output
(scripts, CI) is never animated.

## Names

| command | archive | unpacks to |
|---|---|---|
| `sca photos/` | `photos.sca`, next to `photos/` | `photos/` |
| `sca a.txt` | `a.txt.sca` | `a.txt` |
| `sca *`, `sca a.txt docs/` | `<folder>.sca` in the current folder | `<folder>/a.txt`, `<folder>/docs/` |
| `sca -o my a.txt docs/` | `my.sca` | `my/a.txt`, `my/docs/` |

- `<folder>` is the folder that holds all the inputs, or the current folder
  when they come from different ones.
- `-o` names the archive and `-f` overwrites, as in zstd. `-f` never names a
  file, unlike in tar.
- The archive being replaced is never packed into the new one.
- Inputs are stored by their last name. Two with the same name are refused.
- A shell leaves hidden files out of `*`; `sca .` packs everything. When `*`
  matches one file, `sca` sees that one file and names the archive after it.
- `sca *.sca` unpacks each archive. After `--`, everything is a path.

## Differential mode

```sh
sca --delta old/ new/       # new.sca holds only what changed
sca --delta old/ new.sca    # decode: the reference is required and checked
```

The reference is identified by a content hash. A missing or different
reference is a hard error, never silent corruption.

A chunk that exists whole in the reference is a pointer. A chunk of the same
path that was *edited* is a byte-level diff against the bytes it used to hold:
copy the unchanged runs, store only what changed. So a small edit costs the
bytes it touched, not the chunk it sat in:

```
$ sca --delta old/ new/     # four small edits, one 27 KiB file added
new/ → new.sca   balanced   0.23s   [xz×1]
  13.70 MiB → 1.58 KiB   8895.6×
  ├ delta      99% came from the reference tree (10.25 MiB exact, 3.43 MiB diffed)
  └ compress   27.71 KiB of new bytes → 980 B   29.0×   (zstd-19: 1.46 KiB, 1.53× more)
```

The delta is only kept when it is far smaller than the chunk it replaces, so a
rewritten file is still stored, compressed, like any other new file.

## Speed

Both directions use every core the work allows:

- **Compression** packs independent segments in parallel. The default is one
  worker per core, capped by half of available RAM (a worker on a 16 MiB
  segment needs about 350 MiB; one on a whole 256 MiB run about 2 GiB) and
  overridable with `-j`. Progress per segment is available with `-v`.
- **Decompression** decodes segments in parallel and reads them from the
  archive on demand: the compressed image is never loaded whole, and `-l`
  reads only the manifest. Archives up to 1 GiB decoded (or half of available
  RAM, if smaller) are decoded up front; larger ones are decoded in ≤512 MiB
  batches interleaved with writes.
- **Large inputs** do not need RAM equal to the archive. Compressed segments
  are spooled next to the output and streamed into the file once the manifest
  is known; packing holds one wave of segments (workers × segment), not the
  whole result. Measured on a 1.4 GB incompressible file on a 32-thread host:
  `--time` encode 2.8 s / 1.8 GB RSS, verify 0.44 s / 527 MB, decode 1.2 s /
  528 MB, `-l` 3.5 MB.
- One segment is one engine stream, and engines are single-threaded. Input is
  cut into segments of at most 16 MiB (4 MiB in `--time`), so even one large
  file spreads over the cores. The exception is a run kept whole for its
  far-apart repeats (a source tree, say): that one is a single xz stream.
- Measured on a loaded 32-thread host: 111 MiB of JSON logs in 16 segments
  compressed in 32.5 s with `-j 8`, 38 s with `-j 4`, 58 s with `-j 32`
  (SMT contention); decode of the same archive took 0.13–0.18 s either way.
  `-j` exists precisely because the best number is workload-dependent.

## How it works

Six ideas, each independent:

1. **Chunk for dedupe, segment for compression.**
   Content-defined chunks (~1 MiB) are hashed and stored once: a duplicate
   file costs one pointer, not a second copy. New chunks are grouped into
   segments of at most 16 MiB that follow file boundaries. A file of 1 MiB or
   more shares a segment only with neighbours whose bytes look alike, so one
   segment holds one kind of data and can get the engine that suits it. A run
   (up to 256 MiB) stays in one piece when a fast long-window pass shows that
   far-apart repeats are worth more than the cut, or when it transposes into
   columns as a whole.

2. **Measure, don't guess.**
   Every segment is probed with every candidate (`cm2`, xz-9 plain, with the
   x86 filter, and with `lc=0 lp=2`, brotli-11, zstd-19) and compressed by
   the winner. `--size` runs every candidate for real, on both layouts (cut
   and whole), and keeps the smallest. A segment that zstd-1 cannot shrink by
   1% is stored at once. The mode is recorded, not required.

3. **Delta against a reference.**
   In delta mode a chunk that already exists in the reference is stored as
   `(file, offset, len)`. A chunk of the same path that was edited is stored as
   a copy/insert diff against the reference bytes around where it used to be,
   so an edit costs the bytes it touched. Files rewritten past that point are
   compressed like any other new file.

4. **A native engine for the cases LZ misses.**
   `cm2` mixes eight byte contexts and a match model through two adaptive
   mixer stages, then codes with a 12-bit arithmetic coder. Small segments
   (up to 256 KiB) can start warm: the engine measures cold vs two built-in
   64 KiB prior shards — log-like text, or structured data — and keeps the
   smallest, so a 4 KiB file compresses with the context of a large one. It is
   integer-only, so it decodes bit-identically on every platform. It wins on
   text, logs and sampled data, by 5-35%, but unpacks as slowly as it packs
   (about 1.5 s per MiB). The default therefore gives it segments of 1 MiB
   or less; `--size` uses it up to 16 MiB. v0.9's single-stage `cm` (engine 6) still decodes older archives.

5. **A transpose for structured text.**
   When every line has the same field count, the segment is stored column by
   column: all timestamps together, all levels together. LZ then sees values
   that are alike instead of lines that are alike. It only applies when a
   compression test says it wins, and it reverses exactly.

6. **A self-describing container.**
   `magic | version | mode | zstd(manifest) | blake3 | data`. Engine ids are
   stable bytes, so a file made today decodes forever. See
   [docs/FORMAT.md](FORMAT.md).

```
sca --balanced bigdir/
  chunk  →  dedupe  →  (delta?)  →  group segments  →  probe  →  encode
```

## Results

AMD Ryzen 9 9950X, 32 threads, Linux, release build, `sca` without its
verification pass. Sizes are MiB; `zstd` is `tar | zstd -19 -T0`, `xz` is
`tar | xz -9`. The logs and tables are synthetic, the rest are real files.
`sca --bench <dir>` compares the three modes on your own data.

**Size** (smaller is better):

| input | raw | zstd-19 | xz-9 | `sca` | `sca --size` |
|---|---|---|---|---|---|
| JSON-lines logs, 24 files | 59.5 | 10.21 | 9.97 | **9.85** | **8.06** |
| web access logs, 20 files | 57.2 | 6.67 | 6.59 | **6.58** | **4.36** |
| CSV tables, 6 files | 28.6 | 7.51 | 7.04 | **5.51** | **5.51** |
| books (English, Polish) | 55.6 | 12.29 | **11.89** | 12.25 | **11.15** |
| x86-64 shared libraries | 100.0 | 31.83 | 28.47 | **28.29** | **26.89** |
| Silesia corpus (mixed) | 202.1 | 50.53 | 46.49 | 46.49 | **44.11** |
| Rust source, 14,600 files | 164.9 | 15.37 | 14.49 | **14.42** | **14.42** |
| random bytes (like media) | 64.0 | 64.01 | 64.01 | 64.00 | 64.00 |

**Time**, pack / unpack in seconds:

| input | zstd-19 | xz-9 | `sca` | `sca --size` |
|---|---|---|---|---|
| JSON-lines logs | 15.9 / 0.06 | 32.9 / 0.46 | 36.1 / 0.07 | 52.5 / 24.7 |
| web access logs | 11.9 / 0.03 | 23.6 / 0.30 | 38.9 / 0.08 | 46.1 / 15.5 |
| CSV tables | 21.8 / 0.05 | 25.0 / 0.38 | 19.3 / 0.41 | 21.7 / 0.39 |
| books | 15.0 / 0.04 | 34.8 / 0.44 | 27.6 / 0.08 | 62.1 / 26.4 |
| shared libraries | 13.3 / 0.14 | 49.4 / 1.53 | 20.4 / 0.37 | 81.8 / 1.29 |
| Silesia corpus | 26.9 / 0.20 | 86.6 / 1.93 | 40.7 / 0.33 | 148.9 / 23.5 |
| Rust source | 8.8 / 0.39 | 41.6 / 0.78 | 52.1 / 0.84 | 70.6 / 1.19 |
| random bytes | 10.7 / 0.04 | 29.4 / 0.05 | 0.25 / 0.03 | 0.19 / 0.03 |

**`--time`** against `tar | zstd -3 -T0`, size in MiB and pack seconds:

| input | zstd-3 | `sca --time` |
|---|---|---|
| JSON-lines logs | 13.61 / 0.06 | 13.65 / 0.13 |
| CSV tables | 9.68 / 0.05 | **7.35** / 0.45 |
| books | 16.92 / 0.06 | 16.96 / 0.17 |
| shared libraries | 39.79 / 0.09 | **39.32** / 0.26 |
| Silesia corpus | 63.47 / 0.16 | **63.35** / 0.48 |
| Rust source | 24.34 / 0.15 | **21.76** / 0.42 |

`cm2` (the native engine), measured alone on raw segments:

| corpus | `cm2` | `cm` (v0.9) | zstd-19 | xz-9 |
|---|---|---|---|---|
| 4 KiB log lines | **485 B** | 640 B | 542 B | 652 B |
| 32 KiB log lines | **2.80 KiB** | 3.05 KiB | 3.34 KiB | 3.55 KiB |
| 128 KiB log lines | **9.61 KiB** | 9.96 KiB | 12.96 KiB | 12.91 KiB |
| 512 KiB JSON lines | **41.24 KiB** | 42.15 KiB | 51.75 KiB | 49.70 KiB |
| 5.6 MiB JSON lines | **450 KiB** | 454 KiB | 514 KiB | 516 KiB |
| 12.9 MiB log lines | **876 KiB** | 882 KiB | 1.27 MiB | 1.21 MiB |

**Differential mode**, measured on v0.9.1 (13.7 MB tree: eight JSON logs, two CSVs, two documents;
four small edits — one log line inserted, one CSV cell changed, 20 rows
appended, one paragraph added — plus one 27 KiB file added and one 200 KiB file
deleted):

| | size | wall clock |
|---|---|---|
| `tar \| zstd-19` | 1.35 MiB | 3.8 s |
| `tar \| xz-9` | 1.19 MiB | 4.0 s |
| `sca --balanced` | 1.18 MiB | 6.3 s |
| **`sca --delta old/ new/`** | **1.58 KiB** | 0.26 s |

**What this says honestly:**

- **Never larger than zstd-19.** The default beat it on every input above,
  by 0.3% (books) to 27% (CSV). That is checked per segment, not hoped for:
  see Safety in the README.
- **Against xz-9 the default is a tie or a win, with one exception**: large
  plain text, where it is 3% larger. It packs faster than xz on four of the
  seven compressible inputs (not on logs or a source tree), and unpacks up
  to 6x faster wherever the input was cut into segments, because they
  decode in parallel.
- **`--size` is the smallest of the four on every input**: 5-34% under xz on
  logs, text and binaries. The price is unpacking: where `cm2` wins, an
  archive unpacks in tens of seconds instead of a fraction of one.
- **Packing is not faster than zstd.** `zstd -19 -T0` packs most of these
  inputs sooner than the default, and `zstd -3` is 2-9x quicker than
  `--time`, which reads every file twice (once to dedupe). `--time` is as
  small or smaller.
- **Structured data is where the default wins big**: the column transpose
  puts CSV 22% under xz, still one command.
- **Already-compressed data costs nothing**: it is recognised and stored.
- **Delta is the real win**: four small edits in 13.7 MB cost 1.6 KiB, not
  1.2 MB, because almost nothing has to be compressed.

## Limitations

- Packing holds one wave of segments (workers × up to 256 MiB) plus the
  manifest; the archive itself is spooled. That spool needs temporary disk
  space roughly equal to the output while packing.
- Decoding preloads up to 1 GiB (or half of available RAM, if smaller) of
  decoded segments when the archive fits that budget, or ≤512 MiB (plus one
  segment) in batches when it does not.
- `-j` overrides the RAM-based worker cap; on a small machine, ask for fewer
  workers, not more.
- Segments are capped at 256 MiB. A run kept whole for its far-apart repeats
  is one xz stream on one core.
- On large plain text the default is about 3% larger than `xz -9`: 16 MiB
  segments see less history than xz's 64 MiB window. `--size` wins it back.
- `cm2` packs and unpacks at about 0.7 MiB/s per core. An archive made with
  `--size` can therefore take tens of seconds to unpack; the default avoids
  that by keeping `cm2` to segments of 1 MiB or less. The binary carries its
  two prior shards (~128 KiB).
- `--time` uses zstd-3 and skips the zstd-19 baseline and safety net entirely,
  so it prints no baseline and gives up the ratio guarantee.
- Above 16 MiB per segment the baseline is estimated from a probe and shown
  with `≈`; zstd-19 is only run for real when that estimate says it could beat
  the chosen engine, because measuring it on every 256 MiB segment would slow
  the run for a report.
- No random access and no library API: decode always materializes the whole
  tree.
- Hard links are stored as separate files (deduped). Symlinks are stored as
  links; on Windows creating one needs Developer Mode or administrator
  rights, otherwise it is skipped with a warning.
- File names are stored as UTF-8: a name that is not valid UTF-8 is stored
  with replacement characters. Windows refuses to unpack names containing
  `\` or `:`.
- Unix mode bits are restored on Unix; an archive packed on Windows carries
  none, so its files get the defaults of the system that unpacks them.
- Delta archives are not self-contained: keep the reference.
- Delta matches files by path. A file that was both renamed and edited is
  stored as new chunks; an unchanged rename still dedupes, because that is a
  content match. With a single-file reference there is only one candidate, so
  the names need not match.
- In delta mode the original bytes of diffed chunks stay in memory until the
  run ends, so the reported zstd-19 baseline measures the input rather than the
  delta stream. It is bounded by the bytes that were edited.
- `--budget` is recorded, not enforced.
- A hostile archive can still cost time and disk in proportion to what it
  claims to hold (as with any archive format); memory per segment is bounded
  at 256 MiB and no entry can be written outside the output directory.
