# Deviations from kdiff3

Reference: kdiff3 at `../kdiff3`, HEAD `33e56f0c`, v1.14.70. Anything not listed here should behave like kdiff3.

## Fixed kdiff3 bugs

The owner decides which kdiff3 bugs get fixed. When you find one while porting, port kdiff3's behavior, report the bug to the owner, and leave it unfixed until they approve. When a fix is approved, add a row here in the same change as the fix:

| # | Area | kdiff3 behavior | Kdiff4 behavior | Reference | Test |
|---|---|---|---|---|---|
| 1 | Character diff | A short match (fewer than 4 characters) between two changes is merged into the change after it only in the first step of the line diff, so a replaced word is marked in fragments (`quantity` against `count + tax` as `q[u]a[nt]i[t]y`) | Every short match is merged except the first step's, and that one only when another match is long, like kdiff3 0.9.98, so a replaced word is marked whole | `diff.cpp`, `DiffList::optimize`: commit `92b1326e` turned `dli == begin()` into `index > 0` | `fine_diff::tests::short_matches_inside_a_change_are_merged_into_it` |
| 2 | Character diff | A change can start with a character both lines have at the same place, because the match search pulls it back into the change: the space after the `=` of `let total = cost * quantity;` and `let total = price * count + tax;` is marked in both | When the lines have a long match, a change starts at its first differing character, so that space is not marked | `diff.cpp`, `DiffList::calcDiff`, the step that goes back over equal characters | `fine_diff::tests::a_change_does_not_start_with_the_space_both_lines_have_there` |

- Reference: kdiff3 file and function, or bug report URL.
- Test: name of the regression test that pins the fixed behavior.

## Intentional differences

### Dropped features

- Explorer/Dolphin/KIO integration.
- Translations (English only).
- Word wrap.
- Preprocessor and line-matching preprocessor commands.
- Auto-merge of VCS history and keyword blocks.
- Directory compare and merge: deferred to v1.1 (optional).

### Added features

- Tab indentation in D can auto-detect tabs or spaces and their indentation width from the merge output by default. The status bar can override indentation for the current merge. KDiff3 uses its explicit ReplaceTabs and TabSize settings and also applies its tab size to pane rendering.
- Tab on a selection in D that spans lines indents each line it touches, except empty ones, by one level, and Shift+Tab outdents the selected lines, or the caret's line, by one level; the selection stays on the moved text. kdiff3 replaces any selection with the tab and ignores Shift+Tab (`MergeResultWindow::keyPressEvent`, `Qt::Key_Backtab`).

