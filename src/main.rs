//! `sca` — one command, best result.
//!
//! ```text
//! sca abc/            -> abc.sca        (smart default)
//! sca --time abc      -> abc.sca        (speed priority)
//! sca --size abc      -> abc.sca        (ratio priority)
//! sca abc.sca         -> abc/           (decompress, no flags)
//! ```

use sca_compress::human;
use sca_compress::{archive, container, policy, progress};

use anyhow::{Context, Result, bail};
use policy::Mode;
use progress::Progress;
use std::path::{Path, PathBuf};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
struct Opts {
    mode: Mode,
    force: bool,
    rm: bool,
    verify: bool,
    test: bool,
    list: bool,
    quiet: bool,
    verbose: bool,
    jobs: Option<usize>,
    budget: Option<String>,
    delta: Option<PathBuf>,
    raw: bool,
    path: Option<PathBuf>,
    bench: Vec<PathBuf>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            mode: Mode::Balanced,
            force: false,
            rm: false,
            verify: true,
            test: false,
            list: false,
            quiet: false,
            verbose: false,
            jobs: None,
            budget: None,
            delta: None,
            raw: false,
            path: None,
            bench: Vec::new(),
        }
    }
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<i32> {
    // Paths need not be UTF-8; options always are.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut o = Opts::default();
    let mut i = 0;
    let mut bench = false;

    while i < args.len() {
        let a = args[i].to_str().unwrap_or("");
        match a {
            "-h" | "--help" => {
                print_help();
                return Ok(0);
            }
            "-V" | "--version" => {
                println!("sca {VERSION}");
                return Ok(0);
            }
            "--time" | "--fast" => o.mode = Mode::Time,
            "--balanced" => o.mode = Mode::Balanced,
            "--size" | "--max" => o.mode = Mode::Size,
            "--delta" | "--ref" => {
                i += 1;
                let v = args
                    .get(i)
                    .context("--delta needs a reference path (file or directory)")?;
                o.delta = Some(PathBuf::from(v));
            }
            "--budget" => {
                i += 1;
                let v = args.get(i).context("--budget needs a value (e.g. 30s)")?;
                o.budget = Some(v.to_string_lossy().into_owned());
            }
            "--raw" => o.raw = true,
            "-f" | "--force" => o.force = true,
            "--rm" => o.rm = true,
            "--no-verify" => o.verify = false,
            "-t" | "--test" => o.test = true,
            "-l" | "--list" => o.list = true,
            "-q" | "--quiet" => o.quiet = true,
            "-v" | "--verbose" => o.verbose = true,
            "-j" | "--jobs" => {
                i += 1;
                let v = args.get(i).context("--jobs needs a number")?;
                let n = v.to_str().and_then(|v| v.parse().ok());
                o.jobs = Some(n.context("--jobs needs a number")?);
            }
            "bench" if i == 0 => bench = true,
            _ if a.starts_with('-') && a != "-" => bail!("unknown option: {a}"),
            _ => {
                let path = PathBuf::from(&args[i]);
                if bench {
                    o.bench.push(path);
                } else {
                    if o.path.is_some() {
                        bail!("only one path at a time (got {})", path.display());
                    }
                    o.path = Some(path);
                }
            }
        }
        i += 1;
    }

    if bench {
        if o.bench.is_empty() {
            bail!("usage: sca bench <path>...");
        }
        for p in &o.bench {
            bench_one(p, o.mode)?;
        }
        return Ok(0);
    }

    let path = o.path.as_deref().context("usage: sca <path>")?;
    if !path.exists() {
        bail!("{}: no such file or directory", path.display());
    }

    if let Some(b) = &o.budget
        && !o.quiet
    {
        eprintln!("note: --budget {b} is advisory in v0 (recorded, not enforced)");
    }

    if is_sca(path) {
        unpack_path(path, &o)
    } else {
        pack_path(path, &o)
    }
}

/// An archive is a *file* named `*.sca`; a directory with that name is
/// input like any other.
fn is_sca(p: &Path) -> bool {
    p.is_file() && p.extension().is_some_and(|e| e == "sca")
}

