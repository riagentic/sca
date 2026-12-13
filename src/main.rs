//! `sca` — one command, best result.
//!
//! ```text
//! sca abc/            -> abc.sca        (smart default)
//! sca --time abc      -> abc.sca        (speed priority)
//! sca --size abc      -> abc.sca        (ratio priority)
//! sca *              -> <folder>.sca   (several inputs, one archive)
//! sca abc.sca         -> abc/           (decompress, no flags)
//! ```

use sca::human;
use sca::{archive, container, policy, progress};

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
    paths: Vec<PathBuf>,
    /// Archive name given with `-o`.
    out: Option<PathBuf>,
    bench: bool,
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
            paths: Vec::new(),
            out: None,
            bench: false,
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
    let mut options = true;

    while i < args.len() {
        let a = args[i].to_str().unwrap_or("");
        match a {
            _ if !options => o.paths.extend(expand(&args[i])),
            "--" => options = false,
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
            "-o" | "--output" => {
                i += 1;
                let v = args.get(i).context("-o needs a name for the archive")?;
                o.out = Some(with_sca_ext(Path::new(v)));
            }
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
            "--bench" => o.bench = true,
            _ if a.starts_with('-') && a != "-" => bail!("unknown option: {a}"),
            _ => o.paths.extend(expand(&args[i])),
        }
        i += 1;
    }
    if o.paths.is_empty() {
        bail!("usage: sca <path>...   (sca --help for more)");
    }

    if o.bench {
        for p in &o.paths {
            bench_one(p)?;
        }
        return Ok(0);
    }

    let archives = o.paths.iter().all(|p| is_sca(p));
    if let Some(p) = o.paths.iter().find(|p| p.symlink_metadata().is_err()) {
        // `-f name.sca` names the archive in tar; here that is `-o`.
        let hint = if o.force && has_sca_ext(p) && o.paths.len() > 1 {
            " (to name the new archive, use -o)"
        } else {
            ""
        };
        bail!("{}: no such file or directory{hint}", p.display());
    }

    if let Some(b) = &o.budget
        && !o.quiet
    {
        eprintln!("note: --budget {b} is advisory in v0 (recorded, not enforced)");
    }

    if o.test || o.list {
        if let Some(p) = o.paths.iter().find(|p| !is_sca(p)) {
            bail!("{} is not a .sca archive", p.display());
        }
    } else if !archives || o.out.is_some() {
        return pack_paths(&o);
    }
    if let [path] = &o.paths[..] {
        return unpack_path(path, &o);
    }
    // One bad archive does not stop the others.
    let mut code = 0;
    for path in &o.paths {
        if let Err(e) = unpack_path(path, &o) {
            eprintln!("{}: {e:#}", path.display());
            code = 1;
        }
    }
    Ok(code)
}

fn has_sca_ext(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "sca")
}

/// The path without a trailing slash, ending in `.sca`.
fn with_sca_ext(p: &Path) -> PathBuf {
    let p: PathBuf = p.components().collect();
    if has_sca_ext(&p) { p } else { add_sca(p) }
}

fn add_sca(p: PathBuf) -> PathBuf {
    let mut s = p.into_os_string();
    s.push(".sca");
    s.into()
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Where an archive goes when no name is given. One input: next to it, under
/// its name. Several: in the current folder, named after the folder that holds
/// them all, or after the current folder when they come from different ones.
fn default_name(paths: &[PathBuf]) -> Result<PathBuf> {
    if let [path] = paths {
        // "." and ".." have no file name: resolve them so the output lands
        // next to the real directory, not on top of ".". Otherwise rebuild the
        // path from its parts, which drops a trailing slash: "abc/" must give
        // "abc.sca", not "abc/.sca" inside the directory being packed.
        return Ok(add_sca(if path.file_name().is_none() {
            path.canonicalize().unwrap_or_else(|_| path.clone())
        } else {
            path.components().collect()
        }));
    }
    let folder = |p: &PathBuf| match p.parent() {
        Some(d) if d.as_os_str().is_empty() => Path::new(".").canonicalize().ok(),
        Some(d) if p.file_name().is_some() => d.canonicalize().ok(),
        _ => p.canonicalize().ok()?.parent().map(Path::to_path_buf),
    };
    let first = folder(&paths[0]);
    let shared = first.filter(|f| paths.iter().all(|p| folder(p).as_ref() == Some(f)));
    let dir = match shared {
        Some(d) => d,
        None => Path::new(".").canonicalize()?,
    };
    let name = dir
        .file_name()
        .context("this folder has no name; name the archive with -o")?;
    Ok(add_sca(name.into()))
}

/// Shells on Windows hand `*` and `?` to the program; everywhere else the
/// shell has expanded them already. Only the last part of a path may hold
/// them, and as in a Unix shell they skip names that start with a dot.
fn expand(arg: &std::ffi::OsStr) -> Vec<PathBuf> {
    let path = PathBuf::from(arg);
    let pattern = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !cfg!(windows) || !pattern.contains(['*', '?']) {
        return vec![path];
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let from = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let pattern = pattern.to_lowercase();
    let mut found: Vec<PathBuf> = std::fs::read_dir(from)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            (pattern.starts_with('.') || !name.starts_with('.')) && matches(&pattern, &name)
        })
        .map(|e| dir.join(e.file_name()))
        .collect();
    found.sort();
    // No match: keep the pattern, so the error names it.
    if found.is_empty() { vec![path] } else { found }
}

