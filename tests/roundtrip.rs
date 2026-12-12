use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("sca-it-{}-{tag}-{nanos}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Temp(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sca(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sca"))
        .args(args)
        .output()
        .expect("run sca")
}

fn sca_in(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sca"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run sca")
}

fn ok(out: std::process::Output) {
    assert!(
        out.status.success(),
        "sca failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn directory_roundtrip() {
    let t = Temp::new("dir");
    let src = t.path().join("src");
    fs::create_dir_all(src.join("sub/empty")).unwrap();
    let text = "hello world\n".repeat(2_000);
    fs::write(src.join("a.txt"), &text).unwrap();
    fs::write(src.join("empty.bin"), b"").unwrap();
    fs::write(src.join("sub/b.txt"), vec![b'x'; 300_000]).unwrap();
    fs::write(src.join("sub/copy.txt"), &text).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();

    ok(sca(&["-q", src.to_str().unwrap()]));
    let arch = PathBuf::from(format!("{}.sca", src.display()));
    assert!(arch.exists());

    ok(sca(&["-q", "-t", arch.to_str().unwrap()]));
    ok(sca(&["-q", "-l", arch.to_str().unwrap()]));

    let orig = t.path().join("orig");
    fs::rename(&src, &orig).unwrap();
    ok(sca(&["-q", arch.to_str().unwrap()]));

    assert_eq!(
        fs::read(src.join("a.txt")).unwrap(),
        fs::read(orig.join("a.txt")).unwrap()
    );
    assert_eq!(
        fs::read(src.join("sub/b.txt")).unwrap(),
        fs::read(orig.join("sub/b.txt")).unwrap()
    );
    assert!(src.join("sub/empty").is_dir());
    #[cfg(unix)]
    {
        assert_eq!(fs::read_link(src.join("link")).unwrap(), Path::new("a.txt"));
    }
}

#[test]
fn refuses_to_clobber() {
    let t = Temp::new("clobber");
    let f = t.path().join("a.txt");
    fs::write(&f, vec![b'a'; 100_000]).unwrap();

    ok(sca(&["-q", f.to_str().unwrap()]));
    let arch = PathBuf::from(format!("{}.sca", f.display()));

    let again = sca(&["-q", f.to_str().unwrap()]);
    assert!(!again.status.success(), "must not overwrite without -f");

    ok(sca(&["-q", "-f", f.to_str().unwrap()]));
    ok(sca(&["-q", "-t", arch.to_str().unwrap()]));
}

#[test]
fn corrupt_archive_is_rejected() {
    let t = Temp::new("corrupt");
    let f = t.path().join("a.bin");
    fs::write(&f, vec![7u8; 50_000]).unwrap();
    ok(sca(&["-q", f.to_str().unwrap()]));

    let arch = PathBuf::from(format!("{}.sca", f.display()));
    let mut bytes = fs::read(&arch).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    fs::write(&arch, &bytes).unwrap();

    let out = sca(&["-q", "-t", arch.to_str().unwrap()]);
    assert!(!out.status.success(), "corruption must be detected");
}

#[test]
fn single_file_roundtrip() {
    let t = Temp::new("file");
    let src = t.path().join("notes.txt");
    let text = "a line of notes\n".repeat(120_000);
    fs::write(&src, &text).unwrap();

    ok(sca(&["-q", src.to_str().unwrap()]));
    let arch = PathBuf::from(format!("{}.sca", src.display()));
    ok(sca(&["-q", "-t", arch.to_str().unwrap()]));

    // The source is still there, so decoding must refuse to clobber it.
    let refuse = sca(&["-q", arch.to_str().unwrap()]);
    assert!(
        !refuse.status.success(),
        "decoding over the source needs -f"
    );

    ok(sca(&["-q", "-f", arch.to_str().unwrap()]));
    assert_eq!(fs::read(&src).unwrap(), text.as_bytes());
    assert!(src.is_file(), "a file archive decodes to a file, not a dir");
}

#[test]
fn delta_roundtrip_and_tiny_archive() {
    let t = Temp::new("delta");
    let base = t.path().join("base");
    let new = t.path().join("new");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&new).unwrap();

    let a = vec![b'x'; 400_000];
    let b = vec![b'y'; 400_000];
    fs::write(base.join("a.txt"), &a).unwrap();
    fs::write(base.join("b.txt"), &b).unwrap();

    // a is unchanged; b keeps its first 300k and changes the tail.
    fs::write(new.join("a.txt"), &a).unwrap();
    let mut b2 = b[..300_000].to_vec();
    b2.extend_from_slice(&vec![b'z'; 100_000]);
    fs::write(new.join("b.txt"), &b2).unwrap();

    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        new.to_str().unwrap(),
    ]));
    let arch = PathBuf::from(format!("{}.sca", new.display()));
    let size = fs::metadata(&arch).unwrap().len();
    assert!(
        size < 20_000,
        "a near-identical tree should be tiny, got {size}"
    );

    ok(sca(&[
        "-q",
        "-t",
        "--delta",
        base.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]));

    let out = t.path().join("out");
    fs::rename(&new, &out).unwrap();
    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]));
    assert_eq!(fs::read(new.join("a.txt")).unwrap(), a);
    assert_eq!(fs::read(new.join("b.txt")).unwrap(), b2);
}

