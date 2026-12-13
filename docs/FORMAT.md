# The `.sca` container (version 1)

- A change that an older decoder would misread gets a new version; decoders
  refuse versions and flags they do not know rather than guessing.
- An archive is written under the oldest version that can hold it.
- Every version stays readable.

`num` is an unsigned LEB128 varint (seven bits per byte, lowest first). `step`
is a zigzag `num` added to a predicted value, so what goes as expected costs
one zero byte. `str` is a `num` length and that many bytes. Counts come before
their items, and indexes start at 0.

```
magic     "SCA1"
version   u8 = 1
flags     u8    bit0 unpacks to a directory, bit1 has a base, bit2 list packed
data_len  num   bytes of data
list_len  num   bytes the list takes here
raw_len   num   only with bit2: bytes of the list once unpacked
list            as is, or a zstd frame with bit2
hash      [16]  BLAKE3 prefix of every byte above
data            the segments, back to back
note            how to unpack without sca
```

The note lies past the data, so decoders ignore it. It is either a line of text
that says how many of the last bytes are an `.xz` stream, then that stream (the
[file layout](../src/recipe/layout.txt)), or, when the archive is too small for
that, one line that names the parts.

## List

```
base      only with bit1: str name, then num n and n files of the reference:
            str path, num size, [16] BLAKE3 prefix of the content
entries   num n, then n entries
chunks    num n, then n chunks
segments  num n, then n segments
```

## Entry

```
name      str   path relative to the archive root, parts joined by /
kind      u8    0=file 1=directory 2=symlink
mode      num   unix mode (0 when the packing system has none)
mtime     step  seconds since 1970, from the entry before (at first 0)
hash      [8]   BLAKE3 prefix of the content       (not for directories)
chunks    num n, then n steps: index of each chunk, from the last one + 1
                (at first 0)                       (not for directories)
```

The content is the chunks joined; a symlink's content is its target. Names are
the bytes of the file system that packed them, usually UTF-8. The hash is an
integrity check, not a security boundary: 32 bytes per file would dominate the
list of a tree with thousands of small files.

## Chunk (dedupe unit)

```
len       num   bytes of the file this chunk expands to
kind      u8    0 = in a segment, 1 = in the reference, 2 = delta
segment   step  from the last chunk that had one (at first 0)     (kinds 0, 2)
start     step  from where that chunk ended if the segment is the
                same, else from 0                                 (kinds 0, 2)
ops_len   num   bytes of the delta in the segment                 (kind 2)
ref_len   num   bytes of the reference region                     (kind 2)
file      num   index into the reference files                    (kinds 1, 2)
offset    num   where the bytes or the region start in it         (kinds 1, 2)
```

A chunk is content-defined (~256 KiB..4 MiB, average ~1 MiB) and appears once
in the table no matter how many files use it. A chunk ends at `start + len`, a
delta at `start + ops_len`.

Kind 2 is a copy/insert stream (see `src/delta.rs`) over
`file[offset .. offset + ref_len]`, the region the encoder diffed against. It
must expand to exactly `len` bytes.

## Segment (compression unit)

```
len       num   bytes once decoded (chunks are sliced from this)
packed    num   bytes in the data
engine    u8    0=store 1=zstd 2=xz 3=brotli 4=zpaq
transform u8    0=none 1=field transpose (see src/fields.rs)
stored    num   bytes before undoing the transform     (only with a transform)
```

Segments lie in the data in the order of the list. Every payload is complete in
its own public format:

- `zstd`: a frame. `brotli`: a stream.
- `xz`: an `.xz` stream, which names its own filters (LZMA2, optionally behind
  the x86 BCJ filter, with any `lc/lp/pb`).
- `zpaq`: one block of [ZPAQ](https://mattmahoney.net/dc/zpaq.html) level 1
  with one nameless segment and no checksum. The block starts with the model it
  was coded with, so a decoder needs to know none in advance. sca writes the
  models libzpaq uses for its levels 4 and 5 and reads any model without
  post-processing that stays within 1 GiB.

Engine ids are never reused.

## The reference (delta mode)

The reference is a file or a tree. The archive lists the files it uses, each
with its size and hash, and the decoder checks those and no others: the rest of
the reference may change. When the reference was a single file, its name does
not matter.

## Invariants a decoder enforces

- magic, version and flags are known, and the header hash matches
- the list unpacks to exactly `raw_len` bytes and is read to its last byte
- the segments add up to `data_len`
- every chunk lies inside its segment, or inside its reference file
- every entry's chunks exist
- a delta has a non-empty stream and region
- every engine, transform and kind is known
- every name is a relative path of plain parts joined by `/`: no empty part, no
  `.` or `..`, no NUL (so nothing is written outside the output)
- no entry sits below a symlink entry of the same archive
- no segment and no chunk is longer than 256 MiB (encoders never write more)
- an engine never yields more bytes than the list says
- a zpaq model fits in 1 GiB, and its program ends within 4096 steps per byte
- a transposed blob holds at least 4 bytes per field it declares
- every file's content hash matches after decoding

Any violation is an error, never a partial write.
