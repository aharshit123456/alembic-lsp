//! Reads one Alembic migration file: its revision, its parents, and the
//! "Revision ID:" / "Revises:" lines Alembic writes into the docstring.
//!
//! Only module-level assignments count, and lines inside triple-quoted strings
//! are skipped, so SQL and docstrings that mention `down_revision` are ignored.

use lsp_types::{Position, Range};

/// A quoted string in the source, with the range of its contents (inside the quotes).
#[derive(Debug, Clone, PartialEq)]
pub struct Literal {
    pub value: String,
    pub range: Range,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Migration {
    pub revision: Option<Literal>,
    /// Whether a module-level `down_revision` assignment exists (even `= None`).
    pub has_down_revision: bool,
    /// `down_revision`: empty for a base migration (None), two or more for a merge.
    pub parents: Vec<Literal>,
    pub depends_on: Vec<Literal>,
    /// True when `branch_labels` is set, meaning extra heads are intentional.
    pub labelled: bool,
    /// First line of the module docstring (the migration message).
    pub message: Option<String>,
    /// Value of the docstring's "Revision ID:" line, with its range.
    pub header_revision: Option<(String, Range)>,
    /// Value of the docstring's "Revises:" line, with its range.
    pub header_revises: Option<(String, Range)>,
}

fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Byte ranges of `"..."` / `'...'` strings on a line (no escapes needed for revision ids).
fn string_literals(line: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => break,
            q @ (b'"' | b'\'') => match line[i + 1..].find(q as char) {
                Some(len) => {
                    out.push((i + 1, i + 1 + len));
                    i += len + 2;
                }
                None => break,
            },
            _ => i += 1,
        }
    }
    out
}

/// For `name: Annotation = value` or `name = value` at column 0, returns the name and
/// the byte offset where the value starts.
fn assignment(line: &str) -> Option<(&str, usize)> {
    let name_end = line.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    let name = &line[..name_end];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let rest = &line[name_end..];
    let trimmed = rest.trim_start();
    // `name: Annotation = value` or `name = value`, but not a comparison like `name == value`.
    if !(trimmed.starts_with(':') || (trimmed.starts_with('=') && !trimmed.starts_with("=="))) {
        return None;
    }
    let eq = rest.find('=')?;
    Some((name, name_end + eq + 1))
}

/// Tracks whether we're inside a triple-quoted string across lines.
#[derive(Default)]
struct TripleQuotes {
    open: Option<&'static str>,
}

impl TripleQuotes {
    /// Updates the state for `line`; returns whether the line *started* inside a string.
    fn advance(&mut self, line: &str) -> bool {
        let started_inside = self.open.is_some();
        let mut rest = line;
        loop {
            match self.open {
                Some(delim) => match rest.find(delim) {
                    Some(i) => {
                        rest = &rest[i + 3..];
                        self.open = None;
                    }
                    None => break,
                },
                None => {
                    let next = ["\"\"\"", "'''"]
                        .into_iter()
                        .filter_map(|d| rest.find(d).map(|i| (i, d)))
                        .min_by_key(|(i, _)| *i);
                    match next {
                        Some((i, d)) if !rest[..i].contains('#') => {
                            rest = &rest[i + 3..];
                            self.open = Some(d);
                        }
                        _ => break,
                    }
                }
            }
        }
        started_inside
    }
}

