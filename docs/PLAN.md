# Kdiff4 Improvement Plan

Status: planned backlog. This document captures the remaining improvement findings beyond the features already landed (multi-language tree-sitter support, lightweight syntax highlighting, asynchronous cancelable host jobs with progress, lazy background character-level diffs, row layout and alignment-gutter caching, and event-driven single-instance IPC). For the dedicated folder compare and merge design, see `docs/FOLDER_COMPARE_PLAN.md`.

---

## 1. Encoding Detection, Non-UTF-8 Preservation, and Binary File Handling

- **Automatic encoding detection and round-trip preservation** (`crates/kdiff4-core/src/text.rs`, `crates/kdiff4-protocol/src/messages.rs`):
  - Wire `chardetng` and `encoding_rs` (already declared in `crates/kdiff4-core/Cargo.toml`) to detect UTF-16 LE/BE, UTF-8 with/without BOM, and legacy single-byte/CJK encodings instead of decoding everything through `String::from_utf8_lossy`.
  - Track each source document's encoding and BOM metadata in `DocumentText` and preserve A's encoding and BOM when saving D.
  - Detect lossy re-encoding before writing D and surface a protocol notice/warning before overwriting.
- **Binary file detection and view** (`crates/kdiff4-core/src/text.rs`, `crates/kdiff4-core/src/session.rs`, `crates/kdiff4-gui/src/panes.rs`):
  - Detect NUL bytes in the initial chunk of a file so binary files are never corrupted by lossy UTF-8 replacement or merged as text.
  - Use `ComparisonEngine::compare_binary` (already defined on the trait) and display a dedicated binary comparison summary (file sizes, equality, first differing byte offset) in the GUI.

---

## 2. Engine Configuration (`config.toml`), Line Normalization, and CLI Compatibility

- **Engine configuration file (`config.toml`)** (`crates/kdiff4-core`):
  - Wire `toml` and `dirs` (already declared in `crates/kdiff4-core/Cargo.toml`) to load and save per-user `config.toml` atomically with `.bak` recovery for broken files, matching `gui.toml`.
  - Support engine selection (`engine` key), whitespace-conflict auto-resolve defaults, and `.orig` backup creation (`save.create_bak_files`) on save.
- **Line-level ignore rules in the normalizer** (`crates/kdiff4-core/src/normalizer.rs`):
  - Implement kdiff3-compatible line normalization options (ignore numbers, ignore C/C++ comments, ignore case, ignore whitespace/EOL differences, preprocessor/line-matching commands) when building comparison tokens so diffs ignore configured noise across every comparison engine.
- **Remaining kdiff3 CLI options** (`src/main.rs`):
  - Implement `--auto` / `--noauto` (headless auto-merge and save when no conflicts remain, falling back to GUI when unresolved conflicts exist), `-m` / `--merge`, `--cs KEY=VALUE`, `--config FILE`, `--confighelp`, and the ignorable compatibility flags (`-u`, `--query`, `--html`, `--abort`) documented in `docs/ARCHITECTURE.md`.
- **3-way B-vs-C alignment** (`crates/kdiff4-core/src/builtin_engine.rs`):
  - Monotonic B-vs-C alignment inside combined conflict regions is now enabled by default in the built-in engine. Only exposing an optional `ComparisonOptions::align_b_with_c` toggle (kdiff3 `Diff3AlignBC`) remains if needed.

---

## 3. Merge & Comparison Capabilities

- **Region splitting** (`crates/kdiff4-core/src/merge.rs`, `crates/kdiff4-core/src/session.rs`, `crates/kdiff4-gui/src/app.rs`):
  - Add `Command::SplitRegion` to split a conflict or diff region at a chosen row so users can take different sides for parts of a single hunk without hand-editing.
- **Session files (`.kd4`) and update-restart state preservation** (`crates/kdiff4-core`, `src/instance.rs`):
  - Support saving and reopening `.kd4` session files carrying source snapshots (detached sources), choices, manual alignments, and D edits.
  - Extend update handoff (`handoff.json`) to preserve unsaved merge choices and edits in D across in-place update restarts instead of discarding them.
