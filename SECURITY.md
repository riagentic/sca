# Security policy

## Scope

`sca` processes untrusted input in two ways:

- **Decoding** `.sca` archives that may have been crafted or corrupted.
- **Compressing** files and directories the user points it at.

A malformed or hostile `.sca` must never cause a panic, an out-of-bounds read,
unbounded memory use, or arbitrary write. Decoding must fail with an error,
not undefined behavior.

## Guarantees we hold ourselves to

- Every decode path is written against the format spec in `docs/FORMAT.md`
  and checked with length and bounds validation before use; arithmetic on
  attacker-controlled lengths uses checked operations.
- Unpacking never writes outside the output directory: entry names with
  `..`, absolute paths, or a symlink of the same archive as a parent are
  rejected before anything is created.
- Memory per segment is bounded (256 MiB) whatever the manifest claims, and
  no engine expands past the length the container recorded.
- Golden archives (`tests/golden/`) pin the decode contract per engine and per
  reachable selection, so format regressions fail loudly in CI.
- Fuzzing (cargo-fuzz targets under `fuzz/`) covers the container header,
  segment decoding, the native engines, and delta application.

## Reporting

Please report security issues privately: open a GitHub security advisory for
this repository (Security → Report a vulnerability). Do not file a public
issue with a proof of concept before a fix exists.

We aim to acknowledge reports within a week and to publish a fix or a
decision before disclosing anything publicly.