#[test]
fn an_edit_costs_the_bytes_it_touched() {
    // Incompressible bytes with one flipped bit in the middle. Chunk-level
    // dedupe alone would re-store the whole touched chunk; the delta must
    // store the edit.
    let t = Temp::new("edit");
    let base = t.path().join("base");
    let new = t.path().join("new");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&new).unwrap();

    let mut data: Vec<u8> = (0..4u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    fs::write(base.join("disk.img"), &data).unwrap();
    let at = data.len() / 2;
    data[at] ^= 0xff;
    fs::write(new.join("disk.img"), &data).unwrap();

    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        new.to_str().unwrap(),
    ]));
    let arch = PathBuf::from(format!("{}.sca", new.display()));
    let size = fs::metadata(&arch).unwrap().len();
    assert!(
        size < 64 * 1024,
        "one edit in 4 MiB should cost bytes, not a chunk: {size} bytes"
    );

    // And it must rebuild exactly.
    ok(sca(&[
        "-q",
        "-t",
        "--delta",
        base.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]));
    let out = t.path().join("out");
    fs::rename(&new, &out).unwrap();
    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]));
    assert_eq!(
        fs::read(t.path().join("new").join("disk.img")).unwrap(),
        data
    );
}

#[test]
fn corrupt_delta_is_rejected() {
    let t = Temp::new("baddelta");
    let base = t.path().join("base");
    let new = t.path().join("new");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&new).unwrap();
    let data: Vec<u8> = (0..2u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    fs::write(base.join("img"), &data).unwrap();
    let mut edited = data.clone();
    edited[1234] ^= 0xff;
    fs::write(new.join("img"), &edited).unwrap();

    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        new.to_str().unwrap(),
    ]));
    let arch = PathBuf::from(format!("{}.sca", new.display()));
    let mut bytes = fs::read(&arch).unwrap();
    let last = bytes.len() - 10;
    bytes[last] ^= 0xff;
    fs::write(&arch, &bytes).unwrap();

    let out = sca(&[
        "-q",
        "-t",
        "--delta",
        base.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "corrupt delta must be detected");
}

#[test]
fn delta_requires_the_right_reference() {
    let t = Temp::new("badref");
    let base = t.path().join("base");
    let new = t.path().join("new");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&new).unwrap();
    fs::write(base.join("a"), vec![b'a'; 400_000]).unwrap();
    fs::write(new.join("a"), vec![b'a'; 400_000]).unwrap();

    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        new.to_str().unwrap(),
    ]));
    let arch = PathBuf::from(format!("{}.sca", new.display()));

    let missing = sca(&["-q", "-t", arch.to_str().unwrap()]);
    assert!(
        !missing.status.success(),
        "a delta must not decode without a reference"
    );

    let other = t.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("a"), vec![b'q'; 400_000]).unwrap();
    let wrong = sca(&[
        "-q",
        "-t",
        "--delta",
        other.to_str().unwrap(),
        arch.to_str().unwrap(),
    ]);
    assert!(
        !wrong.status.success(),
        "a wrong reference must be rejected"
    );
}

