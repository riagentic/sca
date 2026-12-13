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

The archive lists the reference files it uses, with their hashes. A missing or
changed one is a hard error, never silent corruption; the rest of the reference
does not matter.

A chunk that exists whole in the reference is a pointer. A chunk of the same
path that was *edited* is a byte-level diff against the bytes it used to hold:
copy the unchanged runs, store only what changed. So a small edit costs the
bytes it touched, not the chunk it sat in:

```
$ sca --delta old/ new/
new/ → new.sca   balanced   240ms   [zpaq×1]
  9.74 MiB → 4.46 KiB   2238.1×
  ├ delta      99% came from the reference tree (5.21 MiB exact, 4.52 MiB diffed)
  ├ needs      3 files of old/ to unpack, unchanged: keep it
  ├ compress   16.21 KiB of new bytes → 3.28 KiB   4.9×   (zstd-19: 3.81 KiB, 1.16× more)
  └ metadata   1.18 KiB
```

The delta is only kept when it is far smaller than the chunk it replaces, so a
rewritten file is still stored, compressed, like any other new file.

## Speed

Both directions use every core the work allows:

- **Compression** packs independent segments in parallel. The default is one
  worker per core, capped by half of available RAM (a worker on a 16 MiB
  segment needs about 460 MiB; one on a whole 256 MiB run about 2 GiB) and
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

Seven ideas, each independent:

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
   Every segment is probed with every candidate (zpaq, xz-9 plain, with the
   x86 filter, and with `lc=0 lp=2`, brotli-11, zstd-19) and compressed by
   the winner. `--size` runs every candidate for real, on both layouts (cut
   and whole), and keeps the smallest. A segment that zstd-1 cannot shrink by
   3% is stored at once.

3. **Delta against a reference.**
   In delta mode a chunk that already exists in the reference is stored as
   `(file, offset, len)`. A chunk of the same path that was edited is stored as
   a copy/insert diff against the reference bytes around where it used to be,
   so an edit costs the bytes it touched. Files rewritten past that point are
   compressed like any other new file.

