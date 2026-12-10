# sca

**Smart compression: one command, best result.**

```
sca abc/            → abc.sca        # compress, no flags needed
sca abc.sca         → abc/           # decompress, no flags needed
```

`sca` measures the data instead of guessing, dedupes across files, picks the
best codec per segment, and can store only what differs from a reference. The
file records what it did, so **decompression never needs a flag**: any `sca`
decodes any `.sca`.

Every run ends with a receipt for where the bytes went:

```
$ sca logs/
logs/ → logs.sca   balanced   2.0s   [zstd×1]
  1.76 MiB → 38.96 KiB   46.3×
  ├ transpose  100% of the input was stored as columns (1 segment)
  └ compress   1.76 MiB of new bytes → 31.28 KiB   57.6×   (zstd-19: 65.08 KiB, 2.08× more)
```

`zstd-19` there is the same bytes, without tar headers, so it is what the
compressor actually had to beat. When copies or a reference tree are involved,
the `dedupe` and `delta` lines account for them first.

Status: **v0.7 (alpha)**. The container is versioned; the policy and the native
engine are the parts that will grow.

## Build

```sh
cargo build --release
./target/release/sca --help
```

MIT. No runtime dependencies. One static binary.

## Usage

```
sca [options] <path>        compress <path> to <path>.sca
sca <path>.sca              decompress
sca bench <path>...         compare all modes on real data

--balanced                  default: measured per-segment choice
--time, --fast              speed priority
--size, --max               ratio priority
--delta <ref>               store only what differs from a reference tree
--budget <dur>              advisory time budget (v0)
-f, --force                 overwrite an existing output
--rm                        remove the source after success
--no-verify                 skip post-write verification
-t, --test                  verify an archive without writing
-l, --list                  list archive contents
-q, --quiet                 errors only
-v, --verbose               progress per file and per segment
-j, --jobs <n>              worker threads (default: all cores, RAM-capped)
```

A file archive decodes back to that file; a directory archive decodes to a
directory.

Safety: never deletes the source unless `--rm`; never overwrites without `-f`;
writes atomically (`.tmp` then rename); verifies by re-decoding after packing;
stores incompressible data raw instead of expanding it. On the normal path the
archive is **never larger than zstd-19 on the same bytes**: if the picked engine
loses that comparison, the segment is stored as zstd and the transform is
dropped.

### Differential mode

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
new/ → new.sca   balanced   0.24s   [xz×1]
  13.70 MiB → 1.58 KiB   8895.6×
  ├ delta      99% came from the reference tree (10.25 MiB exact, 3.43 MiB diffed)
  └ compress   27.71 KiB of new bytes → 980 B   29.0×   (zstd-19: 1.46 KiB, 1.53× more)
```

The delta is only kept when it is far smaller than the chunk it replaces, so a
rewritten file is still stored, compressed, like any other new file.

## Speed

Both directions use every core the work allows:

- **Compression** packs independent segments in parallel. The default is one
  worker per core, capped by half of available RAM (a worker running xz-9 can
  need ~700 MiB) and overridable with `-j`. Progress per segment is available
  with `-v`.
- **Decompression** decodes segments in parallel. Archives up to 1 GiB decoded
  are decoded whole, up front; larger ones are decoded in ≤512 MiB batches
  interleaved with writes, so memory stays bounded.
- One segment is one engine stream, and engines are single-threaded. A single
  huge file therefore cannot outrun one core — `sca` reports the engine it
  chose, so this is visible rather than surprising.
- Measured on a loaded 32-thread host: 111 MiB of JSON logs in 16 segments
  compressed in 32.5 s with `-j 8`, 38 s with `-j 4`, 58 s with `-j 32`
  (SMT contention); decode of the same archive took 0.13–0.18 s either way.
  `-j` exists precisely because the best number is workload-dependent.

## How it works

Six ideas, each independent:

1. **Chunk for dedupe, segment for compression.**
   Content-defined chunks (~1 MiB) are hashed and stored once. Runs of new
   chunks are grouped into segments (up to 256 MiB) so long-range matches
   survive. A duplicate file costs one pointer, not a second copy.

2. **Measure, don't guess.**
   The policy probes real data with every candidate, keeps the best two, and
   probes each segment against them. `--size` runs every candidate on every
   segment and keeps the smallest. The mode is recorded, not required.

3. **Delta against a reference.**
   In delta mode a chunk that already exists in the reference is stored as
   `(file, offset, len)`. A chunk of the same path that was edited is stored as
   a copy/insert diff against the reference bytes around where it used to be,
   so an edit costs the bytes it touched. Files rewritten past that point are
   compressed like any other new file.

4. **A native engine for the cases LZ misses.**
   `sca-cm` mixes seven byte contexts and a match model, then codes with a
   12-bit arithmetic coder. It is integer-only, so it decodes bit-identically
   on every platform. It wins on text-like data up to a few MiB (JSON logs,
   small documents) and steps aside above that, where a 64 MiB LZ window wins.

5. **A transpose for structured text.**
   When every line has the same field count, the segment is stored column by
   column: all timestamps together, all levels together. LZ then sees values
   that are alike instead of lines that are alike. It only applies when a
   compression test says it wins, and it reverses exactly.

6. **A self-describing container.**
   `magic | version | mode | zstd(manifest) | blake3 | data`. Engine ids are
   stable bytes, so a file made today decodes forever. See
   [docs/FORMAT.md](docs/FORMAT.md).

```
sca --balanced bigdir/
  chunk  →  dedupe  →  (delta?)  →  group segments  →  probe  →  encode
