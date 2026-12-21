//! The command line of a launched program. Windows passes one string; the
//! program's C runtime splits it again (`CommandLineToArgvW` rules), so
//! each argument is quoted to survive that split. No shell is involved.

/// Quotes one argument: as is when it has no space, tab, newline or quote;
/// otherwise in quotes, with backslashes before a quote and at the end
/// doubled and quotes escaped.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The whole command line: the program (always quoted, since it may hold
/// spaces) and its arguments.
pub fn command_line(program: &str, args: &[String]) -> String {
    let mut line = format!("\"{program}\"");
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The splitting rules of `CommandLineToArgvW` for arguments after the
    /// program name, to check that quoting round-trips.
    fn split(line: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut chars = line.chars().peekable();
        loop {
            while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
                chars.next();
            }
            if chars.peek().is_none() {
                return args;
            }
            let mut arg = String::new();
            let mut quoted = false;
            let mut backslashes = 0;
            while let Some(&c) = chars.peek() {
                match c {
                    '\\' => {
                        backslashes += 1;
                        chars.next();
                    }
                    '"' => {
                        arg.extend(std::iter::repeat_n('\\', backslashes / 2));
                        if backslashes % 2 == 1 {
                            arg.push('"');
                        } else {
                            quoted = !quoted;
                        }
                        backslashes = 0;
                        chars.next();
                    }
                    ' ' | '\t' if !quoted => break,
                    other => {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                        backslashes = 0;
                        arg.push(other);
                        chars.next();
                    }
                }
            }
            arg.extend(std::iter::repeat_n('\\', backslashes));
            args.push(arg);
        }
    }

    #[test]
    fn arguments_survive_the_split() {
        let args: Vec<String> = [
            "plain",
            "",
            "two words",
            r#"say "hi""#,
            r"C:\path\",
            r"C:\with space\",
            r#"back\"slash"#,
            r"a\\b",
            "tab\there",
            "한글 인자",
        ]
        .map(str::to_owned)
        .to_vec();
        let line = command_line(r"C:\Program Files\app.exe", &args);
        assert!(line.starts_with(r#""C:\Program Files\app.exe" "#), "{line}");
        let rest = &line[r#""C:\Program Files\app.exe""#.len()..];
        assert_eq!(split(rest), args);
    }

    #[test]
    fn simple_arguments_are_left_alone() {
        assert_eq!(quote("--flag=1"), "--flag=1");
        assert_eq!(quote(r"C:\dir\"), r"C:\dir\");
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote(r"a b\"), r#""a b\\""#);
    }
}
