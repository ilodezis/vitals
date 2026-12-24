//! Python `python-dotenv`-compatible `.env` parser/loader.
//!
//! `dotenvy` rejects valid Python-dotenv syntax: unquoted values with spaces
//! (e.g. `VITALS_USER_GOALS=снижение жира, ...`) abort parsing and stop the
//! loader before later keys, and `$` in unquoted values (bcrypt hashes like
//! `$2a$12$...`) is treated as variable substitution. This module mirrors the
//! grammar and semantics of `python-dotenv` 1.x (`load_dotenv`, default
//! `override=False`, `interpolate=True`):
//!
//! * unquoted values keep spaces and are stripped of trailing whitespace and
//!   `\s+#...` inline comments; no `$VAR` expansion is applied to them;
//! * single/double quoted values decode Python's escape set;
//! * `${NAME}` and `${NAME:-default}` are interpolated (bare `$NAME` is not);
//! * malformed lines are skipped (a warning is logged) without aborting the
//!   rest of the file;
//! * existing process environment variables win over `.env` values.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One parsed `.env` binding (or a skipped malformed/comment line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotenvBinding {
    pub key: Option<String>,
    pub value: Option<String>,
    pub line: usize,
    pub error: bool,
}

struct Reader {
    chars: Vec<char>,
    pos: usize,
    line: usize,
}

fn is_horizontal_ws(c: char) -> bool {
    c.is_whitespace() && c != '\n' && c != '\r'
}

impl Reader {
    fn new(content: &str) -> Self {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        Self {
            chars: content.chars().collect(),
            pos: 0,
            line: 1,
        }
    }