4. **A context-mixing engine for the cases LZ misses.**
   [ZPAQ](https://mattmahoney.net/dc/zpaq.html), by Matt Mahoney, predicts each
   bit from many contexts at once. sca has its own encoder and decoder for the
   format, with the models of libzpaq's levels 4 and 5, integer-only and bounds
   checked. It unpacks as slowly as it packs: about 0.7 s per MiB at level 4,
   2 s at level 5. The default therefore gives it segments of at most 2 MiB
   (level 5: 1 MiB), and only when it wins by 2%; `--size` uses it up to 16 MiB.

5. **A transpose for structured text.**
   When every line has the same field count, the segment is stored column by
   column: all timestamps together, all levels together. LZ then sees values
   that are alike instead of lines that are alike. It only applies when a
   compression test says it wins, and it reverses exactly.

6. **A self-describing container.**
   `magic | version | list | blake3 | data | note`. Engine ids are stable
   bytes, so a file made today decodes forever. See
   [docs/FORMAT.md](FORMAT.md).

7. **An archive that outlives sca.**
   Every archive ends with a note on how to unpack it with public tools, in
   text that `tail` and `xz` can read. zstd, xz, brotli and ZPAQ are documented
   everywhere; the file layout (0.9 KB packed) only here. It is written while
   the archive stays within zstd-19, when it is under 0.1% of the archive, and
   in every delta; otherwise one line of about 60 bytes names the parts. CI
   unpacks fresh archives with `scripts/unpack-by-recipe.py`, which follows the
   note and shares no code with sca, and with the original libzpaq.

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
| JSON-lines logs | 59.5 | 7.43 | 6.87 | **5.70** | **5.70** |
| web access logs | 57.2 | 5.72 | 5.69 | **5.67** | **3.08** |
| CSV tables | 28.6 | 5.34 | 4.49 | **2.98** | **2.97** |
| books (plain text) | 55.6 | 12.29 | **11.89** | 12.25 | **8.83** |
| x86-64 libraries | 100.1 | 29.59 | 26.48 | **26.18** | **23.24** |
| Silesia corpus (mixed) | 202.1 | 50.53 | 46.50 | **46.49** | **38.53** |
| Rust source, 7,500 files | 150.1 | 9.83 | 9.34 | **9.24** | **7.38** |
| random bytes (like media) | 64.0 | 64.00 | 64.00 | 64.00 | 64.00 |

**Time**, pack / unpack in seconds:

| input | zstd-19 | xz-9 | `sca` | `sca --size` |
|---|---|---|---|---|
| JSON-lines logs | 22.7 / 0.06 | 47.2 / 0.39 | 26.7 / 0.12 | 36.8 / 0.10 |
| web access logs | 22.4 / 0.04 | 41.8 / 0.44 | 22.5 / 0.12 | 56.7 / 41.7 |
| CSV tables | 31.3 / 0.09 | 28.7 / 0.24 | 16.0 / 0.20 | 15.8 / 0.17 |
| books | 12.1 / 0.04 | 34.0 / 0.48 | 25.5 / 0.07 | 51.4 / 32.9 |
| x86-64 libraries | 12.6 / 0.15 | 54.9 / 1.17 | 17.5 / 2.25 | 125.3 / 62.9 |
| Silesia corpus | 22.8 / 0.20 | 83.0 / 1.77 | 32.5 / 0.25 | 132.8 / 47.9 |
| Rust source | 12.9 / 0.39 | 45.8 / 0.61 | 34.7 / 0.57 | 64.7 / 34.6 |
| random bytes | 9.5 / 0.03 | 26.7 / 0.04 | 0.2 / 0.03 | 0.2 / 0.03 |

The machine was busy with other work, so read the times as rough.

**`--time`** against `tar | zstd -3 -T0`, size in MiB and pack seconds:

| input | zstd-3 | `sca --time` |
|---|---|---|
| JSON-lines logs | 10.65 / 0.05 | **9.11** / 0.2 |
| CSV tables | 7.84 / 0.04 | **4.63** / 0.4 |
| books | 16.92 / 0.06 | 16.96 / 0.1 |
| Silesia corpus | 63.47 / 0.16 | **63.35** / 0.3 |

**Differential mode** on a 9.7 MiB tree of two JSON logs and a CSV table: a line
appended to one, a line replaced in another, one 16 KiB source file added.

| | size |
|---|---|
| `tar \| zstd-19` | 1.60 MiB |
| `tar \| xz-9` | 1.40 MiB |
| **`sca --delta old/ new/`** | **4.46 KiB** |

**What this says honestly:**

- **Never larger than zstd-19.** The default beat it on every compressible input
  above, by 0.3% (books) to 44% (CSV). That is checked per segment, not hoped
  for. The header, file list and note come on top: 100 bytes to about 1 KB for
  one file, so a file that is tiny or does not compress can end up larger than a
  bare `.zst`.
- **Against xz-9 the default is a tie or a win, with one exception**: large
  plain text, where it is 3% larger.
- **`--size` is the smallest on every compressible input**: 12-46% under xz. The
  price is unpacking: where zpaq wins, an archive unpacks in up to a minute
  instead of a second.
- **Packing is not faster than zstd.** `zstd -19 -T0` packs most of these inputs
  sooner than the default, and `zstd -3` is quicker than `--time`, which reads
  every file twice (once to dedupe).
- **Structured data is where the default wins big**: the column transpose puts
  CSV 34% under xz, still one command.
- **Already-compressed data costs nothing**: it is recognised and stored.
- **Delta is the real win**: small edits in 9.7 MiB cost 4.5 KiB, not 1.4 MiB,
  because almost nothing has to be compressed.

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
- zpaq packs and unpacks at about 0.5 MiB/s per core. An archive made with
  `--size` can therefore take tens of seconds to unpack; the default avoids
  that by keeping zpaq to segments of 2 MiB or less. A worker that unpacks a
  16 MiB segment needs about 200 MiB.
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
- File names are kept byte for byte. One that is not UTF-8 can be unpacked on
  Linux only; Windows also refuses names containing `\` or `:`.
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
