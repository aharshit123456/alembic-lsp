# Alembic LSP

A language server for [Alembic](https://alembic.sqlalchemy.org) migration files, with a [Zed](https://zed.dev) extension. Open any migration and it checks the whole revision graph of that folder as you edit.

| Feature | What you see |
|---|---|
| Duplicate revisions | An error on every file that uses the same `revision` id. |
| Missing parents | An error when `down_revision` (or `depends_on`) names a revision that doesn't exist. |
| Multiple heads | A warning on each head, e.g. after two branches both added a migration on the same parent. Skipped when `branch_labels` says the branches are intentional. |
| One-click fix | "Point down_revision at head `X`" re-parents the open migration onto the other head and updates the docstring's `Revises:` line too. |
| Stale docstrings | A note when the open file's "Revision ID:" / "Revises:" lines disagree with the code (common after renumbering). |
| Navigation | Go to definition on a `down_revision` jumps to the parent; find references on a `revision` lists its children. |
| Hover | Message, file, parents and children of any revision id. |
| Inlay hints | `head`, `base` or `N children` after `revision`, and the parent's file name after `down_revision`. |
| Completion | Revision ids inside `down_revision` and `depends_on` strings, heads first. |

It understands plain and type-annotated assignments (`revision: str = "abc"`), merge tuples split over several lines, and ignores anything inside docstrings and SQL strings. Nothing is scanned until you open a migration; then only that folder is read, and files are re-read when they change on disk.

## Install in Zed

Search for **Alembic LSP** on the Extensions page. The extension downloads the server from this repo's releases the first time you open a Python file. Inlay hints need `"inlay_hints": { "enabled": true }` in Zed's settings.

To use your own build, put `alembic-lsp` on your `PATH`, or set:

```jsonc
{ "lsp": { "alembic-lsp": { "binary": { "path": "/path/to/alembic-lsp" } } } }
```

## Development

```sh
cargo test --manifest-path server/Cargo.toml
cargo build --release --manifest-path server/Cargo.toml
# Read-only check against a real project:
python3 scripts/smoke_test.py server/target/release/alembic-lsp path/to/alembic/versions/<latest>.py
# Adds and removes three broken migrations next to the file, so only use it on a copy:
python3 scripts/smoke_test.py server/target/release/alembic-lsp copy/of/versions/<latest>.py --add-conflicts
```

To try the extension in Zed, run **zed: install dev extension** and pick this folder.

| Path | What |
|---|---|
| `server/src/migration.rs` | Reads one migration file. |
| `server/src/graph.rs` | Builds the folder's revision graph and finds problems. |
| `server/src/main.rs` | The language server protocol: diagnostics, hover, navigation, hints, fixes, completion. |
| `src/lib.rs` | The Zed extension: finds or downloads the server. |
| `.github/workflows/release.yml` | Tag `v*` to build the server for macOS, Linux and Windows and attach it to a release. |

## License

MIT