    fn has_next(&self) -> bool {
        self.pos < self.chars.len()
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn skip_multiline_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn skip_horizontal_ws(&mut self) {
        while let Some(c) = self.peek() {
            if is_horizontal_ws(c) {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn skip_rest_of_line(&mut self) {
        while let Some(c) = self.bump() {
            if c == '\n' {
                break;
            }
            if c == '\r' {
                if self.peek() == Some('\n') {
                    self.bump();
                }
                break;
            }
        }
    }

    fn consume_line_ending(&mut self) -> bool {
        self.skip_horizontal_ws();
        match self.peek() {
            Some('\r') => {
                self.bump();
                if self.peek() == Some('\n') {
                    self.bump();
                }
                true
            }
            Some('\n') => {
                self.bump();
                true
            }
            None => true,
            Some(_) => false,
        }
    }
}

fn parse_key(reader: &mut Reader) -> Result<Option<String>, ()> {
    match reader.peek() {
        Some('#') => Ok(None),
        Some('\'') => {
            let start = reader.pos;
            let start_line = reader.line;
            reader.bump(); // opening quote
            let mut key = String::new();
            loop {
                match reader.peek() {
                    Some('\'') => {
                        reader.bump();
                        break;
                    }
                    Some(c) => {
                        key.push(c);
                        reader.bump();
                    }
                    None => {
                        reader.pos = start;
                        reader.line = start_line;
                        return Err(());
                    }
                }
            }
            if key.is_empty() {
                reader.pos = start;
                reader.line = start_line;
                return Err(());
            }
            Ok(Some(key))
        }
        Some(_) => {
            let start = reader.pos;
            let mut key = String::new();
            while let Some(c) = reader.peek() {
                if c == '=' || c == '#' || c.is_whitespace() {
                    break;
                }
                key.push(c);
                reader.bump();
            }
            if key.is_empty() {
                reader.pos = start;
                return Err(());
            }
            Ok(Some(key))
        }
        None => Ok(None),
    }
}

fn decode_quoted_value(raw: &str, single_quoted: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(next) = chars.next() else {
            // A trailing backslash cannot occur because the quoted-value
            // grammar consumes pairs, but keep it literal defensively.
            out.push('\\');
            break;
        };
        if single_quoted {
            match next {
                '\\' | '\'' => out.push(next),
                _ => {
                    out.push('\\');
                    out.push(next);
                }
            }
        } else {
            match next {
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                'a' => out.push('\u{0007}'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000c}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'v' => out.push('\u{000b}'),
                _ => {
                    out.push('\\');
                    out.push(next);
                }
            }
        }
    }
    out
}

fn read_quoted_value(reader: &mut Reader, quote: char) -> Result<String, ()> {
    let start = reader.pos;
    let start_line = reader.line;
    reader.bump(); // opening quote
    let mut raw = String::new();
    loop {
        match reader.peek() {
            Some('\\') => {
                raw.push(reader.bump().unwrap_or('\\'));
                match reader.bump() {
                    Some(next) => raw.push(next),
                    None => {
                        reader.pos = start;
                        reader.line = start_line;
                        return Err(());
                    }
                }
            }
            Some(c) if c == quote => {
                reader.bump();
                return Ok(decode_quoted_value(&raw, quote == '\''));
            }
            Some(c) => {
                raw.push(c);
                reader.bump();
            }
            None => {
                reader.pos = start;
                reader.line = start_line;
                return Err(());
            }
        }
    }
}

fn parse_unquoted_value(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut cut = None;
    'outer: for i in 0..chars.len() {
        if chars[i].is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '#' {
                cut = Some(i);
                break 'outer;
            }
        }
    }
    let end = cut.unwrap_or(chars.len());
    chars[..end]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn parse_value(reader: &mut Reader) -> Result<String, ()> {
    match reader.peek() {
        Some('\'') => read_quoted_value(reader, '\''),
        Some('"') => read_quoted_value(reader, '"'),
        Some('\n') | Some('\r') | None => Ok(String::new()),
        Some(_) => {
            let mut raw = String::new();
            while let Some(c) = reader.peek() {
                if c == '\r' || c == '\n' {
                    break;
                }
                raw.push(c);
                reader.bump();
            }
            Ok(parse_unquoted_value(&raw))
        }
    }
}

fn parse_binding(reader: &mut Reader) -> DotenvBinding {
    let start_line = reader.line;
    let mark = reader.pos;
    reader.skip_multiline_ws();
    if !reader.has_next() {
        return DotenvBinding {
            key: None,
            value: None,
            line: start_line,
            error: false,
        };
    }

    // Optional `export` prefix followed by horizontal whitespace.
    if reader.peek() == Some('e')
        && reader.peek_at(1) == Some('x')
        && reader.peek_at(2) == Some('p')
        && reader.peek_at(3) == Some('o')
        && reader.peek_at(4) == Some('r')
        && reader.peek_at(5) == Some('t')
        && reader.peek_at(6).is_some_and(is_horizontal_ws)
    {
        for _ in 0..6 {
            reader.bump();
        }
        reader.skip_horizontal_ws();
    }

    let result = (|| -> Result<DotenvBinding, ()> {
        let key = parse_key(reader)?;
        reader.skip_horizontal_ws();
        let mut value = None;
        if reader.peek() == Some('=') {
            reader.bump(); // '='
            let after_eq = reader.pos;
            reader.skip_horizontal_ws();
            let had_ws_after_eq = reader.pos > after_eq;
            if had_ws_after_eq && reader.peek() == Some('#') {
                value = Some(String::new());
            } else {
                value = Some(parse_value(reader)?);
            }
        }
        // Optional comment: horizontal whitespace then `#...` to end of line.
        reader.skip_horizontal_ws();
        if reader.peek() == Some('#') {
            while let Some(c) = reader.peek() {
                if c == '\r' || c == '\n' {
                    break;
                }
                reader.bump();
            }
        }
        if !reader.consume_line_ending() {
            return Err(());
        }
        Ok(DotenvBinding {
            key,
            value,
            line: start_line,
            error: false,
        })
    })();

    match result {
        Ok(binding) => binding,
        Err(()) => {
            // Python `parse_stream` skips the malformed line but keeps going
            // with the rest of the file. Restore to the beginning of the
            // current line if the error happened inside a value regex that
            // backtracked over newlines.
            if reader.pos < mark {
                reader.pos = mark;
            }
            reader.skip_rest_of_line();
            DotenvBinding {
                key: None,
                value: None,
                line: start_line,
                error: true,
            }
        }
    }
}

/// Parse `.env` content into bindings, mirroring python-dotenv's
/// `parse_stream` (comments/blank lines and malformed lines are included so
/// callers can report warnings, but are ignored during resolution).
pub fn parse_dotenv(content: &str) -> Vec<DotenvBinding> {
    let mut reader = Reader::new(content);
    let mut out = Vec::new();
    while reader.has_next() {
        let binding = parse_binding(&mut reader);
        let made_progress = binding.line != reader.line
            || reader.pos < reader.chars.len()
            || binding.key.is_some()
            || binding.value.is_some()
            || binding.error;
        out.push(binding);
        if !made_progress {
            break;
        }
    }
    out
}

fn interpolate(value: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
            if let Some(close_rel) = chars[i + 2..].iter().position(|c| *c == '}') {
                let close = i + 2 + close_rel;
                let inside: String = chars[i + 2..close].iter().collect();
                let (name, default) = if let Some(idx) = inside.find(':') {
                    if inside[idx + 1..].starts_with('-') {
                        (
                            inside[..idx].to_string(),
                            Some(inside[idx + 2..].to_string()),
                        )
                    } else {
                        // Not `${NAME}` or `${NAME:-default}`; leave literal.
                        out.push('$');
                        i += 1;
                        continue;
                    }
                } else {
                    (inside, None)
                };
                if let Some(v) = env(&name) {
                    out.push_str(&v);
                } else if let Some(d) = default {
                    out.push_str(&d);
                }
                i = close + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Resolve parsed bindings the way python-dotenv's `resolve_variables` does
/// (`override=False`): variables already present in `process_env` take
/// precedence both as lookups and as targets (the loader never overwrites
/// them), and `${...}` interpolation runs over every value.
pub fn resolve_dotenv(
    bindings: &[DotenvBinding],
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, Option<String>)> {
    let mut resolved: Vec<(String, Option<String>)> = Vec::new();
    for binding in bindings {
        if binding.error {
            continue;
        }
        let Some(key) = binding.key.as_ref() else {
            continue;
        };
        let value = binding.value.as_ref().map(|raw| {
            let lookup = |name: &str| -> Option<String> {
                process_env(name).or_else(|| {
                    resolved
                        .iter()
                        .rev()
                        .find(|(k, _)| k == name)
                        .and_then(|(_, v)| v.clone())
                })
            };
            interpolate(raw, &lookup)
        });
        if let Some(slot) = resolved.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            resolved.push((key.clone(), value));
        }
    }
    resolved
}

/// Find the nearest `.env` walking up from the current working directory
/// (the same discovery rule `dotenvy::dotenv()` used before).
pub fn find_dotenv_path() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        let candidate = dir.join(".env");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Load a specific `.env` file into the process environment (existing
/// environment variables are preserved), returning the resolved pairs in
/// file order.
pub fn load_dotenv_from_path(path: &Path) -> Result<Vec<(String, Option<String>)>, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let bindings = parse_dotenv(&content);
    for binding in &bindings {
        if binding.error {
            tracing::warn!(
                "python-dotenv could not parse statement starting at line {}",
                binding.line
            );
        }
    }
    let resolved = resolve_dotenv(&bindings, &|name| std::env::var(name).ok());
    for (key, value) in &resolved {
        if let Some(value) = value {
            if std::env::var(key).is_err() {
                std::env::set_var(key, value);
            }
        }
    }
    Ok(resolved)
}

/// Load the nearest `.env` file, if any.
pub fn load_dotenv() -> Result<bool, String> {
    let Some(path) = find_dotenv_path() else {
        return Ok(false);
    };
    load_dotenv_from_path(&path)?;
    Ok(true)
}

/// Parse and resolve content against an explicit environment map (test helper
/// that keeps environment mutation out of unit tests).
pub fn parse_and_resolve(
    content: &str,
    env: &HashMap<String, String>,
) -> Vec<(String, Option<String>)> {
    let bindings = parse_dotenv(content);
    resolve_dotenv(&bindings, &|name| env.get(name).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(content: &str) -> HashMap<String, Option<String>> {
        parse_and_resolve(content, &HashMap::new())
            .into_iter()
            .collect()
    }

    #[test]
    fn unquoted_spaces_cyrillic_and_bcrypt_hash_survive() {
        let content = concat!(
            "VITALS_AUTH_PASSWORD_HASH=$2a$12$exampleexampleexampleexampleexampleexampleexampleexam\n",
            "VITALS_USER_GOALS=fat loss, muscle retention, strength\n",
            "VITALS_USER_PROGRAM=recomposition\n",
            "VITALS_MCP_AGENT_TOKEN=example-mcp-agent-token-000000000000000000000000\n",
        );
        let map = pairs(content);
        assert_eq!(
            map.get("VITALS_AUTH_PASSWORD_HASH")
                .cloned()
                .flatten()
                .as_deref(),
            Some("$2a$12$exampleexampleexampleexampleexampleexampleexampleexam")
        );
        assert_eq!(
            map.get("VITALS_USER_GOALS").cloned().flatten().as_deref(),
            Some("fat loss, muscle retention, strength")
        );
        assert_eq!(
            map.get("VITALS_USER_PROGRAM").cloned().flatten().as_deref(),
            Some("recomposition")
        );
        assert_eq!(
            map.get("VITALS_MCP_AGENT_TOKEN")
                .cloned()
                .flatten()
                .as_deref(),
            Some("example-mcp-agent-token-000000000000000000000000")
        );
    }

    #[test]
    fn quotes_exports_comments_and_escapes_match_python_dotenv() {
        let content = concat!(
            "\u{feff}# comment line\n",
            "export QUOTED=\"hello\\nworld\\t!\"\n",
            "SINGLE='it\\'s \\\\ literal \\n'\n",
            "SPACED = value with spaces # trailing comment\n",
            "HASH_NO_SPACE=abc#def\n",
            "EMPTY_HASH= # comment makes empty\n",
            "EMPTY=\n",
            "BARE_KEY\n",
            "MULTILINE=\"line1\nline2\"\n",
            "BAD_AFTER_QUOTE=\"ok\" junk\n",
            "AFTER_BAD=still_loaded\n",
            "ALSO_AFTER_BAD=yes\n",
            "OPEN=\"unterminated\n",
            "FINAL_AFTER_BAD=also_loaded\n",
        );
        let bindings = parse_dotenv(content);
        assert!(
            bindings.iter().any(|b| b.error && b.line == 11),
            "{bindings:?}"
        );
        assert!(
            bindings.iter().any(|b| b.error && b.line == 14),
            "{bindings:?}"
        );
        let map = pairs(content);
        assert_eq!(map["QUOTED"].as_deref(), Some("hello\nworld\t!"));
        assert_eq!(map["SINGLE"].as_deref(), Some("it's \\ literal \\n"));
        assert_eq!(map["SPACED"].as_deref(), Some("value with spaces"));
        assert_eq!(map["HASH_NO_SPACE"].as_deref(), Some("abc#def"));
        assert_eq!(map["EMPTY_HASH"].as_deref(), Some(""));
        assert_eq!(map["EMPTY"].as_deref(), Some(""));
        assert_eq!(map["BARE_KEY"], None);
        assert_eq!(map["MULTILINE"].as_deref(), Some("line1\nline2"));
        assert_eq!(map["AFTER_BAD"].as_deref(), Some("still_loaded"));
        assert_eq!(map["ALSO_AFTER_BAD"].as_deref(), Some("yes"));
        assert_eq!(map["FINAL_AFTER_BAD"].as_deref(), Some("also_loaded"));
    }

    #[test]
    fn variable_interpolation_only_expands_braced_names() {
        let content = concat!(
            "BASE=https://example.test\n",
            "URL=${BASE}/api\n",
            "MISSING=${NOPE:-fallback}\n",
            "LITERAL=$BASE/$2a$12$hash\n",
            "CHAINED=${URL}?x=${BASE}\n",
        );
        let map = pairs(content);
        assert_eq!(map["URL"].as_deref(), Some("https://example.test/api"));
        assert_eq!(map["MISSING"].as_deref(), Some("fallback"));
        assert_eq!(map["LITERAL"].as_deref(), Some("$BASE/$2a$12$hash"));
        assert_eq!(
            map["CHAINED"].as_deref(),
            Some("https://example.test/api?x=https://example.test")
        );

        let mut env = HashMap::new();
        env.insert("BASE".to_string(), "from-process".to_string());
        let with_env: HashMap<String, Option<String>> =
            parse_and_resolve(content, &env).into_iter().collect();
        assert_eq!(with_env["URL"].as_deref(), Some("from-process/api"));
        // Process env wins during resolution but the resolved `.env` pair is
        // still reported (the runtime loader skips overwriting it).
        assert_eq!(with_env["BASE"].as_deref(), Some("https://example.test"));
    }

    #[test]
    fn load_dotenv_from_path_does_not_override_existing_env() {
        let dir = std::env::temp_dir().join(format!(
            "vitals-dotenv-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".env");
        let key_existing = "VITALS_DOTENV_TEST_EXISTING_7f2a";
        let key_fresh = "VITALS_DOTENV_TEST_FRESH_7f2a";
        std::env::remove_var(key_fresh);
        std::env::set_var(key_existing, "existing");
        std::fs::write(
            &path,
            format!(
                "{key_existing}=from-file\n{key_fresh}=значение с пробелами\nHASH=$2b$10$abcdef\n"
            ),
        )
        .unwrap();
        let resolved = load_dotenv_from_path(&path).unwrap();
        assert_eq!(std::env::var(key_existing).unwrap(), "existing");
        assert_eq!(std::env::var(key_fresh).unwrap(), "значение с пробелами");
        let hash = resolved
            .iter()
            .find(|(k, _)| k == "HASH")
            .and_then(|(_, v)| v.clone());
        assert_eq!(hash.as_deref(), Some("$2b$10$abcdef"));
        std::env::remove_var(key_fresh);
        std::env::remove_var(key_existing);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
