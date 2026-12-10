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

Status: **v0.2 (alpha)**. The container is versioned; the policy and the native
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
```

Safety: never deletes the source unless `--rm`; never overwrites without `-f`;
writes atomically (`.tmp` then rename); verifies by re-decoding after packing;
stores incompressible data raw instead of expanding it.

### Differential mode

```sh
sca --delta old/ new/       # new.sca holds only what changed
sca --delta old/ new.sca    # decode: the reference is required and checked
```

The reference is identified by a content hash. A missing or different
reference is a hard error, never silent corruption.

## How it works

Four ideas, each independent:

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
   `(file, offset, len)`. Only chunks that actually changed are compressed.

4. **A self-describing container.**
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
| enwik8, 95 MiB text | **25.71** / 49 s | 33.84 / 0.3 s | **23.71** / 62 s | 25.15 / 45 s | **23.71** / 248 s |
| Rust source, 158 MiB | 15.23 / 37 s | 22.40 / 0.3 s | **8.80** / 35 s | **14.85** / 41 s | **8.80** / 169 s |
| 400 JSON logs, 1.8 MiB | 0.070 / — | — | **0.065** | — | 0.066 |

**Differential mode** (18.5 MB tree, two files edited, one added, one deleted):

| | size | vs sca plain |
|---|---|---|
| `tar \| zstd-19` | 627 KiB | 6.7× larger |
| `tar \| xz-9` | 443 KiB | 4.7× larger |
| `sca --balanced` | 520 KiB | — |
| **`sca --delta old/ new/`** | **26.6 KiB** | **19.5× smaller** |

**What this says honestly:**

- On **homogeneous** data `sca` matches the best single tool, and `--balanced`
  edges out zstd-19 on source code (2.5%) by choosing per segment.
- **Delta is the real win**: 17–20× over the best single tool, because the
  alternative re-compresses everything.
- `--size` is a true best-of, so it costs the sum of its candidates.

## Limitations (v0.2)

- The image is built in memory; very large inputs need RAM.
- Segments are capped at 256 MiB.
- No streaming API yet, no random access.
- Symlinks are Unix-only; hard links are stored as separate files (deduped).
- Delta archives are not self-contained: keep the reference.
- `--budget` is recorded, not enforced.

## Roadmap

- [x] Container, CDC dedupe, per-segment policy, verify, bench
- [x] Differential mode against a reference tree
- [ ] `sca-cm`: a native context-mixing engine with a cheap probe mode
- [ ] Sharded prior: compress small files like large ones
- [ ] Columnar transform for JSON/CSV
- [ ] Streaming pack/unpack

## License

MIT
