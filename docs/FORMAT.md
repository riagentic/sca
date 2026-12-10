# The `.sca` container (version 5)

Little-endian throughout. One version byte; decoders refuse versions they do
not know rather than guessing.

```
offset  field
0       magic    "SCA1"                 4 bytes
4       version  u8 = 5
5       mode     u8  0=time 1=balanced 2=size   (a record, not an input)
6       flags    u8  bit0 root is dir, bit1 has base, bit2 has dict
7       -        u8  reserved, zero
8       avg_chunk u32
12      data_len  u64   bytes of segment data that follow the header
20      mcomp     u32   compressed manifest length
24      mraw      u32   raw manifest length
28      manifest  zstd frame (or raw when mraw == mcomp)
        hash      blake3 of every byte above, 32 bytes
        data      segment blobs, back to back
```

## Manifest

```
base_name   u32 len + utf-8 (empty when there is no base)
base_hash   [32] blake3 of the reference   (only when flags bit1)
dict_len    u32, then dict_len bytes       (0 when there is none)
n_entries   u32, then entries
n_chunks    u32, then chunks
n_segments  u32, then segments
```

## Entry

```
name      u32 len + utf-8          path relative to the archive root
kind      u8   0=file 1=dir 2=symlink
perm      u32  unix mode bits (0 elsewhere)
mtime     i64  seconds since the epoch
size      u64  bytes of the entry's content
hash      [8]  blake3 prefix of the content (files and symlinks)
n_chunks  u32
chunks    u32 * n_chunks           indexes into the chunk table, in file order
```

The per-entry hash is truncated to 8 bytes: it is an integrity check, not a
security boundary, and 32 bytes per file dominated the manifest for trees with
thousands of small files.

## Chunk (dedupe unit)

```
orig_len  u32   bytes of the file this chunk expands to
kind      u8    0 = inside a segment, 1 = inside the reference, 2 = delta
slice_len u32   only kind 2: bytes the delta stream takes in its segment
kind 0:   segment u32, in_seg u32
kind 1:   base_file u32, base_off u64
kind 2:   segment u32, in_seg u32, base_file u32, base_off u64, base_len u32
```

A chunk is content-defined (~256 KiB..4 MiB, average ~1 MiB) and appears once
in the table no matter how many files reference it.

Kind 2 is a byte-level delta: its segment slice holds a copy/insert stream
(see `src/delta.rs`), applied to the reference bytes
`base_file[base_off .. base_off + base_len]`. That region is the one the
encoder diffed against, so decoding touches only it. The stream must expand to
exactly `orig_len` bytes; anything else is an error.

## Segment (compression unit)

```
orig_len  u32  bytes once decoded (chunks are sliced from this)
stored_len u32 bytes handed to the engine (differs only under a transform)
comp_len  u32
engine    u8   0=store 1=lz4 2=zstd 3=xz 4=brotli 5=zstd+dict 6=cm
transform u8   0=none 1=field transpose (see src/fields.rs)
offset    u64  byte offset into the data region
```

`cm` payloads start with one byte holding the log2 of the counter table size
(16..24), so the decoder builds exactly the model the encoder used.

A segment marked `transform = 1` holds the field-transposed form of its chunks.
Decoding decodes `stored_len` bytes, transposes the whole segment back, checks
that it now has `orig_len` bytes, and slices out each chunk.

A segment covers a run of chunks; `orig_len` is their sum. Decoding a chunk
means decoding its segment (cached) and slicing `in_seg..in_seg+slice_len`
(`slice_len` equals `orig_len` except for delta chunks).

## The reference (delta mode)

The reference is a file or a tree. Its identity is a blake3 over, for each
regular file in sorted path order:

```
path bytes | NUL | u64 little-endian size | content
```

Chunk boundaries in the reference are found with the same content-defined
chunker, so the same bytes always yield the same chunk hash. A chunk of the
reference that matches whole is stored as a pointer (kind 1); a chunk of the
same path that was edited is stored as a delta (kind 2) against the reference
bytes around the position it used to occupy. The decoder must
be given the reference; it re-computes the identity and refuses a mismatch.

## Invariants a decoder enforces

- magic and version match
- header blake3 matches
- the manifest decompresses to exactly `mraw` bytes
- every segment fits inside the data region
- every chunk fits inside its segment, or its base is present
- a delta chunk names a base and a non-empty stream and region
- every transform id is known
- a segment without a transform has `stored_len == orig_len`
- every entry's chunk ids exist
- every file's content hash matches after decoding

Any violation is an error, never a partial write.