fn pack_path(input: &Path, o: &Opts) -> Result<i32> {
    // "." and ".." have no file name: resolve them so the output lands next to
    // the real directory, not on top of ".". Otherwise rebuild the path from
    // its parts, which drops a trailing slash: "abc/" must give "abc.sca",
    // not "abc/.sca" inside the directory being packed.
    let base = if input.file_name().is_none() {
        input.canonicalize().unwrap_or_else(|_| input.to_path_buf())
    } else {
        input.components().collect()
    };
    let mut out = base.as_os_str().to_os_string();
    out.push(".sca");
    let out = PathBuf::from(out);
    if out.exists() && !o.force {
        bail!("{} already exists (use -f to overwrite)", out.display());
    }

    let t0 = Instant::now();
    // The animated line is for interactive use only: `-v` prints its own
    // lines, `-q` and non-terminals stay silent.
    let progress = if o.quiet || o.verbose {
        Progress::off()
    } else {
        Progress::auto()
    };
    let opts = archive::Options {
        mode: o.mode,
        base: o.delta.clone(),
        transform: !o.raw,
        verbose: o.verbose && !o.quiet,
        jobs: o.jobs,
        progress: progress.clone(),
        ..Default::default()
    };
    let tmp = out.with_extension("sca.tmp");
    let (image_len, info) = archive::pack_file(input, &opts, &tmp)?;
    let enc = t0.elapsed();

    // Never let an archive that cannot be decoded replace the output: check
    // the bytes on disk, not the encoder's idea of them. The old output (if
    // any) is still untouched until this passes.
    if o.verify
        && let Err(e) = archive::verify_file(&tmp, o.delta.as_deref(), false, o.jobs, &progress)
    {
        discard(&tmp);
        return Err(e).context("post-write verification failed");
    }
    // A rename replaces a file in one step; only a directory has to go first.
    if o.force && out.is_dir() {
        remove_any(&out)?;
    }
    std::fs::rename(&tmp, &out).with_context(|| format!("rename to {}", out.display()))?;
    progress.finish();

    let ratio = info.raw as f64 / image_len as f64;
    if !o.quiet {
        let engines = info
            .engines
            .iter()
            .map(|(k, v)| format!("{k}×{v}"))
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "{} → {}   {}   {:?}   [{}]{}",
            input.display(),
            out.display(),
            o.mode.label(),
            enc,
            engines,
            if info.dict > 0 {
                format!("   dict {}", human(info.dict as u64))
            } else {
                String::new()
            }
        );
        println!(
            "  {} → {}   {:.1}×",
            human(info.raw),
            human(image_len),
            ratio
        );

        let mut lines: Vec<(String, String)> = Vec::new();
        // Bytes that a delta rebuilt are accounted for by the delta line, so
        // dedupe must not claim them: it explains duplicates only.
        let saved = info
            .raw
            .saturating_sub(info.unique_bytes + info.diffed_bytes);
        if saved > 0 {
            lines.push((
                "dedupe".into(),
                format!(
                    "{} of the input was already there ({} stored once)",
                    pct(saved, info.raw),
                    human(saved)
                ),
            ));
        }
        if info.from_base_bytes > 0 || info.diffed_bytes > 0 {
            let mut how = Vec::new();
            if info.from_base_bytes > 0 {
                how.push(format!("{} exact", human(info.from_base_bytes)));
            }
            if info.diffed_bytes > 0 {
                how.push(format!("{} diffed", human(info.diffed_bytes)));
            }
            let total = info.from_base_bytes + info.diffed_bytes;
            lines.push((
                "delta".into(),
                format!(
                    "{} came from the reference tree ({})",
                    pct(total, info.raw),
                    how.join(", ")
                ),
            ));
        }
        if info.transposed_bytes > 0 {
            let segs = info.transposed_segments;
            lines.push((
                "transpose".into(),
                format!(
                    "{} of the input was stored as columns ({} segment{})",
                    pct(info.transposed_bytes, info.raw),
                    segs,
                    if segs == 1 { "" } else { "s" }
                ),
            ));
        }
        let payload = info.payload.max(1);
        let mut compress = format!(
            "{} of new bytes → {}   {:.1}×",
            human(info.new_bytes),
            human(info.payload),
            info.new_bytes as f64 / payload as f64
        );
        if let Some((base, exact)) = info.baseline {
            let k = base as f64 / payload as f64;
            let size = human(base);
            let cmp = if exact {
                format!("zstd-19: {size}")
            } else {
                format!("zstd-19 ≈ {size}")
            };
            let tail = if k > 1.005 {
                format!("{k:.2}× more")
            } else {
                "a tie".to_string()
            };
            compress.push_str(&format!("   ({cmp}, {tail})"));
        }
        lines.push(("compress".into(), compress));

        for (i, (k, v)) in lines.iter().enumerate() {
            let last = i + 1 == lines.len();
            println!("  {} {:9}  {}", if last { "└" } else { "├" }, k, v);
        }
    }

    if o.rm {
        remove_any(input)?;
    }
    Ok(0)
}