pub fn parse(text: &str) -> Migration {
    let lines: Vec<&str> = text.lines().collect();
    let mut m = Migration::default();
    let mut quotes = TripleQuotes::default();
    let mut seen_docstring = false;
    let mut in_module_docstring = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let line_no = i as u32;
        let inside = quotes.advance(line);

        if inside {
            if in_module_docstring {
                for (prefix, slot) in [("Revision ID:", &mut m.header_revision), ("Revises:", &mut m.header_revises)] {
                    if let Some(rest) = line.trim_start().strip_prefix(prefix) {
                        let value = rest.trim();
                        let start = line.find(value).unwrap_or(line.len());
                        let range = Range::new(
                            Position::new(line_no, utf16_len(&line[..start])),
                            Position::new(line_no, utf16_len(&line[..start + value.len()])),
                        );
                        *slot = Some((value.to_string(), range));
                    }
                }
            }
            in_module_docstring &= quotes.open.is_some();
            i += 1;
            continue;
        }

        // The first statement being a string starts the module docstring.
        let trimmed = line.trim_start();
        if !seen_docstring && (trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''")) {
            seen_docstring = true;
            let first = trimmed[3..].split("\"\"\"").next().unwrap_or("");
            let first = first.split("'''").next().unwrap_or("").trim();
            if !first.is_empty() {
                m.message = Some(first.to_string());
            } else if let Some(next) = lines.get(i + 1) {
                m.message = Some(next.trim().to_string()).filter(|s| !s.is_empty());
            }
            in_module_docstring = quotes.open.is_some();
            i += 1;
            continue;
        }
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            seen_docstring = true;
        }

        if let Some((name, value_start)) = assignment(line)
            && matches!(name, "revision" | "down_revision" | "depends_on" | "branch_labels") {
                // Collect the value, following open brackets onto later lines.
                let mut literals = Vec::new();
                let mut depth = 0i32;
                let mut j = i;
                let mut from = value_start;
                let mut value_text = String::new();
                loop {
                    let l = lines[j];
                    let code = &l[from..];
                    let code = &code[..code.find('#').unwrap_or(code.len())];
                    value_text.push_str(code);
                    depth += code.matches(['(', '[']).count() as i32 - code.matches([')', ']']).count() as i32;
                    for (s, e) in string_literals(&l[from..]) {
                        let (s, e) = (s + from, e + from);
                        literals.push(Literal {
                            value: l[s..e].to_string(),
                            range: Range::new(
                                Position::new(j as u32, utf16_len(&l[..s])),
                                Position::new(j as u32, utf16_len(&l[..e])),
                            ),
                        });
                    }
                    if depth <= 0 || j + 1 >= lines.len() {
                        break;
                    }
                    j += 1;
                    from = 0;
                }
                match name {
                    "revision" => m.revision = literals.into_iter().next(),
                    "down_revision" => {
                        m.parents = literals;
                        m.has_down_revision = true;
                    }
                    "depends_on" => m.depends_on = literals,
                    _ => m.labelled = value_text.trim() != "None" && !literals.is_empty(),
                }
                i = j + 1;
                continue;
            }
        i += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPED: &str = r#""""anonymous_user_links: which session became which customer

Revision ID: harshit_20
Revises: harshit_19
Create Date: 2026-12-04

Mentions down_revision='nope' in prose, which must be ignored.
"""
from typing import Sequence, Union

from alembic import op

revision: str = 'harshit_20'
down_revision: Union[str, None] = 'harshit_19'
branch_labels: Union[str, Sequence[str], None] = None
depends_on: Union[str, Sequence[str], None] = None


def upgrade() -> None:
    op.execute(
        """
revision = 'fake_inside_sql'
        """
    )
"#;

    const MERGE: &str = r#""""merge heads

Revision ID: 071
Revises: 070, 036_maintenance_alerts
"""
revision = "071"
down_revision: Union[str, None] = (
    '070',
    '036_maintenance_alerts',  # trailing comment
)
branch_labels = None
"#;

    #[test]
    fn typed_assignments_and_header() {
        let m = parse(TYPED);
        let rev = m.revision.unwrap();
        assert_eq!(rev.value, "harshit_20");
        assert_eq!(rev.range.start.line, 12);
        let line = TYPED.lines().nth(12).unwrap();
        assert_eq!(&line[rev.range.start.character as usize..rev.range.end.character as usize], "harshit_20");
        assert_eq!(m.parents.iter().map(|l| l.value.as_str()).collect::<Vec<_>>(), ["harshit_19"]);
        assert!(m.depends_on.is_empty());
        assert!(!m.labelled);
        assert_eq!(m.message.as_deref(), Some("anonymous_user_links: which session became which customer"));
        assert_eq!(m.header_revision.unwrap().0, "harshit_20");
        assert_eq!(m.header_revises.unwrap().0, "harshit_19");
    }

    #[test]
    fn multi_line_merge_tuple() {
        let m = parse(MERGE);
        assert_eq!(m.revision.unwrap().value, "071");
        let parents: Vec<_> = m.parents.iter().map(|l| (l.value.as_str(), l.range.start.line)).collect();
        assert_eq!(parents, [("070", 7), ("036_maintenance_alerts", 8)]);
        assert_eq!(m.message.as_deref(), Some("merge heads"));
    }

    #[test]
    fn base_and_labels() {
        let m = parse("revision = '001'\ndown_revision = None\nbranch_labels = ('core',)\n");
        assert!(m.parents.is_empty());
        assert!(m.labelled);
        assert_eq!(m.message, None);
    }

    #[test]
    fn not_a_migration() {
        let m = parse("import os\n\ndef revision():\n    return 1\n");
        assert_eq!(m.revision, None);
        let m = parse("revision = 'abc'\n");
        assert!(!m.has_down_revision);
    }
}
