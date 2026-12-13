# sca: smart compact archive

**One command. Never larger than zstd-19.**

![sca packs a folder, lists the archive, and unpacks it](docs/demo.gif)

No format to choose, no level to tune. `sca` tries every built-in engine on
each part of your data and keeps the smallest result. Unpacking never needs a
flag.

## Install

Linux, macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/riagentic/sca/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/riagentic/sca/main/install.ps1 | iex
```

One 3.5 MiB file, checked against its checksum, put on your PATH; no admin
rights. Or take it from the [releases page](https://github.com/riagentic/sca/releases),
or build it: `cargo install --locked --git https://github.com/riagentic/sca sca`.

## Use

```
sca photos/                 pack    -> photos.sca
sca *                       pack this folder's files -> <folder>.sca
sca -o my.sca a.txt docs/   pack several, pick the name
sca photos.sca              unpack  -> photos/
sca -l photos.sca           list the contents
sca -t photos.sca           verify without writing
sca --time photos/          pack fast
sca --size photos/          pack smallest, time does not matter
sca --delta old/ new/       store only what differs from old/
```

## Results

Sizes in MiB, smaller is better.

| input | raw | zstd-19 | xz-9 | `sca` | `sca --size` |
|---|---|---|---|---|---|
| JSON-lines logs | 59.5 | 10.21 | 9.97 | **9.85** | **8.06** |
| web access logs | 57.2 | 6.67 | 6.59 | **6.58** | **4.36** |
| CSV tables | 28.6 | 7.51 | 7.04 | **5.51** | **5.51** |
| books (plain text) | 55.6 | 12.29 | **11.89** | 12.25 | **11.15** |
| x86-64 libraries | 100.0 | 31.83 | 28.47 | **28.29** | **26.89** |
| Silesia corpus (mixed) | 202.1 | 50.53 | 46.49 | 46.49 | **44.11** |
| Rust source, 14,600 files | 164.9 | 15.37 | 14.49 | **14.42** | **14.42** |

The zstd-19 bound is checked on every segment while packing. It covers the
data; names, dates and checksums add about 200 bytes for one file, which shows
only on files that are tiny or do not compress. `zstd` packs sooner; `sca` trades pack time for
size.

## Safe

- Nothing is deleted or overwritten unless you ask (`--rm`, `-f`).
- Every archive is unpacked and checked before it is kept.
- A hostile archive cannot write outside the output folder.
- Old archives stay readable: tested on every change.
- No lock-in: your data is packed only in public formats (zstd, xz, brotli,
  ZPAQ), and every archive ends with a note on how to unpack it without `sca`.
- `--delta` archives need the files they were compared with; keep them.

## More

- `sca --help`: every option
- [docs/DESIGN.md](docs/DESIGN.md): how it works, timings, limits
- [docs/FORMAT.md](docs/FORMAT.md): the file format
- [SECURITY.md](SECURITY.md) · [CHANGELOG.md](CHANGELOG.md)