- Document tabs (see GUI in `ARCHITECTURE.md`): File → Open and subsequent command-line invocations add independent comparisons and merges to the same window. Tabs occupy equal slots, with a curved outline connecting the active tab to the separator above the panes. Long names scroll on hover, and tabs have × close buttons. Drag a tab or use Alt+Shift+Left and Alt+Shift+Right to reorder it. Tabs to the right of a closed tab slide into the gap. The last tab closes with the main window. Alt+Left and Alt+Right (and Ctrl+Shift+Tab and Ctrl+Tab) switch tabs, stopping at the first and last tab by default (`view.stop_at_tab_ends`), Alt+O switches between a C/C++ source tab and its related header tab (which are placed beside each other on open, source first and header second; noop when no related tab is open), and Ctrl+Shift+T reopens the most recently closed tab. Ctrl+T and File → Open open the owned Open dialog over the main window. Launching without arguments starts or activates the main window with that Open dialog in front of it (or restores the previous run's app-opened tabs when `view.restore_tabs`, off by default, is enabled and no window is running); closing the dialog leaves the main window open with a clean empty workspace so Settings and menus remain reachable. kdiff3 opens a separate comparison window for each invocation.
- Splitting a region into smaller regions (see Splitting regions in `ARCHITECTURE.md`). kdiff3 cannot split its merge blocks.
- Session files (`.kd4`, see Session file in `ARCHITECTURE.md`), not implemented yet: a partially resolved merge can be saved with its source documents and continued later or on another computer. kdiff3 has no session files.
- Pluggable comparison engines (see Comparison engine in `ARCHITECTURE.md`). kdiff3 has one built-in algorithm.
- Folding (see Folding in `ARCHITECTURE.md`): functions, types and blocks, or indented lines in languages without a parser, fold in each pane on its own, VS Code style. kdiff3 has no folding.
- Sticky headers (see Sticky headers in `ARCHITECTURE.md`): each scrolled pane pins real opening declaration lines of enclosing namespaces/modules, types, functions, methods, lambdas and control-flow blocks (or indented blocks in non-parsed languages) at its top with line numbers, syntax highlighting, smooth push-up and click-to-jump; enabled by default with up to 3 lines (`view.show_sticky_headers`, `view.sticky_header_lines`). kdiff3 has none.
- Independent scrolling (setting `independent_scroll`, see Scrolling in `ARCHITECTURE.md`): the panes can scroll on their own, and line up again with the last focused pane when synced. kdiff3's panes always scroll together.
- Void space in the output pane: D can line up with A, B and C, padded with void rows, and scroll with them. kdiff3's merge pane always has just its own lines.
- Updates (see Updates in `ARCHITECTURE.md`): the program checks GitHub for a newer release, shows its notes, and can replace its own executable and restart, handing off all open tabs (including CLI merge and diff tabs) and keeping waiting CLI launchers connected across the restart. kdiff3 has no update check.
- The About window includes build commit, target, profile, enabled Cargo features, and a manual update check button, in addition to the version and license. All informational text is selectable; a button copies the complete build information and a separate Repository row links to `https://github.com/xahon/kdiff4` in the default browser.
- A comparison without an output shows the place of the current difference and the number of differences in the bottom bar, as `2 / 5`.
- Horizontal scrolling is shared by A, B, C and D as in kdiff3, but each pane keeps its own horizontal scroll bar instead of one bar below them all, and View → Independent Scroll lets every pane scroll sideways on its own too.
- The Settings window has a search field: while it holds text, the sections of every tab that have a setting with all of its words are shown together. kdiff3's settings dialog has no search.
- Find is a bar at the top right of the panes with match case, whole word and regular expression toggles, highlights every match and counts them. It searches the pane with the caret, or with its All toggle every pane: Next then goes through a pane's matches and on into the next pane, as kdiff3's Find Next does through the panes checked in its Find dialog. There are no per-pane checkboxes: the search covers one pane or all of them.
- Replace (Ctrl+H) adds a replace row to the find bar that replaces matches in D, one at a time or all at once as a single undo step, with `$1` and `${name}` groups for regular expressions. kdiff3 has no replace.
- Errors and status messages are kept in a Messages window (View → Messages...), and the status bar counts the errors not yet seen there. kdiff3 shows an error in a message box and keeps no list.
- Go to Line (Ctrl+G) is a bar at the top right of the panes, takes `line` or `line:column`, and puts the caret on that line of the document in the pane with the caret. kdiff3 asks in a dialog and scrolls all panes to that row of the comparison, which is not the line of any one document once the documents differ, and leaves the caret where it was. kdiff3's second shortcut, Ctrl+L, is not bound.
- Pane headers name the role of their document (Base, Local, Remote, Left, Right, Output), show the end of a path that is too long instead of its start, and have a context menu that copies the path or the file name and reveals the file in the file manager. File → Swap Sides exchanges A and B, or B and C of three documents, and compares again. kdiff3 has none of these; its headers name only A, as "A (Base)" in a three-way comparison.
- Merge actions where the conflict is: toolbar buttons go to the previous and next conflict and toggle A, B and C for the region with the caret; the context menu of every pane chooses for the region under the pointer, and D's also has Cut, Paste, Undo and Redo; the gutter blocks of the source panes have Accept Buttons that toggle the pane's document for their region. kdiff3 offers choosing in its toolbar and in the context menu of the output pane only.
- Command palette and Keyboard Shortcuts window (see GUI in `ARCHITECTURE.md`): Ctrl+Shift+A opens a searchable list of every command, with its shortcut and whether it can run now, and runs the picked one; F1 opens a window that lists every shortcut with a filter. kdiff3 has the KDE shortcut configuration dialog and no command palette. Kdiff4's shortcuts are fixed.
- Start menu shortcut (see Start menu shortcut in `ARCHITECTURE.md`): on Windows, Settings → Add to Start Menu adds the running executable to the current user's Start menu. kdiff3 leaves that to its installer.
- Previous and Next Difference can also stop at the first region of every applied manual alignment (setting `alignment_stops`), and the alignment marks have a configurable color (`alignment_color`, cyan by default). kdiff3 has neither.
- Heuristics Alignment (see Heuristics Alignment in `ARCHITECTURE.md`): Ctrl+J finds the functions, methods and types of C, C++, CUDA, Rust, Python, JavaScript, TypeScript, Go, Java and C# documents with tree-sitter (optionally the blocks inside functions as well), pairs them across the documents, then what lies inside each pair as nested alignments, and aligns the pairs the user keeps checked, so code a document moved is merged in place; Ctrl+Alt+J does the same inside one applied alignment, such as a function the user marked. kdiff3 aligns only what the user marks by hand.
- Local AI (see Local AI in `ARCHITECTURE.md`): Ctrl+4 resolves the conflict with the caret with a language model that runs on this computer, Merge → Resolve All Conflicts with AI does so for all that are left, and Heuristics Alignment can have the model pair what its other stages leave over. The model is off until the user loads it or uses it, and its files are downloaded only after a question. kdiff3 resolves only what one side changed.
- Language selector and syntax highlighting (see GUI in `ARCHITECTURE.md`): the language of the documents is detected from their paths and first lines and can be picked from a list, each with its logo. The engine highlights code tokens using tree-sitter queries for parsed languages and a lightweight lexer for other languages, with subtle theme-tuned colors that keep high contrast over char-diff fills; toggling it is in View → Syntax Highlighting and Settings. kdiff3 has no syntax highlighting or notion of a document's language.
- The merge status bar has a red or green Bottom Label showing unresolved and total conflict counts. Saving the merge output successfully briefly tints the main window light green (Success Blink). kdiff3 reports remaining conflicts in status text and has no save tint.
- Output EOL selector in the status bar and a window at save time (see GUI in `ARCHITECTURE.md`): each source header shows its EOL style, the status bar shows and sets the style D is saved with (LF, CR or CRLF), and saving while the sources disagree and none was chosen asks for one in a window. kdiff3 offers only Unix and DOS in a selector above the merge result, and refuses to save with an error until one is picked. The sources disagree as soon as two of them with an EOL style differ; kdiff3 takes the odd one out of three. A source without any line terminator has no style and never causes a conflict.

### Merge result

- Choosing a hunk for one region focuses the output pane and puts the caret at the start of that region. kdiff3 keeps keyboard focus where it was.
- Inside a changed region, lines are paired into rows by how alike they are, so a line that changed a little stays next to its old version even when lines were added or removed before it (comparison option `pair_similar_lines`, on by default; see Regions and rows in `ARCHITECTURE.md`). kdiff3 pairs them by position. Rows that keep equal lines of two documents together still win, so kdiff3's alignment tests give kdiff3's rows.
- A hand edit that crosses region boundaries joins the touched regions into one edited region; undo restores them (see Merge model in `ARCHITECTURE.md`).
- A hand edit inside a region whose hunks are all equal splits each touched line into an edited region of its own, boxed with a gutter block in every pane and reached by Previous and Next Difference; choosing A, B or C for it joins it back with the regions around it (see Merge model in `ARCHITECTURE.md`). kdiff3 keeps the edited lines inside the unchanged block, which navigation skips.
- Toggling off the last chosen hunk of a region (Ctrl+1, Ctrl+2, Ctrl+3) makes it an unresolved conflict again, so D can't be saved until it is resolved. kdiff3 keeps such a region with no lines, shown as "<No src line>", which counts as resolved.
- A region that differs but has no lines in D is shown as a hatched void row, without kdiff3's "<No src line>" text, so D has a region box wherever the source panes have one. Typing on it gives the region the typed lines and marks it hand-edited, as typing over "<No src line>" does in kdiff3.
- Choose A/B/C Everywhere warns before replacing manual edits and can be undone in one step. kdiff3 warns on any unsaved modification and resets the undo history.
- Saving normally removes the final line break when the output reference (A) has none. After Choose Everywhere, saving uses the final line break in D. kdiff3 records whether a file ends with a line break but does not carry it into the saved result.
- File → Reload (F5) warns before dropping choices or hand edits in D, with Proceed and Cancel, the same as Apply Alignments. kdiff3 warns when D has unsaved changes and offers Save & Continue; kdiff4 does not offer to save first.
- Typing, pasting or Enter on the `<Merge Conflict>` row of an unresolved conflict replaces the conflict with the typed lines: the region becomes hand-edited, which resolves it, and undo brings the conflict back (the first typed character is an undo step of its own). Backspace and Delete do nothing there. kdiff3 ignores typed keys on its "<Merge Conflict>" line (`MergeResultWindow::keyPressEvent` checks `isEditableText`) and only a paste replaces it.
- Nested manual alignments (see Nested alignment in `ARCHITECTURE.md`): an alignment may lie inside another one in every document, for example a method inside a class. It is aligned inside the parent's rows, moves with its parent when the parent is an inset, and can be an inset among its own siblings. The alignment column draws nested marks one bar further right per level. kdiff3 has no nesting and replaces overlapping ranges.

### Manual alignment

kdiff3's "Add Manual Diff Alignment" is reworked (see Manual alignment in `ARCHITECTURE.md`):

- kdiff3 builds an alignment one window at a time and aligns as soon as it can, so the view jumps and reorders on every call. Kdiff4 only marks at first: every mark has a number, nothing moves, and Apply Alignments (Ctrl+Y) compares everything again on request.
- Applying is destructive, like a reload: choices, hand edits and the undo history of D are dropped, and the user is warned first when there are any. It is not an undo step.
- kdiff3 may leave a window out of an alignment. Kdiff4 requires a mark with the same number in every source document, and ignores the marks of other numbers.
- kdiff3 has no anchors; content that is missing in one document cannot be pinned to a position there. Kdiff4 has anchors, several of which can share a position and are ordered by number.
- kdiff3 silently removes an older range in a window when a new range overlaps it. It also keeps each window's ranges sorted on their own and pairs the n-th range of every window, so an alignment that would cross others is silently re-paired. Kdiff4 refuses marks that cross another mark of the same document when marking (a mark that contains another one is a nested alignment), with an error message that names the user's numbers, and leaves the existing state unchanged. Alignments that cross are not re-paired and not refused: they are inset alignments.
- kdiff3 can't show the same code in a different order in different documents. Kdiff4 has inset alignments: the documents may order their alignments differently, the alignments are shown in one order, and the documents that order them differently exchange their hunks between the places they have, so the text between the hunks stays where it is, with an arrow from where a moved hunk was (see Inset alignment in `ARCHITECTURE.md`).
- kdiff3 marks only the selected lines for alignment. Kdiff4 can also mark the whole function or method around the caret with Ctrl+Shift+Space.
- Single marks are removed and renumbered from the context menu of their alignment column, and Ctrl+Shift+Y clears all of them. kdiff3 can only clear them all.
- Ctrl+Y adds an alignment in kdiff3 as well, so Kdiff4 no longer uses it for Redo; Redo is Ctrl+Shift+Z.

### CLI

- `-u`, `--query`, `--html` and `--abort` are accepted and ignored, like kdiff3's default. kdiff3 lets users extend this list with the `IgnorableCmdLineOptions` setting; Kdiff4 has no such setting, and any other unknown option is a usage error.
- KDE and Qt framework options (`--author`, `--license`, `--desktopfile`, `-style`, `-platform` and similar) are not supported.
- `--cs` takes Kdiff4 keys (`section.key=value`, see Config in `ARCHITECTURE.md`), not kdiff3 setting names. Accepting kdiff3 names is planned for v1.1.
- Two directory arguments without `-o` (such as `git difftool -d <COMMIT>`) open every differing, added or deleted file pair directly as document tabs in one window, focusing the first tab, instead of kdiff3's folder merge tree. Until full directory compare and merge lands in v1.1, 3-directory arguments, `-o` with directories, and mixing a file with a directory remain errors (exit code 1).

### Fonts

- kdiff3 lets the user pick any installed font, style and weight. Kdiff4 offers only monospace families, in their regular face.
- Font hinting and subpixel glyph positioning can be switched off; kdiff3 has no such options.

### Navigation

- Alt+Up and Alt+Down are additional shortcuts for Previous and Next Difference. Alt+PageUp and Alt+PageDown are additional shortcuts for Previous and Next Conflict. kdiff3 defaults to Ctrl for both pairs.
- F7 and Shift+F7 navigate to the next and previous conflict across all open document tabs, unaffected by `view.stop_at_tab_ends`, showing an animated contrast popup near the caret for 2 seconds at the last/first conflict before wrapping on a second press (hiding the popup immediately). kdiff3 binds F7 to directory merge execution and has no cross-tab conflict navigation.
- Opening files jumps to the first conflict, or to the first difference when there are no conflicts; identical or empty files stay at the top. This applies with or without an output path. kdiff3's `pdiff.cpp`, `mainInit`, goes to the first difference and, with an output path, then looks for an unresolved conflict.
- A jump scrolls only when some pane doesn't show all rows of the region yet, and then leaves 12 lines above it by default, fewer in a pane too short to show the region below them. The caret moves to the region's start but stays hidden until it is moved again. kdiff3 always scrolls to the difference and shows its cursor there.
- Clicking a gutter block makes its region current and scrolls every pane there like a jump, from the source panes and from D alike.
- Wheel scrolling and jumps can be smooth, with a configurable duration, and the rows a wheel notch scrolls are configurable. kdiff3 scrolls at once, by the system's wheel step.
- Dragging a selection past a pane's edge scrolls at a configurable speed (`drag_scroll_lines_per_second`) that grows with the distance past the edge. kdiff3 scrolls, every 50 ms, a number of lines that grows with the square of that distance.
- Middle-button scrolling: a held or clicked middle button scrolls the pane toward the pointer, as in web browsers, at a configurable speed (`middle_scroll_lines_per_second`). kdiff3 pastes the clipboard at the pointer on a middle click in the merge pane, X11 style, and ignores the middle button in the other panes.


### Appearance

- Whitespace markers have one toggle per kind (spaces, tabs, line feeds, carriage returns, other Unicode spaces) under a master switch, and line ends are marked per line from the line's own terminator. kdiff3 has two switches, for whitespace in the text and in the differences.
- The theme can be light, dark or follow the system, which is the default, and the UI text and pane text colors can be overridden per theme. Light text is black by default.
- The colors of A, B and C and the red of what differs from every other document are configurable per theme, and gutters, char diffs, pane headers, the overview strip and the `<Merge Conflict>` marker all draw with them. kdiff3 has one color per file and a conflict color too, shared by its gutter and char diffs, but a single set, with no themes.
- Ignore Whitespace (toolbar, View menu, Ctrl+Shift+I) only changes the character-level diff: each changed region is diffed as a whole with all whitespace, line breaks included, left out, so reflowed lines show only their real changes, and gutter blocks treat hunks that differ only in whitespace as equal. Rows, regions and merge results stay as they are. kdiff3's IgnoreWhitespace changes line matching, and its char diff stays per line.
- A gutter marks a whole region with one bordered block, colored by the same rules as char diffs: the color of the one other file the region differs from, red when it differs from all. kdiff3 draws a small square per line, and hatches it when only white space differs; Kdiff4 doesn't hatch.
- The window title is A's file name followed by " - Kdiff4", or just "Kdiff4" with no files open. kdiff3 shows the common file name when the inputs share one and joins all names with " <-> " when they differ.

### Open dialog

- Run needs A and B; C and D are optional. A session with C or D is a merge. kdiff3 shows A, B and C without an output as a 3-way diff unless Merge is checked; Kdiff4 makes it a merge whose output stays in memory until it is saved.
- File pickers in the Open dialog and main window share and remember the directory of the last confirmed file between sessions.
- The main window restores its last monitor, normal size and position, and maximized or minimized state. A prefill, update-restart restore, or argument-free launch activates the main window and restores it from the taskbar if needed.

### Configuration

- Settings are stored in `config.toml` and `gui.toml`, not `kdiff3rc`. Import of `kdiff3rc` is planned for v1.1.