/// Shell wildcards: `*` is any run of characters, `?` is one.
fn matches(pattern: &str, name: &str) -> bool {
    let mut chars = pattern.chars();
    match chars.next() {
        None => name.is_empty(),
        Some('*') => {
            let rest = chars.as_str().trim_start_matches('*');
            rest.is_empty() || name.char_indices().any(|(i, _)| matches(rest, &name[i..]))
        }
        Some(c) => {
            let mut left = name.chars();
            left.next().is_some_and(|n| c == '?' || c == n)
                && matches(chars.as_str(), left.as_str())
        }
    }
}

/// An archive is a *file* named `*.sca`; a directory with that name is
/// input like any other.
fn is_sca(p: &Path) -> bool {
    p.is_file() && has_sca_ext(p)
}

fn pack_paths(o: &Opts) -> Result<i32> {
    let out = match &o.out {
        Some(p) => p.clone(),
        None => default_name(&o.paths)?,
    };
    // Replacing a directory is never what -f means here.
    if out.is_dir() {
        bail!("{} is a directory", out.display());
    }
    if out.exists() && !o.force {
        bail!("{} already exists (use -f to overwrite)", out.display());
    }
    // `sca *` run again finds its own last archive among the inputs.
    let inputs: Vec<PathBuf> = o
        .paths
        .iter()
        .filter(|p| p.is_symlink() || !same_file(p, &out))
        .cloned()
        .collect();
    if inputs.is_empty() {
        bail!("{} is the only input and the output", out.display());
    }
    if o.rm {
        let home = match out.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        }
        .canonicalize()?;
        let holds =
            |p: &&PathBuf| !p.is_symlink() && p.canonicalize().is_ok_and(|p| home.starts_with(p));
        if let Some(p) = inputs.iter().find(holds) {
            bail!(
                "--rm would delete {}, which is inside {}",
                out.display(),
                p.display()
            );
        }
    }
    // An archive named after its only input unpacks to that input. Under any
    // other name it unpacks to a folder that holds the inputs by name.
    let input = match &inputs[..] {
        [one] if o.out.is_none() && o.paths.len() == 1 => archive::Input::One(one),
        [one] if out.file_stem() == Some(archive::entry_name(one)?.to_path()?.as_os_str()) => {
            archive::Input::One(one)
        }
        many => archive::Input::Named(many),
    };
    let label = match &inputs[..] {
        [one] => one.display().to_string(),
        many => format!("{} items", many.len()),
    };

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
        replaces: Some(out.clone()),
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
            "{label} → {}   {}   {}   [{}]",
            out.display(),
            o.mode.label(),
            ms(enc),
            engines,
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
        if let Some(reference) = &o.delta
            && info.base_files > 0
        {
            let what = match info.base_files {
                _ if reference.is_file() => String::new(),
                1 => "1 file of ".into(),
                n => format!("{n} files of "),
            };
            lines.push((
                "needs".into(),
                format!(
                    "{what}{} to unpack, unchanged: keep it",
                    reference.display()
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
        lines.push(("metadata".into(), human(image_len - info.payload)));

        for (i, (k, v)) in lines.iter().enumerate() {
            let last = i + 1 == lines.len();
            println!("  {} {:9}  {}", if last { "└" } else { "├" }, k, v);
        }
    }

    if o.rm {
        for p in &inputs {
            remove_any(p)?;
        }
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
        println!(
            "{}  format={} chunks={} segments={}",
            input.display(),
            container::VERSION,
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
            "{} → {}  {}  {}",
            input.display(),
            out.display(),
            human(info.raw),
            ms(info.elapsed)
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

fn bench_one(path: &Path) -> Result<()> {
    let modes = [Mode::Time, Mode::Balanced, Mode::Size];
    println!("{}", path.display());
    println!(
        "  {:<9} {:>12} {:>12} {:>7} {:>9} {:>9}  engines",
        "mode", "raw", "packed", "ratio", "enc", "dec"
    );
    for mode in modes {
        let t0 = Instant::now();
        let (image, info) = archive::pack(
            archive::Input::One(path),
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

/// A duration for humans: "97ms", "11.2s".
fn ms(d: std::time::Duration) -> String {
    if d.as_millis() < 1000 {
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
  sca [options] <path>...     compress several into <folder>.sca, named after
                              the folder they are in (sca *)
  sca <path>.sca...           decompress (no flags needed)

MODES (encoder hints; the file records what was done)
  --balanced                  default: every engine measured per segment
  --time, --fast              speed priority (zstd-3 on every core)
  --size, --max               ratio priority (smallest, slow to unpack)

OPTIONS
  -o, --output <name>         name the archive; .sca is added when missing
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
  --bench                     compare the three modes on <path>, write nothing
  -q, --quiet                 errors only
  -h, --help                  this text
  -V, --version               version

On a terminal, a live progress line shows the current phase (reading,
compressing, writing, verifying) with bytes and percentage. -q hides it;
-v prints per-file lines instead. Piped output is never animated."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_match_like_a_shell() {
        for (pattern, name, want) in [
            ("*", "anything", true),
            ("*.txt", "a.txt", true),
            ("*.txt", "a.txt.bak", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("a*b*c", "a-b-b-c", true),
            ("**", "", true),
            ("ż*", "żółw", true),
        ] {
            assert_eq!(matches(pattern, name), want, "{pattern} on {name}");
        }
    }

    #[test]
    fn archive_names_end_in_sca_once() {
        assert_eq!(with_sca_ext(Path::new("x")), Path::new("x.sca"));
        assert_eq!(with_sca_ext(Path::new("x.sca")), Path::new("x.sca"));
        assert_eq!(
            with_sca_ext(Path::new("d/x.tar/")),
            Path::new("d/x.tar.sca")
        );
    }
}
