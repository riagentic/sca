# sca

**Smart compression: one command, best result.**

```
sca abc/            → abc.sca        # compress, no flags needed
sca abc.sca         → abc/           # decompress, no flags needed
```

`sca` measures the data instead of guessing, dedupes across files, and picks
the best codec per segment. The file records what it did, so **decompression
never needs a flag**: any `sca` decodes any `.sca`.

Status: **v0.1 (alpha)**. The container is versioned; the policy and the native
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

## How it works

Three ideas, each independent:

1. **Chunk for dedupe, segment for compression.**
   Content-defined chunks (~1 MiB) are hashed and stored once. Runs of new
   chunks are grouped into segments (up to 256 MiB) so long-range matches
   survive. A duplicate file costs one pointer, not a second copy.

2. **Measure, don't guess.**
   The policy probes real data with every candidate, keeps the best two, and
   probes each segment against them. `--size` runs every candidate on every
   segment and keeps the smallest. The mode is recorded, not required.

3. **A self-describing container.**
   `magic | version | mode | chunk index | segment table | blake3 | data`.
   Engine ids are stable bytes, so a file made today decodes forever. See
   [docs/FORMAT.md](docs/FORMAT.md).

```
sca --balanced bigdir/
  sniff + chunk  →  dedupe  →  group segments  →  probe  →  encode (parallel)
```

## Results

AMD Ryzen 9 9950X, 32 threads, Linux, release build. Times are
encode seconds; sizes are MiB.

| corpus | `tar\|zstd-19` | `tar\|zstd-3` | `tar\|xz-9` | `sca --balanced` | `sca --size` |
|---|---|---|---|---|---|
| enwik8, 100 MB text | 25.7 / 53 s | 33.8 / 0.4 s | **23.7** / 71 s | 25.2 / 50 s | **23.7** / 229 s |
| Rust source, 158 MB | 15.2 / 32 s | 22.4 / 0.3 s | **8.8** / 26 s | 15.3 / 31 s | 9.2 / 143 s |
| Versioned files, 114 MB¹ | 58.8 / — | 65.2 / — | — | **48.3** | **47.9** |

¹ Three ~40 MB files: one text, one byte-for-byte copy, one 40 MB random filler.

**What this says honestly:**

- On **homogeneous** data (one big text file, one source tree) `sca` **ties**
  the best single tool; it does not beat it. Blocks can't invent information.
- On **versioned/backup** data it wins by **~18% over zstd-19** and **~9% over
  zstd-19 at ~200× the speed** (`--time`), because the copy is stored once
  instead of being re-compressed beyond the codec's window.
- `--size` is a true best-of, so it costs the sum of its candidates. Use
  `--balanced` unless the archive is cold.

## Limitations (v0.1)

- The image is built in memory; very large inputs need RAM.
- Segments are capped at 256 MiB.
- No streaming API yet, no random access.
- Symlinks are Unix-only.
- Engine choice is per segment, not per small block.
- `--budget` is recorded, not enforced.

## Roadmap

- [x] Container, CDC dedupe, per-segment policy, verify, bench
- [ ] `sca-cm`: a native context-mixing engine with a cheap probe mode
- [ ] Sharded prior: compress small files like large ones
- [ ] Asymmetric mode: heavy encoder, distilled decoder
- [ ] Columnar/delta modes for structured and versioned data
- [ ] Streaming pack/unpack

## License

MIT
