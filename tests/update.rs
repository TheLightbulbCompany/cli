//! `lightbulb update` against a fake release folder (`LIGHTBULB_RELEASE_BASE=file://…`),
//! its `.sha256` signed with a test release key (`LIGHTBULB_RELEASE_KEY`).
#[path = "common/name.rs"]
mod name;
use ed25519_dalek::{Signer, SigningKey};
use lightbulb::cli::ASSET;
use lightbulb::os;
use name::{named, version};
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The program under test: `$LIGHTBULB_TEST_BIN`, else the one cargo built.
fn bin_exe() -> &'static str {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        std::env::var("LIGHTBULB_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_lightbulb").into())
    })
}

/// What is installed, and what a release holds.
#[cfg(unix)]
const RUST_PROGRAMS: &[&str] = &["lightbulb"];
#[cfg(windows)]
const RUST_PROGRAMS: &[&str] = &["lightbulb.exe", "lightbulbw.exe"];

fn programs() -> Vec<String> {
    RUST_PROGRAMS.iter().map(|p| named(p)).collect()
}
/// The release asset it takes.
fn asset() -> String {
    named(ASSET)
}

struct Env {
    state: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        Env {
            state: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn base_cmd(&self, mut c: Command) -> Command {
        c.env("LIGHTBULB_CONNECT_HOME", self.state.path())
            .env("LIGHTBULB_CONNECT_NO_LAUNCHCTL", "1")
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path());
        c
    }
}

/// A program at `path` that says it is lightbulb `version`; its `setup` exits with
/// `$LB_TEST_SETUP_EXIT` (0 without it), and `sleep` runs for 30 s.
#[cfg(unix)]
fn stub(path: &Path, version: &str) {
    let body = named(&format!(
        "#!/bin/sh\n[ \"${{1#--}}\" = version ] && echo 'lightbulb {version}'\n[ \"$1\" = setup ] && exit \"${{LB_TEST_SETUP_EXIT:-0}}\"\n[ \"$1\" = sleep ] && exec sleep 30\nexit 0\n"
    ));
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
#[cfg(windows)]
fn stub(path: &Path, version: &str) {
    let source = path.with_extension("rs");
    let body = named(&format!(
        r#"fn main() {{
    match std::env::args().nth(1).as_deref() {{
        Some("version" | "--version") => println!("lightbulb {version}"),
        Some("setup") => {{
            let code = std::env::var("LB_TEST_SETUP_EXIT").map_or(0, |c| c.parse().unwrap());
            std::process::exit(code)
        }}
        Some("sleep") => std::thread::sleep(std::time::Duration::from_secs(30)),
        _ => {{}}
    }}
}}"#
    ));
    fs::write(&source, body).unwrap();
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let o = Command::new(rustc)
        .args(["--crate-name", "stub", "-o"])
        .args([path, &source])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    fs::remove_file(source).unwrap();
}

/// The tests' release key: a fixed seed, so the update helper can name its public half.
fn release_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// A release folder whose `latest` names `tag` and whose archive holds the stub programs;
/// `sum` replaces the real checksum when set. Its `.sha256` is signed with `release_key`, as
/// `openssl pkeyutl -sign -rawin` signs it: the file's exact bytes.
fn release(dir: &Path, tag: &str, sum: Option<&str>) {
    let stage = dir.join("stage");
    fs::create_dir_all(&stage).unwrap();
    let made = stage.join(&programs()[0]);
    stub(&made, "9.9.9");
    for p in &programs()[1..] {
        fs::copy(&made, stage.join(p)).unwrap();
    }
    pack(dir, &[]);
    sign(dir, tag, sum);
}

/// The archive of `stage`'s programs and of `more`, named from there. `-a`: a zip or a tar.gz, by
/// its name; `-P`: a `../` stays.
fn pack(dir: &Path, more: &[&str]) {
    let o = Command::new(os::system_program("tar"))
        .args(["-a", "-P", "-cf", &asset()])
        .args(["-C", "stage"])
        .args(programs())
        .args(more)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
}