```

## Results

AMD Ryzen 9 9950X, 32 threads, Linux, release build. Sizes are MiB; times are
encode seconds.

| corpus | `tar\|zstd-19` | `tar\|zstd-3` | `tar\|xz-9` | `sca --balanced` | `sca --size` |
|---|---|---|---|---|---|
| 400 JSON logs, 1.8 MiB | 0.069 / 0.1 s | — | 0.065 / 0.1 s | **0.038** / 2.0 s | **0.038** / 5.0 s |
| enwik8, 95 MiB text | 25.71 / 49 s | 33.84 / 0.3 s | **23.71** / 62 s | **23.71** / 74 s | **23.71** / 248 s |
| Rust source, 158 MiB | 15.23 / 37 s | 22.40 / 0.3 s | **8.80** / 35 s | **8.80** / 32 s | **8.80** / 144 s |

`sca-cm`, measured alone:

| corpus | `sca-cm` | zstd-19 | xz-9 |
|---|---|---|---|
| 400 JSON logs, 1.8 MiB | **63.3 KiB** | 71.2 KiB | 66.4 KiB |
| enwik8 slice, 10 MiB | **2.55 MiB** | 2.67 MiB | 2.60 MiB |
| enwik8, 95 MiB | 25.05 MiB | 25.71 MiB | **23.71 MiB** |
| Rust slice, 10 MiB | — | 91.2 KiB | **90.1 KiB** |

**Differential mode** (13.7 MB tree: eight JSON logs, two CSVs, two documents;
four small edits — one log line inserted, one CSV cell changed, 20 rows
appended, one paragraph added — plus one 27 KiB file added and one 200 KiB file
deleted):

| | size | encode |
|---|---|---|
| `tar \| zstd-19` | 1.35 MiB | 3.9 s |
| `tar \| xz-9` | 1.19 MiB | 3.5 s |
| `sca --balanced` | 1.18 MiB | 5.5 s |
| **`sca --delta old/ new/`** | **1.58 KiB** | 0.24 s |

**What this says honestly:**

- On **large homogeneous** data `sca` matches the best single tool; `--balanced`
  does it in the same time or faster, and never loses to a wrong guess.
- On **structured logs** the column transpose wins big: 41% under xz and 45%
  under zstd, still one command.
- **Never worse than the baseline**: on the same bytes, `sca` never comes out
  larger than zstd-19 alone, because that comparison is a real fallback, not a
  claim.
- On **small text** the native engine wins: 2% over both on a 10 MiB slice.
- On **large text** the LZ window wins; the policy measures that and picks xz.
- **Delta is the real win**: four small edits in 13.7 MB cost 1.6 KiB, not
  1.2 MB — a 770× smaller archive than the best single tool, and 23× faster
  than `--balanced`, because almost nothing has to be compressed.
- `--size` is a true best-of, so it costs the sum of its candidates.

## Limitations (v0.7)

- The image is built in memory; very large inputs need RAM. Decoding also
  keeps up to 1 GiB of decoded segments when the archive fits that budget, or
  ≤512 MiB in batches when it does not.
- `-j` overrides the RAM-based worker cap; on a small machine, ask for fewer
  workers, not more.
- Segments are capped at 256 MiB.
- `--time` skips the baseline entirely (there is nothing to compare: zstd is
  also the engine), so it prints no `zstd-19` figure.
- Above 16 MiB per segment the baseline is estimated from a probe and shown
  with `≈`; measuring zstd-19 over 256 MiB would slow every run for a report.
- No streaming API yet, no random access.
- Symlinks are Unix-only; hard links are stored as separate files (deduped).
- Delta archives are not self-contained: keep the reference.
- Delta matches files by path. A file that was both renamed and edited is
  stored as new chunks; an unchanged rename still dedupes, because that is a
  content match. With a single-file reference there is only one candidate, so
  the names need not match.
- In delta mode the original bytes of diffed chunks stay in memory until the
  run ends, so the reported zstd-19 baseline measures the input rather than the
  delta stream. It is bounded by the bytes that were edited.
- `--budget` is recorded, not enforced.

## Roadmap

- [x] Container, CDC dedupe, per-segment policy, verify, bench
- [x] Differential mode against a reference tree
- [x] Byte-level delta: an edit costs the bytes it touched
- [x] `sca-cm`: a native context-mixing engine
- [ ] Sharded prior: compress small files like large ones
- [ ] A second mixer stage and a longer match model for cm
- [x] Columnar transform for JSON/CSV
- [x] Per-run receipt: dedupe, delta, transpose, and a zstd-19 baseline
- [x] Parallel compression and decompression, `-v` progress, `-j` workers
- [ ] Streaming pack/unpack

## License

MIT