#[test]
fn structured_logs_roundtrip_through_the_transpose() {
    let t = Temp::new("fields");
    let src = t.path().join("logs");
    fs::create_dir_all(&src).unwrap();
    let mut csv = String::from("ts,user,level,path,ms\n");
    for i in 0..800 {
        csv.push_str(&format!(
            "{},u{},{},/api/v1/{},{}\n",
            1700000000 + i,
            i % 7,
            if i % 11 == 0 { "WARN" } else { "INFO" },
            i % 13,
            i % 50
        ));
    }
    fs::write(src.join("a.csv"), &csv).unwrap();
    fs::write(src.join("b.csv"), &csv).unwrap();

    ok(sca(&["-q", src.to_str().unwrap()]));
    let arch = PathBuf::from(format!("{}.sca", src.display()));
    ok(sca(&["-q", "-t", arch.to_str().unwrap()]));

    let orig = t.path().join("orig");
    fs::rename(&src, &orig).unwrap();
    ok(sca(&["-q", arch.to_str().unwrap()]));
    assert_eq!(fs::read(src.join("a.csv")).unwrap(), csv.as_bytes());
    assert_eq!(fs::read(src.join("b.csv")).unwrap(), csv.as_bytes());

    // The transpose must have fired: the archive is far smaller than the raw text.
    let size = fs::metadata(&arch).unwrap().len();
    assert!(
        size * 8 < csv.len() as u64,
        "archive {size} vs raw {}",
        csv.len()
    );
}