/// The archive's `.sha256` and its signature, and `latest`.
fn sign(dir: &Path, tag: &str, sum: Option<&str>) {
    let asset = asset();
    let hash = Sha256::digest(fs::read(dir.join(&asset)).unwrap());
    let hash = data_encoding::HEXLOWER.encode(&hash);
    let sha = format!("{}  {asset}\n", sum.unwrap_or(&hash));
    let sig = release_key().sign(sha.as_bytes()).to_bytes();
    fs::write(dir.join(format!("{asset}.sha256")), sha).unwrap();
    fs::write(dir.join(format!("{asset}.sha256.sig")), sig).unwrap();
    fs::write(dir.join("latest"), format!("{tag}\n")).unwrap();
}

fn update(env: &Env, dir: &Path, args: &[&str]) -> Output {
    update_cmd(env, dir).args(args).output().unwrap()
}

/// `lightbulb update` from the release folder `dir`.
fn update_cmd(env: &Env, dir: &Path) -> Command {
    let mut c = env.base_cmd(Command::new(bin_exe()));
    c.arg("update")
        .env("LIGHTBULB_ALLOW_UNSIGNED", "1")
        .env(
            "LIGHTBULB_RELEASE_KEY",
            data_encoding::HEXLOWER.encode(release_key().verifying_key().as_bytes()),
        )
        .env(
            "LIGHTBULB_RELEASE_BASE",
            // `file:///tmp/x`, and `file:///C:/x` on Windows.
            format!(
                "file:///{}",
                dir.display()
                    .to_string()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            ),
        );
    c
}

fn canonical(env: &Env) -> PathBuf {
    let bin = env.home.path().join(".lightbulb/connect/bin");
    bin.join(&programs()[0])
}

fn text(o: &[u8]) -> String {
    String::from_utf8_lossy(o).into_owned()
}

