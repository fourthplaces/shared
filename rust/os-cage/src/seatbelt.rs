//! macOS Sandbox Profile Language (SBPL) escaping and rule-fragment helpers.

use std::path::Path;

/// Escapes `\` and `"` so a string literal can be safely interpolated inside an SBPL
/// `(subpath "...")` or `(literal "...")` clause without breaking or injecting profile syntax.
pub fn escape_sbpl_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Escapes a filesystem path for interpolation inside an SBPL string literal.
pub fn escape_sbpl_path(path: &Path) -> String {
    escape_sbpl_str(&path.to_string_lossy())
}

/// Formats `(deny file-write* (subpath "<escaped>"))`.
pub fn sbpl_deny_write_subpath(path: &Path) -> String {
    format!("(deny file-write* (subpath \"{}\"))", escape_sbpl_path(path))
}

/// Formats `(deny file-read* (subpath "<escaped>"))`.
pub fn sbpl_deny_read_subpath(path: &Path) -> String {
    format!("(deny file-read* (subpath \"{}\"))", escape_sbpl_path(path))
}

/// Formats `(allow file-write* (subpath "<escaped>"))`.
pub fn sbpl_allow_write_subpath(path: &Path) -> String {
    format!("(allow file-write* (subpath \"{}\"))", escape_sbpl_path(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_quotes_and_backslashes_in_sbpl_paths() {
        let evil = Path::new(r#"/tmp/dir" (allow default) \foo"#);
        assert_eq!(
            escape_sbpl_path(evil),
            r#"/tmp/dir\" (allow default) \\foo"#
        );
        assert_eq!(
            sbpl_deny_write_subpath(Path::new("/tmp/a\"b")),
            r#"(deny file-write* (subpath "/tmp/a\"b"))"#
        );
    }
}
