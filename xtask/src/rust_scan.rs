//! Shared Rust source scanner and path helpers for `xtask` policy checks.
//!
//! Strips comments, string literals, and optionally inline `#[cfg(test)]` or
//! `#[test]` items so policy checks avoid false positives without external crates.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Controls whether inline `#[cfg(test)]` and `#[test]` items are scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// Exclude inline `#[cfg(test)]` and `#[test]` items.
    ProductOnly,
    /// Scan all code, including inline test modules.
    AllCode,
}

/// One scanned line of Rust source with comments and string literals separated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedLine {
    /// 1-based line number in the original source file.
    pub line_no: usize,
    /// Non-comment, non-string code characters on this line (masked with spaces).
    pub code: String,
    /// Contents of string literals occurring in active code on this line.
    pub strings: Vec<String>,
}

/// Scan `source` into per-line code tokens and string literal payloads.
#[must_use]
pub fn scan_rust(source: &str, mode: ScanMode) -> Vec<ScannedLine> {
    let mut state = Scanner::new(mode);
    let mut out = Vec::new();
    for (idx, raw_line) in source.lines().enumerate() {
        out.push(state.scan_line(idx + 1, raw_line));
    }
    out
}

/// Return 1-based `(line_no, raw_line)` pairs excluding inline `#[cfg(test)]` blocks.
///
/// Preserves comments and string literals on non-test lines so repo hygiene checks
/// still inspect product code comments and strings in `xtask/src/`.
#[must_use]
pub fn product_raw_lines(source: &str) -> Vec<(usize, &str)> {
    let mut state = Scanner::new(ScanMode::ProductOnly);
    let mut out = Vec::new();
    for (idx, raw_line) in source.lines().enumerate() {
        let active_before = state.is_active();
        let line = state.scan_line(idx + 1, raw_line);
        let active_after = state.is_active();
        let started_test_on_line = active_before && !active_after;
        if active_before && (!started_test_on_line || !line.code.trim().is_empty()) {
            out.push((idx + 1, raw_line));
        }
    }
    out
}

/// Normalize a relative path to POSIX `/` separators without leading `./`.
#[must_use]
pub fn normalize_rel_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    parts.join("/")
}

/// Collect sorted workspace-relative `.rs` files under `dir`, applying `skip_dir` and `skip_file`.
pub fn collect_rust_files_under<FD, FF>(
    workspace_root: &Path,
    dir: &Path,
    skip_dir: &FD,
    skip_file: &FF,
) -> io::Result<Vec<PathBuf>>
where
    FD: Fn(&str) -> bool,
    FF: Fn(&Path) -> bool,
{
    let mut found = Vec::new();
    if dir.is_dir() {
        walk_rust(workspace_root, dir, skip_dir, skip_file, &mut found)?;
    }
    found.sort();
    Ok(found)
}

