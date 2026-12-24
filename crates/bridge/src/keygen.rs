//! `keygen`: ECDSA P-256 key and certificate signing request for the IoT thing.

use crate::fsutil::{mode_of, write_with_mode};
use anyhow::{Context, Result, anyhow};
use rcgen::PublicKeyData;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Outcome {
    pub key: PathBuf,
    pub csr: PathBuf,
    /// Backup of the previous key (`--force` only)
    pub backup: Option<PathBuf>,
    /// An existing key was kept
    pub kept: bool,
    /// SHA-256 of the public key (SubjectPublicKeyInfo DER), hex
    pub fingerprint: String,
}

pub fn run(dir: &Path, cn: &str, force: bool) -> Result<Outcome> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let key_path = dir.join("key.pem");
    let csr_path = dir.join("csr.pem");
    let mut backup = None;
    let mut kept = false;
    if key_path.exists() && force {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let b = dir.join(format!("key.pem.bak-{ts}"));
        std::fs::rename(&key_path, &b)
            .with_context(|| format!("renaming {}", key_path.display()))?;
        backup = Some(b);
    }
    let key_pair = if key_path.exists() {
        kept = true;
        let pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        KeyPair::from_pem(&pem).map_err(|e| anyhow!("existing key.pem is not usable: {e}"))?
    } else {
        let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| anyhow!("key generation failed: {e}"))?;
        write_with_mode(&key_path, kp.serialize_pem().as_bytes(), 0o600)?;
        kp
    };
    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|e| anyhow!("certificate params: {e}"))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let csr = params
        .serialize_request(&key_pair)
        .and_then(|c| c.pem())
        .map_err(|e| anyhow!("CSR creation failed: {e}"))?;
    write_with_mode(&csr_path, csr.as_bytes(), 0o644)?;
    if mode_of(&key_path).is_some_and(|m| m & 0o077 != 0) {
        tracing::warn!("{} is group/world accessible", key_path.display());
    }
    let fingerprint = hex::encode(Sha256::digest(key_pair.subject_public_key_info()));
    Ok(Outcome {
        key: key_path,
        csr: csr_path,
        backup,
        kept,
        fingerprint,
    })
}

pub fn print(o: &Outcome) {
    match (&o.backup, o.kept) {
        (Some(b), _) => println!("old key moved to {}", b.display()),
        (None, true) => println!("existing key kept"),
        (None, false) => println!("new key generated"),
    }
    println!("key:  {}", o.key.display());
    println!("csr:  {}", o.csr.display());
    println!("public key sha256: {}", o.fingerprint);
}