#[test]
fn summary_shows_where_the_saving_came_from() {
    let t = Temp::new("report");
    let src = t.path().join("logs");
    fs::create_dir_all(&src).unwrap();
    let mut csv = String::from("ts,user,level,ms\n");
    for i in 0..1200 {
        csv.push_str(&format!(
            "{},u{},{},{}\n",
            1700000000 + i,
            i % 9,
            i % 50,
            i % 7
        ));
    }
    fs::write(src.join("a.csv"), &csv).unwrap();
    fs::write(src.join("copy.csv"), &csv).unwrap();

    let out = sca(&[src.to_str().unwrap()]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    ok(out);
    for what in ["dedupe", "transpose", "compress", "zstd-19"] {
        assert!(text.contains(what), "summary has no {what}:\n{text}");
    }

    // `--time` never measures a baseline, so it must not claim one.
    let arch = PathBuf::from(format!("{}.sca", src.display()));
    fs::remove_file(&arch).unwrap();
    let out = sca(&["--time", src.to_str().unwrap()]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    ok(out);
    assert!(
        !text.contains("zstd-19"),
        "time mode measured a baseline:\n{text}"
    );
    assert!(
        text.contains("compress"),
        "summary has no compress line:\n{text}"
    );
}

#[test]
fn verbose_prints_progress_and_jobs_sets_workers() {
    let t = Temp::new("verbose");
    let src = t.path().join("data");
    fs::create_dir_all(&src).unwrap();
    let mut csv = String::from("ts,user,level,ms\n");
    for i in 0..4000 {
        csv.push_str(&format!(
            "{},u{},{},{}\n",
            1700000000 + i,
            i % 9,
            i % 40,
            i % 7
        ));
    }
    fs::write(src.join("a.csv"), &csv).unwrap();

    // Default: nothing on stderr, the receipt on stdout.
    let out = sca(&[src.to_str().unwrap()]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    ok(out);
    assert!(text.contains("zstd-19"), "report missing:\n{text}");
    assert!(err.is_empty(), "stderr was not quiet by default:\n{err}");

    // Verbose goes to stderr and leaves the receipt on stdout.
    let arch = PathBuf::from(format!("{}.sca", src.display()));
    let out = sca(&["-f", "-v", "-j", "1", src.to_str().unwrap()]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    ok(out);
    assert!(err.contains("seg "), "no segment progress:\n{err}");
    assert!(err.contains("1 threads"), "jobs was not applied:\n{err}");
    assert!(err.contains(" + "), "no per-file progress:\n{err}");
    assert!(
        text.contains("zstd-19"),
        "verbose broke the report:\n{text}"
    );

    // Decoding reports segments and files the same way.
    let dec = t.path().join("dec");
    fs::create_dir_all(&dec).unwrap();
    let copy = dec.join("d.sca");
    fs::copy(&arch, &copy).unwrap();
    let out = sca(&["-v", copy.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    ok(out);
    assert!(err.contains("decoded"), "no decode header:\n{err}");
    assert!(err.contains("→ a.csv"), "no per-file decode line:\n{err}");
    assert_eq!(
        fs::read(dec.join("d").join("a.csv")).unwrap(),
        csv.as_bytes()
    );
}

/// The animated line must never reach piped output: scripts and CI see the
/// receipt only, no escape codes.
#[test]
fn piped_output_carries_no_progress_escapes() {
    let t = Temp::new("notty");
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), "hello\n".repeat(50_000)).unwrap();
    let out = sca(&[src.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    ok(out);
    assert!(
        !err.contains("\x1b["),
        "progress leaked into piped stderr: {err:?}"
    );
}

/// An archive written by v0.9.1 (engine 6, `cm`) must stay decodable forever:
/// the golden pair in tests/golden/ is the contract. The .sca was packed by
/// the v0.9.1 release binary; the .txt is its exact content.
#[test]
fn v0_9_1_cm_archive_still_decodes() {
    let t = Temp::new("golden");
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    fs::copy(golden.join("v0.9.1-cm.sca"), t.path().join("v0.9.1-cm.sca")).unwrap();
    ok(sca(&[
        "-q",
        t.path().join("v0.9.1-cm.sca").to_str().unwrap(),
    ]));
    let want = fs::read(golden.join("v0.9.1-cm.txt")).unwrap();
    // Decode restores <archive path> minus ".sca".
    let got = fs::read(t.path().join("v0.9.1-cm")).unwrap();
    assert_eq!(got, want);
}

fn golden_file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Archives written by v0.10.0 — one per reachable selection — must stay
/// decodable forever. Each golden is paired with the exact bytes that
/// produced it; decode output is named after the archive.
#[test]
fn v0_10_0_cm2_archive_still_decodes() {
    let t = Temp::new("g-cm2");
    fs::copy(
        golden_file("v0.10.0-cm2.sca"),
        t.path().join("v0.10.0-cm2.sca"),
    )
    .unwrap();
    ok(sca(&[
        "-q",
        t.path().join("v0.10.0-cm2.sca").to_str().unwrap(),
    ]));
    // Same 32 KiB log as the v0.9.1 golden, repacked by cm2.
    assert_eq!(
        fs::read(t.path().join("v0.10.0-cm2")).unwrap(),
        fs::read(golden_file("v0.9.1-cm.txt")).unwrap()
    );
}

#[test]
fn v0_10_0_store_archive_still_decodes() {
    let t = Temp::new("g-store");
    fs::copy(
        golden_file("v0.10.0-store.sca"),
        t.path().join("v0.10.0-store.sca"),
    )
    .unwrap();
    ok(sca(&[
        "-q",
        t.path().join("v0.10.0-store.sca").to_str().unwrap(),
    ]));
    assert_eq!(
        fs::read(t.path().join("v0.10.0-store")).unwrap(),
        fs::read(golden_file("v0.10.0-store.bin")).unwrap()
    );
}

#[test]
fn v0_10_0_transpose_archive_still_decodes() {
    let t = Temp::new("g-transpose");
    fs::copy(
        golden_file("v0.10.0-transpose.sca"),
        t.path().join("v0.10.0-transpose.sca"),
    )
    .unwrap();
    ok(sca(&[
        "-q",
        t.path().join("v0.10.0-transpose.sca").to_str().unwrap(),
    ]));
    assert_eq!(
        fs::read(t.path().join("v0.10.0-transpose/data.csv")).unwrap(),
        fs::read(golden_file("v0.10.0-transpose-data.csv")).unwrap()
    );
}

#[test]
fn v0_10_0_delta_archive_still_decodes() {
    let t = Temp::new("g-delta");
    // The reference tree must be present, byte-identical to the one packed.
    let base = t.path().join("delta-base");
    fs::create_dir(&base).unwrap();
    for f in ["a.txt", "b.txt"] {
        fs::copy(golden_file(&format!("delta-base/{f}")), base.join(f)).unwrap();
    }
    fs::copy(
        golden_file("v0.10.0-delta.sca"),
        t.path().join("v0.10.0-delta.sca"),
    )
    .unwrap();
    ok(sca(&[
        "-q",
        "--delta",
        base.to_str().unwrap(),
        t.path().join("v0.10.0-delta.sca").to_str().unwrap(),
    ]));
    for f in ["a.txt", "b.txt"] {
        assert_eq!(
            fs::read(t.path().join("v0.10.0-delta").join(f)).unwrap(),
            fs::read(golden_file(&format!("delta-new/{f}"))).unwrap(),
            "{f} differs after delta decode"
        );
    }
}

#[test]
fn trailing_slash_names_the_directory_not_a_file_inside_it() {
    let t = Temp::new("slash");
    let d = t.path().join("abc");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("n.txt"), "hello\n".repeat(2000)).unwrap();

    let arg = format!("{}/", d.display());
    ok(sca(&["-q", &arg]));
    assert!(
        t.path().join("abc.sca").is_file(),
        "archive sits next to abc"
    );
    assert!(
        !d.join(".sca").exists(),
        "nothing is written into the source"
    );
}

#[test]
fn a_directory_named_like_an_archive_is_packed() {
    let t = Temp::new("dirsca");
    let d = t.path().join("d.sca");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("n.txt"), "hello\n".repeat(2000)).unwrap();

    ok(sca(&["-q", d.to_str().unwrap()]));
    let arch = t.path().join("d.sca.sca");
    assert!(arch.is_file());
    ok(sca(&["-q", "-t", arch.to_str().unwrap()]));
}

/// Restoring a symlink must not touch the file it points at.
#[cfg(unix)]
#[test]
fn unpacking_a_symlink_leaves_its_target_alone() {
    use std::os::unix::fs::PermissionsExt;
    let t = Temp::new("linkmeta");
    let victim = t.path().join("victim.txt");
    fs::write(&victim, "keep me private\n").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();

    let d = t.path().join("tree");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("a.txt"), "hello\n".repeat(2000)).unwrap();
    std::os::unix::fs::symlink("../victim.txt", d.join("link")).unwrap();

    ok(sca(&["-q", d.to_str().unwrap()]));
    fs::remove_dir_all(&d).unwrap();
    ok(sca(&["-q", t.path().join("tree.sca").to_str().unwrap()]));

    assert_eq!(
        fs::read_link(d.join("link")).unwrap(),
        PathBuf::from("../victim.txt")
    );
    let mode = fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the link target's mode was changed");
}

/// Two big files of different kinds each get their own segment, so each can
/// have the engine that suits it; the tree still round-trips.
#[test]
fn unlike_big_files_get_their_own_segments() {
    let t = Temp::new("kinds");
    let d = t.path().join("mix");
    fs::create_dir_all(&d).unwrap();
    let text = "the quick brown fox jumps over the lazy dog\n".repeat(40_000);
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let binary: Vec<u8> = (0..1_500_000)
        .map(|i: u32| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // Compressible, but nothing like text.
            (x as u8 & 0x0f) | ((i % 7) as u8) << 4
        })
        .collect();
    fs::write(d.join("a.txt"), &text).unwrap();
    fs::write(d.join("b.bin"), &binary).unwrap();

    ok(sca(&["-q", d.to_str().unwrap()]));
    let arch = t.path().join("mix.sca");
    let list = sca(&["-l", arch.to_str().unwrap()]);
    let listing = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(listing.contains("segments=2"), "{listing}");

    fs::remove_dir_all(&d).unwrap();
    ok(sca(&["-q", arch.to_str().unwrap()]));
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), text);
    assert_eq!(fs::read(d.join("b.bin")).unwrap(), binary);
}

