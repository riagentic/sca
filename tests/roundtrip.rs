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
