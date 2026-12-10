//! The revision graph of one migrations folder, and the problems in it.

use std::collections::HashMap;
use std::path::PathBuf;

use lsp_types::{Diagnostic, DiagnosticSeverity, Range};

use crate::migration::Migration;

pub struct File {
    pub path: PathBuf,
    pub migration: Migration,
}

impl File {
    pub fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn revision(&self) -> Option<&str> {
        self.migration.revision.as_ref().map(|r| r.value.as_str())
    }
}

pub struct Graph {
    pub files: Vec<File>,
    /// Revision id -> files defining it (more than one is a conflict).
    pub defined_by: HashMap<String, Vec<usize>>,
    /// Revision id -> files whose down_revision points at it.
    pub children: HashMap<String, Vec<usize>>,
    /// Files nothing points at, in file-name order.
    pub heads: Vec<usize>,
    /// Some migration sets branch_labels, so several heads are intentional.
    pub labelled: bool,
}

impl Graph {
    /// Builds the graph from the folder's files. Files without both `revision` and
    /// `down_revision` aren't migrations and are ignored.
    pub fn new(mut files: Vec<File>) -> Graph {
        files.retain(|f| f.migration.revision.is_some() && f.migration.has_down_revision);
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut defined_by: HashMap<String, Vec<usize>> = HashMap::new();
        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            defined_by.entry(f.revision().unwrap_or_default().to_string()).or_default().push(i);
            for p in &f.migration.parents {
                children.entry(p.value.clone()).or_default().push(i);
            }
        }
        let heads = (0..files.len())
            .filter(|&i| !children.contains_key(files[i].revision().unwrap_or_default()))
            .collect();
        let labelled = files.iter().any(|f| f.migration.labelled);
        Graph { files, defined_by, children, heads, labelled }
    }

    pub fn index_of(&self, path: &std::path::Path) -> Option<usize> {
        self.files.iter().position(|f| f.path == path)
    }

    pub fn is_head(&self, i: usize) -> bool {
        self.heads.contains(&i)
    }

    /// More than one head and nothing says that's on purpose.
    pub fn has_conflicting_heads(&self) -> bool {
        self.heads.len() > 1 && !self.labelled
    }

    /// The file defining `revision`, if exactly one does.
    pub fn file_for(&self, revision: &str) -> Option<&File> {
        match self.defined_by.get(revision).map(Vec::as_slice) {
            Some([i]) => Some(&self.files[*i]),
            _ => None,
        }
    }

    /// Problems in file `i`. Docstring mismatches are only reported when `check_docstring`
    /// is set (for files open in the editor), since old renumbered migrations often have them.
    pub fn diagnostics(&self, i: usize, check_docstring: bool) -> Vec<Diagnostic> {
        let f = &self.files[i];
        let m = &f.migration;
        let mut out = Vec::new();
        let mut add = |range: Range, severity, message: String| {
            out.push(Diagnostic {
                range,
                severity: Some(severity),
                source: Some("alembic-lsp".into()),
                message,
                ..Default::default()
            })
        };
        let Some(rev) = &m.revision else { return out };

        let others: Vec<String> = self.defined_by[&rev.value]
            .iter()
            .filter(|&&j| j != i)
            .map(|&j| self.files[j].name())
            .collect();
        if !others.is_empty() {
            add(rev.range, DiagnosticSeverity::ERROR, format!("revision `{}` is also used by {}", rev.value, others.join(", ")));
        }

        for p in &m.parents {
            if p.value == rev.value {
                add(p.range, DiagnosticSeverity::ERROR, "a migration can't be its own parent".into());
            } else if !self.defined_by.contains_key(&p.value) {
                add(p.range, DiagnosticSeverity::ERROR, format!("no migration in this folder has revision `{}`", p.value));
            }
        }
        for d in &m.depends_on {
            if !self.defined_by.contains_key(&d.value) {
                add(d.range, DiagnosticSeverity::WARNING, format!("depends_on `{}` isn't a revision in this folder", d.value));
            }
        }

        if self.has_conflicting_heads() && self.is_head(i) {
            let others: Vec<String> = self
                .heads
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| format!("`{}` ({})", self.files[j].revision().unwrap_or_default(), self.files[j].name()))
                .collect();
            add(
                rev.range,
                DiagnosticSeverity::WARNING,
                format!(
                    "multiple heads: this and {}. Point one at the other (quick fix), or run `alembic merge heads`",
                    others.join(", ")
                ),
            );
        }

        if !check_docstring {
            return out;
        }
        if let Some((header, range)) = &m.header_revision
            && !header.is_empty()
            && header != &rev.value
        {
            add(*range, DiagnosticSeverity::INFORMATION, format!("docstring says `{header}`, but revision is `{}`", rev.value));
        }
        if let Some((header, range)) = &m.header_revises {
            let actual: Vec<&str> = m.parents.iter().map(|p| p.value.as_str()).collect();
            let listed: Vec<&str> = header.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            if !actual.is_empty() && !listed.is_empty() && listed != actual {
                add(
                    *range,
                    DiagnosticSeverity::INFORMATION,
                    format!("docstring says Revises `{header}`, but down_revision is `{}`", actual.join(", ")),
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::parse;

    fn graph(files: &[(&str, &str)]) -> Graph {
        Graph::new(
            files
                .iter()
                .map(|(name, src)| File { path: PathBuf::from(format!("/v/{name}")), migration: parse(src) })
                .collect(),
        )
    }

    fn mig(rev: &str, down: &str) -> String {
        format!("\"\"\"msg\n\nRevision ID: {rev}\nRevises: {down}\n\"\"\"\nrevision = '{rev}'\ndown_revision = {}\n", if down == "None" { "None".to_string() } else { format!("'{down}'") })
    }

    fn messages(g: &Graph, name: &str) -> Vec<String> {
        let i = g.files.iter().position(|f| f.name() == name).unwrap();
        g.diagnostics(i, true).into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn healthy_chain_has_no_problems() {
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("c.py", &mig("003", "002"))]);
        assert_eq!(g.heads.len(), 1);
        for f in ["a.py", "b.py", "c.py"] {
            assert!(messages(&g, f).is_empty(), "{f}: {:?}", messages(&g, f));
        }
    }

    #[test]
    fn two_new_migrations_on_the_same_parent() {
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("c.py", &mig("harshit_21", "001"))]);
        assert_eq!(g.heads.len(), 2);
        assert!(messages(&g, "b.py")[0].starts_with("multiple heads: this and `harshit_21` (c.py)"));
        assert!(messages(&g, "c.py")[0].starts_with("multiple heads: this and `002` (b.py)"));
        assert!(messages(&g, "a.py").is_empty());
    }

    #[test]
    fn duplicate_and_unknown() {
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("b2.py", &mig("002", "999"))]);
        let b2 = messages(&g, "b2.py");
        assert!(b2.iter().any(|m| m == "revision `002` is also used by b.py"));
        assert!(b2.iter().any(|m| m == "no migration in this folder has revision `999`"));
    }

    #[test]
    fn header_mismatch() {
        let src = "\"\"\"msg\n\nRevision ID: 003\nRevises: 001\n\"\"\"\nrevision = '003'\ndown_revision = '002'\n";
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("c.py", src)]);
        assert_eq!(messages(&g, "c.py"), ["docstring says Revises `001`, but down_revision is `002`"]);
        let i = g.files.iter().position(|f| f.name() == "c.py").unwrap();
        assert!(g.diagnostics(i, false).is_empty());
        let empty = "\"\"\"msg\n\nRevises:\n\"\"\"\nrevision = '003'\ndown_revision = '002'\n";
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("c.py", empty)]);
        assert!(messages(&g, "c.py").is_empty());
    }

    #[test]
    fn labelled_branches_are_allowed() {
        let labelled = "revision = 'x1'\ndown_revision = '001'\nbranch_labels = ('reports',)\n";
        let g = graph(&[("a.py", &mig("001", "None")), ("b.py", &mig("002", "001")), ("x.py", labelled)]);
        assert_eq!(g.heads.len(), 2);
        assert!(messages(&g, "b.py").is_empty());
    }
}