/// `photos/` with one directory and two files, the way `*` would list them.
fn photos(t: &Temp) -> PathBuf {
    let d = t.path().join("photos");
    fs::create_dir_all(d.join("trip")).unwrap();
    fs::write(d.join("a.txt"), "alpha\n".repeat(500)).unwrap();
    fs::write(d.join("b.txt"), "beta\n".repeat(500)).unwrap();
    fs::write(d.join("trip/c.txt"), "gamma\n".repeat(500)).unwrap();
    d
}

/// Move the archive away, unpack it there, and list what came out.
fn unpacked(t: &Temp, arch: &Path) -> Vec<String> {
    let dir = t.path().join("out");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let copy = dir.join(arch.file_name().unwrap());
    fs::copy(arch, &copy).unwrap();
    ok(sca(&["-q", copy.to_str().unwrap()]));
    fn go(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                go(&p, root, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy();
                out.push(rel.replace('\\', "/"));
            }
        }
    }
    fs::remove_file(&copy).unwrap();
    let mut names = Vec::new();
    go(&dir, &dir, &mut names);
    names.sort();
    names
}

const PHOTOS: [&str; 3] = ["photos/a.txt", "photos/b.txt", "photos/trip/c.txt"];

#[test]
fn several_inputs_are_named_after_their_folder() {
    let t = Temp::new("many");
    let d = photos(&t);
    ok(sca_in(&d, &["-q", "a.txt", "b.txt", "trip/"]));
    assert_eq!(unpacked(&t, &d.join("photos.sca")), PHOTOS);

    // Again, as `sca *` would: the last archive is now among the inputs.
    let again = ["a.txt", "b.txt", "photos.sca", "trip"];
    assert!(!sca_in(&d, &again).status.success(), "needs -f");
    ok(sca_in(
        &d,
        &["-q", "-f", "a.txt", "b.txt", "photos.sca", "trip"],
    ));
    assert_eq!(unpacked(&t, &d.join("photos.sca")), PHOTOS);
    // ... also when it sorts first, right behind -f.
    ok(sca_in(
        &d,
        &["-q", "-f", "photos.sca", "a.txt", "b.txt", "trip"],
    ));
    assert_eq!(unpacked(&t, &d.join("photos.sca")), PHOTOS);

    // From outside, `sca photos/*` is still called photos.
    ok(sca_in(
        t.path(),
        &["-q", "photos/a.txt", "photos/b.txt", "photos/trip"],
    ));
    assert_eq!(unpacked(&t, &t.path().join("photos.sca")), PHOTOS);
}

