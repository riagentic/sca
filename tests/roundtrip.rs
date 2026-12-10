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