#[test]
fn a_signed_release_installs() {
    let env = Env::new();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    let o = update(&env, rel.path(), &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains(&format!("Updating {} → 9.9.9…", version())));
    let v = Command::new(canonical(&env))
        .arg("version")
        .output()
        .unwrap();
    assert_eq!(text(&v.stdout).trim(), named("lightbulb 9.9.9"));
    #[cfg(unix)] // unix only: there are no modes on Windows
    {
        let mode = fs::metadata(canonical(&env)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    // Nothing left beside it.
    let mut names: Vec<_> = fs::read_dir(canonical(&env).parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    // The Blood version keeps its old name beside the new one.
    let mut expected = programs();
    if !expected.contains(&RUST_PROGRAMS[0].to_string()) {
        expected.push(RUST_PROGRAMS[0].into());
    }
    assert_eq!(names, expected);
}

#[test]
fn a_wrong_checksum_changes_nothing() {
    let env = Env::new();
    let canon = canonical(&env);
    fs::create_dir_all(canon.parent().unwrap()).unwrap();
    fs::write(&canon, "old").unwrap();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", Some(&"0".repeat(64)));
    let o = update(&env, rel.path(), &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "Checksum mismatch; nothing changed."
    );
    assert_eq!(fs::read_to_string(&canon).unwrap(), "old");
}

#[test]
fn an_unsigned_or_wrongly_signed_release_changes_nothing() {
    let env = Env::new();
    let canon = canonical(&env);
    fs::create_dir_all(canon.parent().unwrap()).unwrap();
    fs::write(&canon, "old").unwrap();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    let asset = asset();
    let sig = rel.path().join(format!("{asset}.sha256.sig"));
    // Signed by another key.
    let other = SigningKey::from_bytes(&[8; 32]);
    let sum = fs::read(rel.path().join(format!("{asset}.sha256"))).unwrap();
    fs::write(&sig, other.sign(&sum).to_bytes()).unwrap();
    let o = update(&env, rel.path(), &[]);
    assert_ne!(o.status.code(), Some(0));
    assert!(
        text(&o.stderr).contains("nothing changed"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(fs::read_to_string(&canon).unwrap(), "old");
    // No signature at all.
    fs::remove_file(&sig).unwrap();
    let o = update(&env, rel.path(), &[]);
    assert_ne!(o.status.code(), Some(0));
    assert!(
        text(&o.stderr).contains("nothing changed"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(fs::read_to_string(&canon).unwrap(), "old");
}

#[test]
fn versions_before_0_2_2_are_refused() {
    let env = Env::new();
    let rel = tempfile::tempdir().unwrap();
    let o = update(&env, rel.path(), &["--version", "v0.2.1"]);
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(
        text(&o.stderr).trim(),
        "Versions before 0.2.2 cannot be installed."
    );
    assert!(!canonical(&env).exists());
}

#[test]
fn the_same_version_downloads_nothing() {
    let env = Env::new();
    let rel = tempfile::tempdir().unwrap();
    // Only `latest`: no asset to download.
    fs::write(rel.path().join("latest"), format!("v{}\n", version())).unwrap();
    let o = update(&env, rel.path(), &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).trim(), format!("Already on {}.", version()));
    assert!(!canonical(&env).exists());
}

/// `lightbulb <version>`, as the installed program says it.
fn installed(env: &Env) -> String {
    let v = Command::new(canonical(env)).arg("version").output();
    text(&v.unwrap().stdout).trim().into()
}

#[test]
fn an_update_replaces_a_running_program() {
    let env = Env::new();
    let bin = canonical(&env).parent().unwrap().to_path_buf();
    fs::create_dir_all(&bin).unwrap();
    stub(&canonical(&env), "1.1.1");
    for p in &programs()[1..] {
        fs::copy(canonical(&env), bin.join(p)).unwrap();
    }
    let mut running: Vec<_> = programs()
        .iter()
        .map(|p| Command::new(bin.join(p)).arg("sleep").spawn().unwrap())
        .collect();
    assert_eq!(installed(&env), named("lightbulb 1.1.1"));

    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    let o = update(&env, rel.path(), &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(installed(&env), named("lightbulb 9.9.9"));
    for c in &mut running {
        assert!(c.try_wait().unwrap().is_none(), "the old one still runs");
    }
    // Windows keeps the old ones aside while they run; they go at the next start after that.
    #[cfg(windows)]
    for p in &programs() {
        let old = bin.join(format!("{p}.old-1"));
        os::proc::sweep_replaced(&bin.join(p));
        assert!(old.exists(), "{p} still runs");
    }
    for c in &mut running {
        c.kill().unwrap();
        c.wait().unwrap();
    }
    let mut left = vec![];
    // Windows can hold a program's file for a moment after it ended; a real start sweeps again.
    for _ in 0..50 {
        for p in &programs() {
            os::proc::sweep_replaced(&bin.join(p));
        }
        // Only those kept aside: the compiler leaves its own files beside a stand-in program.
        left = fs::read_dir(&bin)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".old-"))
            .collect();
        if left.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(installed(&env), named("lightbulb 9.9.9"));
}

/// The signature names no version, so an old signed archive can be offered under a newer tag.
/// The Rust version looks at this on Windows only.
#[test]
fn an_archive_of_another_version_changes_nothing() {
    let env = Env::new();
    let canon = canonical(&env);
    fs::create_dir_all(canon.parent().unwrap()).unwrap();
    fs::write(&canon, "MZ old").unwrap();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    sign(rel.path(), "v9.9.10", None);
    let o = update(&env, rel.path(), &[]);
    let looks = cfg!(windows) || named("lightbulb") != "lightbulb";
    if !looks {
        assert_eq!(installed(&env), "lightbulb 9.9.9", "{}", text(&o.stderr));
        return;
    }
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    let said = text(&o.stderr);
    assert!(
        said.contains(&named("holds lightbulb 9.9.9; nothing changed")),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&canon).unwrap(), "MZ old");
}

#[test]
fn update_exits_with_setups_code() {
    let env = Env::new();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    let mut c = update_cmd(&env, rel.path());
    let o = c.env("LB_TEST_SETUP_EXIT", "7").output().unwrap();
    assert_eq!(o.status.code(), Some(7), "{}", text(&o.stderr));
}

#[test]
fn an_archive_entry_outside_the_folder_is_not_written() {
    let env = Env::new();
    let rel = tempfile::tempdir().unwrap();
    release(rel.path(), "v9.9.9", None);
    // One folder up from where it is unpacked is the installed programs' own.
    fs::write(rel.path().join("evil"), "evil").unwrap();
    pack(rel.path(), &["../evil"]);
    sign(rel.path(), "v9.9.9", None);
    let list = Command::new(os::system_program("tar"))
        .args(["-P", "-tf", &asset()])
        .current_dir(rel.path())
        .output()
        .unwrap();
    assert!(text(&list.stdout).contains("../evil"), "{list:?}");
    let o = update(&env, rel.path(), &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(installed(&env), named("lightbulb 9.9.9"));
    assert!(!canonical(&env).with_file_name("evil").exists());
}