#[test]
fn inputs_with_the_same_name_are_refused() {
    let t = Temp::new("same");
    let d = photos(&t);
    fs::write(d.join("trip/a.txt"), "other").unwrap();
    let out = sca_in(&d, &["a.txt", "trip/a.txt"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("two inputs are named a.txt"));
    assert_eq!(fs::read_dir(&d).unwrap().count(), 3, "nothing left behind");
}

#[test]
fn the_archive_can_be_named() {
    let t = Temp::new("named");
    let d = photos(&t);
    let want = ["my/a.txt", "my/trip/c.txt"];
    ok(sca_in(&d, &["-q", "-o", "my", "a.txt", "trip"]));
    assert_eq!(unpacked(&t, &d.join("my.sca")), want);
    // A lone input keeps its name inside an archive called something else.
    ok(sca_in(&d, &["-q", "-o", "one.sca", "a.txt"]));
    assert_eq!(unpacked(&t, &d.join("one.sca")), ["one/a.txt"]);
    // The output may lie inside the input; the old one is not packed again.
    fs::remove_file(d.join("my.sca")).unwrap();
    fs::remove_file(d.join("one.sca")).unwrap();
    for force in ["-q", "-f"] {
        ok(sca_in(&d, &["-q", force, "-o", "all.sca", "."]));
        assert_eq!(
            unpacked(&t, &d.join("all.sca")),
            PHOTOS.map(|p| format!("all/{p}"))
        );
    }
}

/// `-f` only ever means "overwrite": what follows it is an input, also when
/// it looks like the archive name that tar would expect there.
#[test]
fn force_does_not_name_the_archive() {
    let t = Temp::new("force");
    let d = photos(&t);
    let out = sca_in(&d, &["-f", "my.sca", "a.txt", "b.txt"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("use -o"));

    fs::write(d.join("a-backup.sca"), "precious").unwrap();
    ok(sca_in(&d, &["-q", "-f", "a-backup.sca", "a.txt"]));
    assert_eq!(fs::read(d.join("a-backup.sca")).unwrap(), b"precious");
    assert_eq!(
        unpacked(&t, &d.join("photos.sca")),
        ["photos/a-backup.sca", "photos/a.txt"]
    );
}

#[test]
fn rm_removes_the_inputs_but_never_the_archive() {
    let t = Temp::new("rm");
    let d = photos(&t);
    let out = sca_in(&d, &["--rm", "-o", "trip/x.sca", "a.txt", "trip"]);
    assert!(!out.status.success(), "the archive lies inside an input");
    assert!(d.join("a.txt").exists() && d.join("trip/c.txt").exists());

    ok(sca_in(&d, &["-q", "a.txt", "b.txt", "trip"]));
    ok(sca_in(
        &d,
        &["-q", "-f", "--rm", "a.txt", "b.txt", "photos.sca", "trip"],
    ));
    assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
    assert_eq!(unpacked(&t, &d.join("photos.sca")), PHOTOS);
}

#[test]
fn several_archives_are_unpacked_and_options_need_archives() {
    let t = Temp::new("unpack-many");
    let d = photos(&t);
    ok(sca_in(&d, &["-q", "--rm", "a.txt"]));
    ok(sca_in(&d, &["-q", "--rm", "b.txt"]));
    ok(sca_in(&d, &["-q", "-t", "a.txt.sca", "b.txt.sca"]));
    ok(sca_in(&d, &["-q", "a.txt.sca", "b.txt.sca"]));
    assert!(d.join("a.txt").exists() && d.join("b.txt").exists());
    // -t on something that is not an archive used to pack it.
    assert!(!sca_in(&d, &["-t", "trip"]).status.success());
    assert!(!d.join("trip.sca").exists());
}

#[test]
fn any_file_name_can_be_an_input() {
    let t = Temp::new("odd");
    let d = photos(&t);
    fs::write(d.join("--rm"), "odd").unwrap();
    fs::create_dir(d.join("bench")).unwrap();
    ok(sca_in(&d, &["-q", "--", "--rm", "a.txt"]));
    assert!(d.join("a.txt").exists());
    assert!(d.join("photos.sca").exists());
    ok(sca_in(&d, &["-q", "-f", "bench", "a.txt"]));
    assert_eq!(unpacked(&t, &d.join("photos.sca")), ["photos/a.txt"]);
}

/// Windows shells do not expand `*`.
#[cfg(windows)]
#[test]
fn star_is_expanded_on_windows() {
    let t = Temp::new("star");
    let d = photos(&t);
    ok(sca_in(&d, &["-q", "*"]));
    assert_eq!(unpacked(&t, &d.join("photos.sca")), PHOTOS);
}

/// A lone directory stored by name still diffs against its old version.
#[test]
fn a_named_delta_matches_files_below_the_input() {
    let t = Temp::new("named-delta");
    let noise: Vec<u8> = (0..400_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8 ^ (i >> 8) as u8)
        .collect();
    for (name, extra) in [("old", ""), ("new", "edit")] {
        fs::create_dir(t.path().join(name)).unwrap();
        let mut bytes = noise.clone();
        bytes.splice(1000..1000, extra.bytes());
        fs::write(t.path().join(name).join("f.bin"), bytes).unwrap();
    }
    ok(sca_in(t.path(), &["-q", "--delta", "old", "new"]));
    ok(sca_in(
        t.path(),
        &["-q", "--delta", "old", "-o", "update", "new"],
    ));
    let len = |p: &str| fs::metadata(t.path().join(p)).unwrap().len();
    assert!(
        len("update.sca") < len("new.sca") + 100,
        "{} vs {}",
        len("update.sca"),
        len("new.sca")
    );
    ok(sca_in(t.path(), &["-q", "--delta", "old", "update.sca"]));
    assert_eq!(
        fs::read(t.path().join("update/new/f.bin")).unwrap(),
        fs::read(t.path().join("new/f.bin")).unwrap()
    );
}
