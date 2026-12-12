# Plars

A GTK4 / libadwaita Typst editor written in Rust. The live preview is built in:
it compiles the document in-process with the `typst` crates and shows the pages
as bitmaps. Language intelligence, export and the debugger come from
[tinymist](https://github.com/Myriad-Dreamin/tinymist), whose web preview can
replace the built-in one (*Preferences → Typst → Built-in renderer*, off).

## Build & run

Requirements (Arch package names): `gtk4 libadwaita gtksourceview5 webkitgtk-6.0`,
a Rust toolchain, and `tinymist` (`sudo pacman -S tinymist`).

```sh
cargo run --release -- path/to/project     # or a .typ file
./install.sh                               # checks dependencies, builds, installs to ~/.local
PREFIX=/usr/local ./install.sh             # elsewhere; ./install.sh --uninstall removes it
```

### Flatpak

Each release has a `plars-x86_64.flatpak` with tinymist inside:
`flatpak install --user plars-x86_64.flatpak`. To build and install it from
this folder (needs `flatpak-builder` and Flathub):

```sh
flatpak-builder --user --install --install-deps-from=flathub --force-clean build-flatpak io.github.plars.Plars.yml
```

The Flatpak can open projects anywhere in your home folder. It keeps its own
settings and Typst packages in `~/.var/app/io.github.plars.Plars`, so
`@local` packages made outside it aren't visible there; make or add them
under *Typst Universe → On This Computer*. The Git panel uses the git
inside the Flatpak, with your `~/.gitconfig`, `~/.ssh` and ssh agent; https
remotes that ask for a password can't, so use ssh or a credential helper.

### macOS and Windows

WebKitGTK isn't packaged for macOS or Windows, so build there without the
`webkit` feature. The tinymist preview and the docs then open in your web
browser (the preview still follows the caret); the built-in renderer works
inside the window as on Linux:

```sh
brew install gtk4 libadwaita gtksourceview5 adwaita-icon-theme   # macOS
pacman -S mingw-w64-ucrt-x86_64-{rust,gtk4,libadwaita,gtksourceview5}   # Windows, MSYS2 UCRT64
cargo build --release --no-default-features
```

Homebrew's GTK doesn't pull in an icon theme, so without `adwaita-icon-theme`
most buttons show a "missing image" icon. When started from Finder, Plars
also looks for tinymist and typst in `/opt/homebrew/bin`, `/usr/local/bin`,
`~/.cargo/bin` and `~/.local/bin`. There are no macOS or Windows release
builds.

CI (`.github/workflows/build.yml`) builds and tests the Linux tarball and
builds the Flatpak on every push. Pushing a `v*` tag publishes a GitHub
release with both.

If tinymist isn't on `$PATH`, set its location in *Preferences → Typst*, or
run with `PLARS_TINYMIST=/path/to/tinymist`. `PLARS_DEBUG=1` mirrors the
tinymist log panel to stderr.

## Features

| Feature | How |
|---|---|
| Project folder sidebar, tabs | `gio::ListStore` per folder kept in sync by a `GFileMonitor`, `AdwTabView` |
| Syntax highlighting | `data/language-specs/typst.lang` (markup / code / math modes) |
| Live preview, follows caret (flashing the matching element on line changes), lock to file, detach, partial rendering | `tinymist.doStartPreview` (`--partial-rendering`) in WebKitGTK, throttled `tinymist.scrollPreview` (`panelScrollTo`; `changeCursorPosition` is disabled in tinymist 0.15), `tinymist.pinMain` |
| Click in preview → jump to source | `window/showDocument` / `tinymist/preview/scrollSource` |
| Built-in bitmap preview (switch in Preferences) | `typst::compile` on a worker thread with the unsaved buffers overlaid; only pages near the screen are rasterized with `typst-render`, at zoom × display scale; `typst-ide` jumps for click → source and caret → page |
| Diagnostics + Problems list | `textDocument/publishDiagnostics` |
| Completion, hover docs, go to definition, format | LSP (`completion` with snippets, `hover`, `definition`, `formatting` via typstyle) |
| Outline ("On This Page") | `textDocument/documentSymbol` |
| Export PDF / PNG / SVG (+ HTML, Markdown) | `tinymist.export*` |
| Find / replace in file and in project | `GtkSourceSearchContext`, regex over project files |
| Typst Universe browser: search (`author:"Name"` too), sort, filter by category, discipline, recent updates and repository; package pages with README, version history, import line; bookmarks | `packages.typst.org/preview/index.json`, kept for a day and for offline use; READMEs from the typst/packages repository rendered with pulldown-cmark in WebKit (Markdown source without WebKit); WebP thumbnails decoded with `image` |
| New project from a Universe or local template | typst-kit fetches the package into Typst's cache, then its template folder is copied, as `typst init` does |
| Local packages and download cache (*Typst Universe → On This Computer*) | lists Typst's package data and cache folders; scaffold a new package or template, copy a package folder in, open it, trash it, remove downloads |
| Typst documentation window | WebKit on typst.app/docs |
| Symbols tab: every `sym` and `emoji` symbol, searchable by name, grouped by kind; a click inserts it written for the cursor's place (`#sym.arrow.r` in markup, `arrow.r` in math, `sym.arrow.r` in code, the character in strings and comments) | the symbols of Typst's own library; the place from typst-syntax's parse tree; kinds from Unicode blocks |
| Documentation tab: the docs' table of contents, searchable; a click opens the page | the navigation of typst.app/docs, kept for a week and for offline use |
| Choose which sidebar tabs show (*Preferences → Editor → Sidebar Tabs*) | the tabs turned off are kept in `hidden_sidebar_tabs`, so new tabs show up |
| Keymaps: Plars, VS Code, JetBrains, Sublime Text, Emacs, Vim | `keymap.rs` tables with multi-key sequences (`Ctrl+K Ctrl+C`, `C-x C-s`); Vim via `GtkSourceVimIMContext`. On macOS the tables' Ctrl becomes Command (GTK reports it as Meta), except in the Emacs keymap |
| Multiple carets, block selection | add next match / all matches, caret column above/below (VS Code: Ctrl+Shift+↑/↓), Alt+Click, middle-button or Shift+Alt drag for a block selection, split selection; typing, completion, paste and line commands apply at every caret |
| Themes, font settings, minimap | style schemes, `GtkSourceMap` (*Preferences → Editor → Minimap*) |
| **Debugger** | `tinymist dap`: breakpoints, call stack, variables, REPL evaluate |
| **Git panel** (Ctrl+Shift+G): commit graph of all branches, stage files, commit, fetch, pull, push, switch or create branches; create a repository. The status bar shows the branch (click for the panel) and a Fetch button | the `git` command (porcelain v2 status, `git log --all --topo-order`, last 1000 commits); lanes drawn with cairo. Pull merges unless `pull.rebase` is set; pull and switch wait for unsaved tabs to be saved |
| Diffs of a changed file or a commit: a section per file that folds (or all at once), old and new line numbers, added and removed lines coloured, the changed words marked; binary files skipped | the unified diff of `git show` (a merge against its first parent) or `similar`, parsed and shown in a `GtkListView` |
| Git in the editor and file tree: changed files and their folders coloured, change bars beside the line numbers as you type | status after file changes (the tree's monitors); the buffer diffed against `git show HEAD:file` with `similar`. All of it off with *Preferences → Editor → Git* |

## Architecture

```
src/
  main.rs       app setup, actions
  keymap.rs     keymaps (key sequences → commands) and the accelerators they install
  window.rs     main window; glue between editor, tinymist, preview, panels
  editor.rs     one tab: GtkSourceView + LSP completion/hover providers, marks, search
  editor/carets.rs    PlarsView (draws extra carets), caret motion, edit replication
  editor/commands.rs  editor commands bound by keymaps (lines, comments, selection, …)
  rpc.rs        Content-Length framed JSON over child stdio (shared by LSP and DAP)
  lsp.rs        tinymist language-server client
  dap.rs        tinymist debug-adapter client
  debugger.rs   debug panel (stack, lazy variable tree, console)
  preview.rs    preview pane: tinymist's preview in WebKit, or the page view
  pageview.rs   built-in preview: page images, zoom, visible-page rendering
  render.rs     built-in preview: Typst World, compile/render worker thread
  sidebar.rs    file tree, outline, project search
  symbols.rs    Symbols tab
  docindex.rs   Documentation tab
  universe.rs   Typst Universe browser, bookmarks, local packages and download cache
  panels.rs     problems + server log
  git.rs        Git: panel (status, branches, commit graph, diffs, remotes), file tree states, change bars
  dialogs.rs    preferences, new project from a template, docs window
  settings.rs   JSON settings in ~/.config/plars/settings.json
```

### Keymaps and multiple carets

Pick a keymap under Preferences → Editor → Keymap; main menu → Keyboard Shortcuts (Ctrl+?)
lists the active bindings. Each keymap is a table of key sequences mapped to
an editor command (`line.move-up`, `cursor.add-next-match`, …) or a window
action (`win.save`). A capture-phase key controller on the editor resolves
sequences. Single-key window bindings are also installed as application
accelerators, and accelerators are suspended while a prefix such as `C-x` is
pending, so the second key reaches the editor.

GtkSourceView has a single cursor. Extra carets are pairs of text marks stored
on a `GtkSourceView` subclass, which draws them in `snapshot_layer`. Edits
GTK makes at the primary caret (typing, Enter with auto-indent, paste) are
recorded from `insert-text`/`delete-range` and replayed at the other carets
when the user action ends. Motion, deletion, completion and line commands
handle every caret directly.

Reader threads parse frames and hand them to the GTK main loop through an
`async_channel`. All UI state lives on the main thread in `Rc<RefCell<…>>`.