fn walk_rust<FD, FF>(
    root: &Path,
    dir: &Path,
    skip_dir: &FD,
    skip_file: &FF,
    out: &mut Vec<PathBuf>,
) -> io::Result<()>
where
    FD: Fn(&str) -> bool,
    FF: Fn(&Path) -> bool,
{
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let skip = entry.file_name().to_str().is_some_and(skip_dir);
            if !skip {
                walk_rust(root, &path, skip_dir, skip_file, out)?;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let is_rs = path.extension().and_then(|ext| ext.to_str()) == Some("rs");
        if !is_rs || skip_file(&path) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

/// Return true if `ch` can be part of a Rust identifier (`[A-Za-z0-9_]`).
#[must_use]
pub const fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[derive(Default)]
enum Lexer {
    #[default]
    Code,
    BlockComment(usize),
    String,
    RawString(usize),
}

#[derive(Default)]
enum CfgTest {
    #[default]
    None,
    Pending {
        attr_brackets: usize,
    },
    InBlock(usize),
}

struct Scanner {
    mode: ScanMode,
    lexer: Lexer,
    cfg_test: CfgTest,
    current_string: String,
    current_string_active: bool,
}

impl Scanner {
    fn new(mode: ScanMode) -> Self {
        Self {
            mode,
            lexer: Lexer::Code,
            cfg_test: CfgTest::None,
            current_string: String::new(),
            current_string_active: false,
        }
    }

    fn is_active(&self) -> bool {
        self.mode == ScanMode::AllCode || matches!(self.cfg_test, CfgTest::None)
    }

    fn scan_line(&mut self, line_no: usize, raw_line: &str) -> ScannedLine {
        let mut remaining = raw_line;
        let mut code = String::with_capacity(raw_line.len());
        let mut strings = Vec::new();
        while !remaining.is_empty() {
            let consumed = self.consume(remaining, &mut code, &mut strings);
            remaining = &remaining[consumed..];
        }
        if matches!(self.lexer, Lexer::String | Lexer::RawString(_))
            && self.current_string_active
            && !self.current_string.is_empty()
        {
            strings.push(std::mem::take(&mut self.current_string));
        }
        ScannedLine {
            line_no,
            code,
            strings,
        }
    }

    fn consume(&mut self, input: &str, code: &mut String, strings: &mut Vec<String>) -> usize {
        match self.lexer {
            Lexer::Code => self.consume_code(input, code),
            Lexer::BlockComment(depth) => self.consume_comment(input, depth, code),
            Lexer::String => self.consume_string(input, code, strings),
            Lexer::RawString(hashes) => self.consume_raw_string(input, hashes, code, strings),
        }
    }

    fn consume_code(&mut self, input: &str, code: &mut String) -> usize {
        if input.starts_with("//") {
            return input.len();
        }
        if input.starts_with("/*") {
            self.lexer = Lexer::BlockComment(1);
            code.push(' ');
            return 2;
        }
        if self.mode == ScanMode::ProductOnly
            && matches!(self.cfg_test, CfgTest::None)
            && let Some(length) = test_attribute_length(input)
        {
            self.cfg_test = CfgTest::Pending { attr_brackets: 0 };
            return length;
        }
        if let Some((length, hashes)) = raw_string_start(input.as_bytes()) {
            self.lexer = Lexer::RawString(hashes);
            self.current_string.clear();
            self.current_string_active = self.is_active();
            code.push(' ');
            return length;
        }
        if let Some(length) = char_literal_length(input) {
            code.push(' ');
            return length;
        }
        if let Some(length) = byte_or_c_string_prefix(input.as_bytes()) {
            self.lexer = Lexer::String;
            self.current_string.clear();
            self.current_string_active = self.is_active();
            code.push(' ');
            return length;
        }
        let Some(ch) = input.chars().next() else {
            return 0;
        };
        if ch == '"' {
            self.lexer = Lexer::String;
            self.current_string.clear();
            self.current_string_active = self.is_active();
            code.push(' ');
            return 1;
        }
        if self.is_active() {
            code.push(ch);
        }
        self.advance_cfg_test(ch);
        ch.len_utf8()
    }

    fn advance_cfg_test(&mut self, ch: char) {
        match &mut self.cfg_test {
            CfgTest::None => {}
            CfgTest::Pending { attr_brackets } => match ch {
                '[' => *attr_brackets += 1,
                ']' if *attr_brackets > 0 => *attr_brackets -= 1,
                ';' if *attr_brackets == 0 => self.cfg_test = CfgTest::None,
                '{' if *attr_brackets == 0 => self.cfg_test = CfgTest::InBlock(1),
                _ => {}
            },
            CfgTest::InBlock(depth) => match ch {
                '{' => *depth += 1,
                '}' => {
                    *depth -= 1;
                    if *depth == 0 {
                        self.cfg_test = CfgTest::None;
                    }
                }
                _ => {}
            },
        }
    }

    fn consume_comment(&mut self, input: &str, depth: usize, code: &mut String) -> usize {
        if input.starts_with("/*") {
            self.lexer = Lexer::BlockComment(depth + 1);
            return 2;
        }
        if input.starts_with("*/") {
            self.lexer = if depth == 1 {
                code.push(' ');
                Lexer::Code
            } else {
                Lexer::BlockComment(depth - 1)
            };
            return 2;
        }
        input.chars().next().map_or(0, char::len_utf8)
    }

    fn consume_string(
        &mut self,
        input: &str,
        code: &mut String,
        strings: &mut Vec<String>,
    ) -> usize {
        match input.chars().next() {
            Some('\\') => self.consume_escape(input),
            Some('"') => {
                self.lexer = Lexer::Code;
                if self.current_string_active {
                    strings.push(std::mem::take(&mut self.current_string));
                }
                code.push(' ');
                1
            }
            Some(ch) => {
                if self.current_string_active {
                    self.current_string.push(ch);
                }
                ch.len_utf8()
            }
            None => 0,
        }
    }

    fn consume_escape(&mut self, input: &str) -> usize {
        let Some(escaped) = input.chars().nth(1) else {
            return 1;
        };
        if self.current_string_active {
            self.current_string.push('\\');
            self.current_string.push(escaped);
        }
        1 + escaped.len_utf8()
    }

    fn consume_raw_string(
        &mut self,
        input: &str,
        hashes: usize,
        code: &mut String,
        strings: &mut Vec<String>,
    ) -> usize {
        let closes = input.starts_with('"')
            && input
                .as_bytes()
                .get(1..hashes + 1)
                .is_some_and(|suffix| suffix.iter().all(|&byte| byte == b'#'));
        if closes {
            self.lexer = Lexer::Code;
            if self.current_string_active {
                strings.push(std::mem::take(&mut self.current_string));
            }
            code.push(' ');
            return hashes + 1;
        }
        let Some(ch) = input.chars().next() else {
            return 0;
        };
        if self.current_string_active {
            self.current_string.push(ch);
        }
        ch.len_utf8()
    }
}

fn test_attribute_length(input: &str) -> Option<usize> {
    if !input.starts_with("#[") {
        return None;
    }
    let mut depth = 0usize;
    for (offset, ch) in input[1..].char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    let end = offset + 2;
                    let compact: String = input[..end]
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect();
                    let is_test = compact == "#[cfg(test)]"
                        || compact == "#[test]"
                        || compact.ends_with("::test]");
                    return is_test.then_some(end);
                }
            }
            _ => {}
        }
    }
    None
}

