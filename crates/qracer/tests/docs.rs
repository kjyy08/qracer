use qracer_core::protocol::{ErrorCode, MAX_WITHIN_MS, WarningCode};

const PROTOCOL: &str = include_str!("../../../docs/protocol.md");

#[test]
fn error_table_matches_the_protocol() {
    let rows: Vec<_> = PROTOCOL
        .lines()
        .filter(|line| line.starts_with("| `"))
        .filter_map(|line| {
            let cells: Vec<_> = line.split('|').map(str::trim).collect();
            Some((
                cells.get(1)?.trim_matches('`').to_owned(),
                cells.get(3)?.parse::<i32>().ok()?,
            ))
        })
        .collect();
    let codes: Vec<_> = ErrorCode::ALL
        .iter()
        .map(|code| (code.as_str().to_owned(), code.exit_code()))
        .collect();
    assert_eq!(rows.len(), codes.len());
    for code in codes {
        assert!(rows.contains(&code), "{code:?}");
    }
}

#[test]
fn warning_codes_and_wait_bound_are_documented() {
    for code in WarningCode::ALL {
        assert!(PROTOCOL.contains(&format!("`{}`", code.as_str())), "{code}");
    }
    assert!(PROTOCOL.contains(&format!("at most {MAX_WITHIN_MS}")));
}