fn unpack_path(input: &Path, o: &Opts) -> Result<i32> {
    let progress = if o.quiet || o.verbose {
        Progress::off()
    } else {
        Progress::auto()
    };

    if o.test {
        let raw = archive::verify_file(
            input,
            o.delta.as_deref(),
            o.verbose && !o.quiet,
            o.jobs,
            &progress,
        )?;
        progress.finish();
        if !o.quiet {
            println!("ok  {}  {} verified", input.display(), human(raw));
        }
        return Ok(0);
    }

    if o.list {
        let m = archive::manifest(input)?;
        let mode = Mode::from_u8(m.mode).map(|m| m.label()).unwrap_or("?");
        println!(
            "{}  mode={} chunks={} segments={}",
            input.display(),
            mode,
            m.chunks.len(),
            m.segments.len()
        );
        for e in &m.entries {
            let kind = match e.kind {
                container::KIND_DIR => "dir ",
                container::KIND_SYMLINK => "link",
                _ => "file",
            };
            println!("  {kind} {:>12}  {}", human(e.size), e.name);
        }
        return Ok(0);
    }

    let name = input
        .file_stem()
        .with_context(|| format!("{} does not end with .sca", input.display()))?;
    let out = input.with_file_name(name);

    if out.exists() && !o.force {
        bail!("{} already exists (use -f to overwrite)", out.display());
    }

    let mut tmp = std::ffi::OsString::from(".");
    tmp.push(name);
    tmp.push(".sca.tmp");
    let tmp = out.with_file_name(tmp);
    discard(&tmp);

    let info = match archive::unpack_file(
        input,
        &tmp,
        o.delta.as_deref(),
        o.verbose && !o.quiet,
        o.jobs,
        &progress,
    ) {
        Ok(info) => info,
        Err(e) => {
            discard(&tmp);
            return Err(e);
        }
    };

    // Check the archive again before it replaces anything: a corrupt or
    // truncated file must not cost the caller their previous output.
    if o.verify
        && let Err(e) = archive::verify_file(input, o.delta.as_deref(), false, o.jobs, &progress)
    {
        discard(&tmp);
        return Err(e).context("post-write verification failed");
    }
    if out.exists() {
        remove_any(&out)?;
    }
    std::fs::rename(&tmp, &out).with_context(|| format!("rename to {}", out.display()))?;
    progress.finish();

    if !o.quiet {
        println!(
            "{} → {}  {}  {:?}",
            input.display(),
            out.display(),
            human(info.raw),
            info.elapsed
        );
    }
    Ok(0)
}

/// Remove a temporary path if it exists, whatever kind it is.
fn discard(p: &Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        let _ = if md.is_dir() {
            std::fs::remove_dir_all(p)
        } else {
            std::fs::remove_file(p)
        };
    }
}

fn remove_any(p: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() {
        std::fs::remove_dir_all(p)?;
    } else {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

fn bench_one(path: &Path, _default: Mode) -> Result<()> {
    let modes = [Mode::Time, Mode::Balanced, Mode::Size];
    println!("{}", path.display());
    println!(
        "  {:<9} {:>12} {:>12} {:>7} {:>9} {:>9}  engines",
        "mode", "raw", "packed", "ratio", "enc", "dec"
    );
    for mode in modes {
        let t0 = Instant::now();
        let (image, info) = archive::pack(
            path,
            &archive::Options {
                mode,
                base: None,
                transform: true,
                verbose: false,
                jobs: None,
                ..Default::default()
            },
        )?;
        let enc = t0.elapsed();
        let t1 = Instant::now();
        let raw = archive::verify(&image, None, false, None, &Progress::off())?;
        let dec = t1.elapsed();
        let engines = info
            .engines
            .iter()
            .map(|(k, v)| format!("{k}×{v}"))
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "  {:<9} {:>12} {:>12} {:>6.2}× {:>9} {:>9}  {}",
            mode.label(),
            human(raw),
            human(image.len() as u64),
            info.raw as f64 / image.len() as f64,
            ms(enc),
            ms(dec),
            engines
        );
    }
    Ok(())
}

fn ms(d: std::time::Duration) -> String {
    if d.as_millis() < 10_000 {
        format!("{}ms", d.as_millis())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// Percent of `part` in `whole`, with one decimal below 10% so a small win
/// does not round away to zero.
fn pct(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0%".into();
    }
    let v = 100.0 * part as f64 / whole as f64;
    if v >= 10.0 {
        // Round down: a receipt must never overstate what was saved.
        format!("{:.0}%", v.floor())
    } else {
        format!("{v:.1}%")
    }
}

fn print_help() {
    println!(
        "sca {VERSION} — smart compression, one command

USAGE
  sca [options] <path>        compress <path> to <path>.sca
  sca <path>.sca              decompress (no flags needed)
  sca bench <path>...         compare modes on real data

MODES (encoder hints; the file records what was done)
  --balanced                  default: measured per-block choice
  --time, --fast              speed priority
  --size, --max               ratio priority

OPTIONS
  --delta <ref>               store only what differs from a reference tree
  --raw                       do not transpose line-oriented files
  --budget <dur>              time budget, e.g. 30s (advisory in v0)
  -j, --jobs <n>              worker threads (default: all cores)
  -v, --verbose               print files and segments as they are processed
  -f, --force                 overwrite an existing output
  --rm                        remove the source after success
  --no-verify                 skip post-write verification
  -t, --test                  verify an archive without writing
  -l, --list                  list archive contents
  -q, --quiet                 errors only
  -h, --help                  this text
  -V, --version               version

On a terminal, a live progress line shows the current phase (reading,
compressing, writing, verifying) with bytes and percentage. -q hides it;
-v prints per-file lines instead. Piped output is never animated."
    );
}
