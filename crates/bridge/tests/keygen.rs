use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_aws-hass-bridge");

fn fresh_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn keygen(dir: &Path, extra: &[&str]) -> Output {
    Command::new(BIN)
        .args(["keygen", "--cn", "my-home", "--dir"])
        .arg(dir)
        .args(extra)
        .output()
        .unwrap()
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn fingerprint(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("public key sha256: "))
        .unwrap()
        .to_string()
}

#[test]
fn create_keep_and_rotate() {
    let dir = fresh_dir("keygen-flow");
    let out = keygen(&dir, &[]);
    assert!(out.status.success());
    let (key, csr) = (dir.join("key.pem"), dir.join("csr.pem"));
    assert_eq!(mode(&key), 0o600);
    assert_eq!(mode(&csr), 0o644);
    let key_text = std::fs::read_to_string(&key).unwrap();
    assert!(key_text.starts_with("-----BEGIN PRIVATE KEY-----"));
    assert!(
        std::fs::read_to_string(&csr)
            .unwrap()
            .starts_with("-----BEGIN CERTIFICATE REQUEST-----")
    );
    let fp1 = fingerprint(&out);
    assert_eq!(fp1.len(), 64);
    // the key never appears in the output
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE"));

    // re-run keeps the key, rewrites the CSR
    std::fs::remove_file(&csr).unwrap();
    let out = keygen(&dir, &[]);
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(&key).unwrap(), key_text);
    assert_eq!(fingerprint(&out), fp1);
    assert!(csr.exists());

    // --force rotates and leaves a backup
    let out = keygen(&dir, &["--force"]);
    assert!(out.status.success());
    assert_ne!(fingerprint(&out), fp1);
    assert_ne!(std::fs::read_to_string(&key).unwrap(), key_text);
    assert_eq!(mode(&key), 0o600);
    let backups: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("key.pem.bak-")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), key_text);
    assert_eq!(mode(&backups[0]), 0o600);
}

#[test]
fn cn_comes_from_config_or_is_required() {
    let dir = fresh_dir("keygen-cn");
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(BIN)
        .args(["keygen", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        "thing = \"from-config\"\n[ha]\nurl = \"http://x:8123\"\ntoken_file = \"t\"\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["keygen", "--dir"])
        .arg(dir.join("k"))
        .arg("--config")
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
fn doctor_fails_on_missing_files() {
    let dir = fresh_dir("doctor-missing");
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        "thing = \"t\"\n[ha]\nurl = \"http://127.0.0.1:1\"\ntoken_file = \"nonexistent.token\"\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["doctor", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("OK config"));
    assert!(text.contains("FAIL bridge token file"));
}
