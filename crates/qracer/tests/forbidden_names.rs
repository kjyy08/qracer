use std::path::{Path, PathBuf};

const FORBIDDEN: [(u64, usize); 7] = [
    (0x087f_9423_37e7_53f2, 5),
    (0x4cbb_33c5_08c3_3891, 6),
    (0xe61c_1eb4_58a7_858c, 4),
    (0x8107_af1d_e252_b728, 6),
    (0xc631_a341_9c7b_2a5c, 13),
    (0xbd9a_3d17_2e02_fdc9, 9),
    (0x5596_52c7_4725_f1ac, 9),
];

const PRESENT: (u64, usize) = (0x454a_f9d0_c2a4_faa9, 12);

const SKIPPED: [&str; 3] = ["target", ".git", "node_modules"];

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if SKIPPED.iter().any(|skip| name == *skip) {
            continue;
        }
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn hits(text: &[u8], (hash, len): (u64, usize)) -> bool {
    text.len() >= len && text.windows(len).any(|window| fnv1a(window) == hash)
}

#[test]
fn no_project_or_environment_names_are_hardcoded() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut all = Vec::new();
    files(&root, &mut all);
    let mut found = Vec::new();
    let mut control = false;
    for path in &all {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.iter().take(8192).any(|&b| b == 0) {
            continue;
        }
        let lower = bytes.to_ascii_lowercase();
        control |= hits(&lower, PRESENT);
        for (index, word) in FORBIDDEN.iter().enumerate() {
            if hits(&lower, *word) {
                found.push(format!("{} (word #{index})", path.display()));
            }
        }
    }
    assert!(all.len() > 50, "the scan saw too few files: {}", all.len());
    assert!(
        control,
        "the scanner did not find a word that is known to be present"
    );
    assert!(
        found.is_empty(),
        "forbidden names found:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_hash_matches_the_reference_values() {
    assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert!(hits(b"xx test-fixture yy", PRESENT));
    assert!(!hits(b"test-fixtur", PRESENT));
}
