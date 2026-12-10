# The `.sca` container

Little-endian throughout. One version byte; decoders refuse versions they do
not know rather than guessing.

```
offset  field
0       magic    "SCA1"                 4 bytes
4       version  u8 = 1
5       mode     u8  0=time 1=balanced 2=size   (a record, not an input)
6       flags    u8  bit0: root is a directory
7       -        u8  reserved, zero
8       avg_chunk u32
12      data_len  u64   bytes of segment data that follow the header
20      n_entries u32
24      n_chunks  u32
28      n_segments u32
32      entries...
        chunks...
        segments...
        hash      blake3 of every byte above, 32 bytes
        data      segment blobs, back to back
```

## Entry

```
name      u32 len + utf-8 bytes      path relative to the archive root
kind      u8   0=file 1=dir 2=symlink
perm      u32  unix mode bits (0 elsewhere)
mtime     i64  seconds since the epoch
size      u64  bytes of the entry's content
hash      [32] blake3 of the content (files and symlinks)
n_chunks  u32
chunks    u32 * n_chunks             indexes into the chunk table, in file order
```

## Chunk (dedupe unit)

```
orig_len  u32
segment   u32   index into the segment table
in_seg    u32   byte offset inside the decompressed segment
```

A chunk is content-defined (~256 KiB..4 MiB, average ~1 MiB) and appears once
in the table no matter how many files reference it.

## Segment (compression unit)

```
orig_len  u32
comp_len  u32
engine    u8   0=store 1=lz4 2=zstd 3=xz 4=brotli
offset    u64  byte offset into the data region
```

A segment covers a run of chunks; `orig_len` is their sum. Decoding a chunk
means decoding its segment (cached) and slicing `in_seg..in_seg+orig_len`.

## Invariants a decoder enforces

- magic and version match
- header blake3 matches
- every segment fits inside the data region
- every chunk fits inside its segment
- every entry's chunk ids exist
- every file's content hash matches after decoding

Any violation is an error, never a partial write.
