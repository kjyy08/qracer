//! SHA-256 manifest of a bundle. The hashes show that files are unchanged
//! since the bundle was finalized; they say nothing about whether the content
//! is true.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::record::ManifestEntry;

pub const MANIFEST_FILE: &str = "manifest.json";

/// Lowercase hex SHA-256 of a file, read in chunks.
pub fn sha256_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((total, hex(&hasher.finalize())))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Every regular file under `dir` except the manifest, as sorted `/`-separated relative paths.
fn files(dir: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(dir)
                    .expect("walked path is under dir")
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if rel != MANIFEST_FILE {
                    found.push((rel, path));
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Hashes every file of the bundle (except the manifest itself).
pub fn build(dir: &Path) -> io::Result<Vec<ManifestEntry>> {
    files(dir)?
        .into_iter()
        .map(|(rel, path)| {
            let (bytes, sha256) = sha256_file(&path)?;
            Ok(ManifestEntry {
                path: rel,
                bytes,
                sha256,
            })
        })
        .collect()
}

/// A difference between the manifest and the files on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mismatch {
    Changed(String),
    Missing(String),
    Unlisted(String),
}

/// Compares `manifest.json` with the files currently in `dir`.
pub fn verify(dir: &Path) -> io::Result<Vec<Mismatch>> {
    let listed: Vec<ManifestEntry> =
        serde_json::from_slice(&fs::read(dir.join(MANIFEST_FILE))?).map_err(io::Error::other)?;
    let actual = build(dir)?;
    let mut mismatches = Vec::new();
    for entry in &listed {
        match actual.iter().find(|a| a.path == entry.path) {
            None => mismatches.push(Mismatch::Missing(entry.path.clone())),
            Some(found) if found != entry => mismatches.push(Mismatch::Changed(entry.path.clone())),
            Some(_) => {}
        }
    }
    for entry in actual {
        if !listed.iter().any(|l| l.path == entry.path) {
            mismatches.push(Mismatch::Unlisted(entry.path));
        }
    }
    Ok(mismatches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_known_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.txt");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            (
                3,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned()
            )
        );
        fs::write(&path, b"").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap().1,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn verify_detects_changed_missing_and_unlisted_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("shots")).unwrap();
        fs::write(dir.path().join("a.json"), b"{}").unwrap();
        fs::write(dir.path().join("shots/0001.png"), b"png").unwrap();
        let manifest = build(dir.path()).unwrap();
        assert_eq!(
            manifest.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["a.json", "shots/0001.png"]
        );
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verify(dir.path()).unwrap().is_empty());

        fs::write(dir.path().join("a.json"), b"{\"x\":1}").unwrap();
        fs::remove_file(dir.path().join("shots/0001.png")).unwrap();
        fs::write(dir.path().join("extra.txt"), b"x").unwrap();
        let mut found = verify(dir.path()).unwrap();
        found.sort_by_key(|m| format!("{m:?}"));
        assert_eq!(
            found,
            vec![
                Mismatch::Changed("a.json".into()),
                Mismatch::Missing("shots/0001.png".into()),
                Mismatch::Unlisted("extra.txt".into()),
            ]
        );
    }
}