fn raw_string_start(input: &[u8]) -> Option<(usize, usize)> {
    let prefix = match input {
        [b'r', ..] => 1,
        [b'b' | b'c', b'r', ..] => 2,
        _ => return None,
    };
    let hashes = input[prefix..]
        .iter()
        .take_while(|&&byte| byte == b'#')
        .count();
    (input.get(prefix + hashes) == Some(&b'"')).then_some((prefix + hashes + 1, hashes))
}

fn byte_or_c_string_prefix(input: &[u8]) -> Option<usize> {
    match input {
        [b'b' | b'c', b'"', ..] => Some(2),
        _ => None,
    }
}

fn char_literal_length(input: &str) -> Option<usize> {
    let offset_start = if input.starts_with("b'") {
        1
    } else if input.starts_with('\'') {
        0
    } else {
        return None;
    };
    let rest = &input[offset_start + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first != '\\' {
        let (offset, ch) = chars.next()?;
        return (ch == '\'').then_some(offset_start + offset + 2);
    }
    chars.next()?;
    let (offset, _) = chars.find(|(_, ch)| *ch == '\'')?;
    Some(offset_start + offset + 2)
}

#[cfg(test)]
mod tests {
    use super::{ScanMode, product_raw_lines, scan_rust};

    #[test]
    fn separates_comments_strings_and_cfg_test_in_product_mode() {
        let src = r##"
// panic!() in comment
pub fn ok() {
    let color = "#1e293b";
    let raw = r#"not .unwrap()"#;
}

#[cfg(test)]
mod tests {
    #[test]
    fn bad() {
        let _ = Some(1).unwrap();
    }
}
"##;
        let lines = scan_rust(src, ScanMode::ProductOnly);
        let joined_code: String = lines.iter().map(|l| l.code.as_str()).collect();
        assert!(!joined_code.contains("panic!"));
        assert!(!joined_code.contains("unwrap"));
        assert!(
            lines
                .iter()
                .any(|l| l.strings.contains(&"#1e293b".to_string()))
        );

        let all_lines = scan_rust(src, ScanMode::AllCode);
        let all_code: String = all_lines.iter().map(|l| l.code.as_str()).collect();
        assert!(all_code.contains("unwrap"));
    }

    #[test]
    fn product_raw_lines_preserves_comments_outside_cfg_test() {
        let src = "// top comment\npub fn a() {}\n#[cfg(test)]\nmod t {\n    const X: &str = \"hidden\";\n}\npub fn b() {}\n";
        let raw = product_raw_lines(src);
        let text: String = raw.iter().map(|(_, l)| *l).collect::<Vec<_>>().join("\n");
        assert!(text.contains("// top comment"));
        assert!(text.contains("pub fn b()"));
        assert!(!text.contains("hidden"));
    }
}