- **Full folder compare and merge & large directory-diff guard** (`docs/FOLDER_COMPARE_PLAN.md`, `src/dir_diff.rs`):
  - Implement the full folder comparison and merge tree described in `docs/FOLDER_COMPARE_PLAN.md`.
  - Until the folder tree view lands, guard `dir_diff::collect_pairs` (e.g. `git difftool -d` on huge trees) with a configurable tab-count warning/limit so comparing hundreds of changed files does not spawn hundreds of simultaneous tabs and host threads.

---

## 4. GUI & Editor Polish

- **Drag-and-drop files**: Accept dropped files (`ctx.input(|i| i.raw.dropped_files)`) onto the main window, Open dialog, and individual pane headers to open comparisons or reload a single source pane.
- **External file-change detection**: Watch open source files (or check mtime/size on window focus) and show a non-intrusive reload banner when A, B, or C changes on disk.
- **IME composition support in D**: Handle `egui::Event::Ime` (`Enabled`, `Preedit`, `Commit`, `Disabled`) in `crates/kdiff4-gui/src/app.rs` and render composition underlines in `crates/kdiff4-gui/src/text_view.rs` for CJK and dead-key input.
- **Resizable source pane columns**: Allow dragging vertical splitters between A, B, and C panes (matching the existing vertical splitter above D) with double-click to reset to equal widths.
- **Configurable visual tab-stop width**: Expand `\t` characters to configurable tab stops during rendering and cursor column hit-testing in `crates/kdiff4-gui/src/text_view.rs` instead of relying on font default tab width.
- **Recent files and comparisons history**: Store recently opened comparisons in `gui.toml` and expose them in the File menu and Open dialog.
- **Additional kdiff3 workflow ergonomics**: Add `AutoAdvance` / `AutoAdvanceDelay` (automatically jump to the next conflict after resolving one), `EscapeKeyQuits`, and customizable keyboard shortcuts in `gui.toml` and `crates/kdiff4-gui/src/shortcuts_dialog.rs`.

---

## 5. Security, CI, and Distribution

- **Release checksums and verification** (`.github/workflows/release.yml`, `crates/kdiff4-gui/src/self_update.rs`, `scripts/install.sh`, `scripts/install.ps1`):
  - Generate and publish a `SHA256SUMS` asset in `.github/workflows/release.yml`.
  - Verify the downloaded binary's SHA-256 digest in `self_update.rs`, `scripts/install.sh`, and `scripts/install.ps1` before replacing the executable, and consider signed checksums or Sigstore/minisign verification.
- **Continuous Integration workflow** (`.github/workflows/ci.yml`):
  - Add a dedicated workflow running `cargo test --workspace --locked`, installer script tests, and cross-platform builds on pushes and pull requests to `master` instead of testing only on tagged releases.
  - Update the stale header comment in `.github/workflows/release.yml` (it currently mentions creating a draft release, whereas `gh release create` publishes directly).
- **Additional release architectures** (`.github/workflows/release.yml`, `crates/kdiff4-gui/src/update_check.rs`, `scripts/install.sh`, `scripts/install.ps1`):
  - Add `kdiff4-linux-aarch64` and `kdiff4-windows-aarch64.exe` release builds to match ARM64 Linux and Windows machines.

---

## 6. Codebase Maintainability

- **Decompose `crates/kdiff4-gui/src/app.rs`**: Split the ~8,200-line `app.rs` into focused submodules (for example tab lifecycle/handoff, keyboard/menu dispatch, status bar/toolbar, merge/edit actions, and protocol message handling) to speed up navigation, code review, and incremental edits.
- **Keep dependencies lean**: Wire `encoding_rs`, `chardetng`, `toml`, and `dirs` in `crates/kdiff4-core/Cargo.toml` as sections 1 and 2 land, or temporarily trim any dependency that remains unused across releases.
