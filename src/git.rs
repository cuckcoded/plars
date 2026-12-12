//! Git: the panel (changes to commit, branches, fetch, pull and push, the
//! commit graph and diffs), the file states the sidebar colours, and the
//! change bars beside the editor's line numbers. It runs the `git` command,
//! so remotes use the user's SSH agent, credential helpers and config.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};
use sourceview5::subclass::prelude::*;

use crate::editor::EditorPage;
use crate::window::Window;

// ------------------------------------------------------------ running git

/// Run `git args` in `dir`: its output, or its error message.
async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE);
    launcher.set_cwd(dir);
    // fail rather than wait for a password on a terminal nobody sees
    launcher.setenv("GIT_TERMINAL_PROMPT", "0", true);
    // nor for an editor nobody sees (a merge message, an interactive rebase)
    launcher.setenv("GIT_EDITOR", "true", true);
    // status runs in the background: its optional index lock would make the user's own git commands fail
    launcher.setenv("GIT_OPTIONAL_LOCKS", "0", true);
    // a repository's config may name a program for status to run: opening a folder mustn't run it
    // (empty is off in every git; old ones would run a program called "false"). File names as
    // they are, not quoted with octal escapes (perché.typ)
    let safe = ["git", "-c", "core.fsmonitor=", "-c", "core.quotePath=false"];
    let argv: Vec<&OsStr> = safe.into_iter().chain(args.iter().copied()).map(OsStr::new).collect();
    let p = launcher.spawn(&argv).map_err(|e| format!("Couldn’t run git: {e}"))?;
    let (out, err) = p.communicate_future(None).await.map_err(|e| e.to_string())?;
    let text = |b: Option<glib::Bytes>| b.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let (out, err) = (text(out), text(err));
    if p.is_successful() {
        Ok(out)
    } else {
        Err(if err.trim().is_empty() { out } else { err }.trim().to_owned())
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Debug, Default, PartialEq)]
pub struct Status {
    /// `(detached)` without a branch
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    /// HEAD's commit, `(initial)` before the first
    pub oid: String,
    /// no commits yet
    pub unborn: bool,
    pub changes: Vec<Change>,
}

/// A changed path, relative to the repository, with its state in the index
/// and in the working tree (`.` unchanged, `M`, `A`, `D`, `R`, `?` untracked…).
#[derive(Debug, PartialEq)]
pub struct Change {
    pub path: String,
    pub index: char,
    pub worktree: char,
}

impl Change {
    fn staged(&self) -> bool {
        !matches!(self.index, '.' | '?')
    }

    /// What it shows: the working tree's state, else the index's.
    pub fn state(&self) -> char {
        if self.worktree != '.' { self.worktree } else { self.index }
    }
}

/// The style class for a state: green new, red deleted or in conflict, yellow otherwise.
fn class(state: char) -> &'static str {
    match state {
        '?' | 'A' => "success",
        'D' | 'U' => "error",
        _ => "warning",
    }
}

/// The output of `git status --porcelain=v2 --branch -z`.
pub fn parse_status(out: &str) -> Status {
    let mut s = Status::default();
    let mut fields = out.split('\0');
    while let Some(f) = fields.next() {
        if let Some(header) = f.strip_prefix("# ") {
            match header.split_once(' ') {
                Some(("branch.oid", oid)) => {
                    s.unborn = oid == "(initial)";
                    s.oid = oid.to_owned();
                }
                Some(("branch.head", b)) => s.branch = b.to_owned(),
                Some(("branch.upstream", u)) => s.upstream = Some(u.to_owned()),
                Some(("branch.ab", ab)) => {
                    for n in ab.split(' ') {
                        if let Some(a) = n.strip_prefix('+') {
                            s.ahead = a.parse().unwrap_or(0);
                        } else if let Some(b) = n.strip_prefix('-') {
                            s.behind = b.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        // fields before the path, which may hold spaces
        let n = match f.chars().next() {
            Some('1') => 9,
            Some('2') => 10,
            Some('u') => 11,
            Some('?') => 2,
            _ => continue,
        };
        let parts: Vec<&str> = f.splitn(n, ' ').collect();
        if parts.len() == n {
            // unmerged entries say how each side changed (UU, AA, DU…): all conflicts here
            let mut xy = match n { 2 => "??", 11 => "UU", _ => parts[1] }.chars();
            let (index, worktree) = (xy.next().unwrap_or('.'), xy.next().unwrap_or('.'));
            s.changes.push(Change { path: parts[n - 1].to_owned(), index, worktree });
        }
        if f.starts_with('2') {
            fields.next(); // the path it was renamed or copied from
        }
    }
    s
}

/// Style classes for the sidebar, by path relative to the project folder
/// (`prefix` in the repository): each changed file, and each folder above
/// one in the colour of its most serious change.
pub fn tree_classes(changes: &[Change], prefix: &Path) -> HashMap<PathBuf, &'static str> {
    let rank = |c: &str| ["success", "warning", "error"].iter().position(|r| *r == c);
    let mut m = HashMap::new();
    for c in changes {
        let Ok(rel) = Path::new(&c.path).strip_prefix(prefix) else { continue };
        let state = c.state();
        m.insert(rel.to_path_buf(), class(state));
        // a deleted file isn't in the tree: its folders just show a change
        let up = if state == 'D' { "warning" } else { class(state) };
        for dir in rel.ancestors().skip(1).filter(|d| !d.as_os_str().is_empty()) {
            let e = m.entry(dir.to_path_buf()).or_insert(up);
            if rank(up) > rank(e) {
                *e = up;
            }
        }
    }
    m
}

pub const ADDED: u8 = 1;
pub const MODIFIED: u8 = 2;
/// lines were deleted above this one
pub const DELETED: u8 = 3;

/// For each line of `new`, how it differs from `old`.
pub fn line_changes(old: &str, new: &str) -> Vec<u8> {
    // a diff that runs out of time settles for coarser blocks; the editor calls this as you type
    let diff = similar::TextDiff::configure().timeout(Duration::from_millis(50)).diff_lines(old, new);
    let mut marks = vec![0; new.split('\n').count()];
    let last = marks.len() - 1;
    for op in diff.ops() {
        match *op {
            similar::DiffOp::Insert { new_index, new_len, .. } => marks[new_index..new_index + new_len].fill(ADDED),
            similar::DiffOp::Replace { new_index, new_len, .. } => marks[new_index..new_index + new_len].fill(MODIFIED),
            similar::DiffOp::Delete { new_index, .. } => {
                let m = &mut marks[new_index.min(last)];
                if *m == 0 {
                    *m = DELETED;
                }
            }
            similar::DiffOp::Equal { .. } => {}
        }
    }
    marks
}

fn unified_diff(old: &str, new: &str, name: &str) -> String {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut u = diff.unified_diff();
    u.header(&format!("a/{name}"), &format!("b/{name}"));
    u.to_string()
}

/// The branches to switch to, from `git for-each-ref --format=%(refname)`:
/// the local ones, then remote ones without a local branch of their name.
pub fn parse_branches(out: &str) -> Vec<String> {
    let local: Vec<&str> = out.lines().filter_map(|r| r.strip_prefix("refs/heads/")).collect();
    let mut v: Vec<String> = local.iter().map(|b| format!("refs/heads/{b}")).collect();
    v.extend(out.lines().filter(|r| r.strip_prefix("refs/remotes/").is_some_and(|rb| {
        !rb.ends_with("/HEAD") && !rb.split_once('/').is_some_and(|(_, b)| local.contains(&b))
    })).map(str::to_owned));
    v
}

#[derive(Debug, PartialEq)]
pub struct Commit {
    pub hash: String,
    pub parents: Vec<String>,
    pub author: String,
    pub email: String,
    pub time: i64,
    /// `HEAD -> main`, `origin/main`, `tag: v1.0`
    pub refs: Vec<String>,
    pub subject: String,
}

const LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%D%x1f%s%x1e";
/// shortcut: only the newest commits are shown; add paging if older history is wanted
const LOG_LIMIT: &str = "1000";

/// The output of `git log` with `LOG_FORMAT`.
pub fn parse_log(out: &str) -> Vec<Commit> {
    out.split('\x1e')
        .filter_map(|rec| {
            let f: Vec<&str> = rec.trim_start_matches('\n').split('\x1f').collect();
            (f.len() == 7).then(|| Commit {
                hash: f[0].to_owned(),
                parents: f[1].split_whitespace().map(str::to_owned).collect(),
                author: f[2].to_owned(),
                email: f[3].to_owned(),
                time: f[4].parse().unwrap_or(0),
                refs: f[5].split(", ").filter(|r| !r.is_empty()).map(str::to_owned).collect(),
                subject: f[6].to_owned(),
            })
        })
        .collect()
}

/// Where a commit's row draws: its lane, and the lines in its upper and
/// lower half as (from lane, to lane).
#[derive(Debug, Default, PartialEq)]
pub struct Row {
    pub lane: usize,
    pub top: Vec<(usize, usize)>,
    pub bottom: Vec<(usize, usize)>,
    pub width: usize,
}

fn free_lane(lanes: &mut Vec<Option<&str>>) -> usize {
    lanes.iter().position(Option::is_none).unwrap_or_else(|| {
        lanes.push(None);
        lanes.len() - 1
    })
}

/// The graph for commits in topological order, children first. Each lane
/// holds the commit it waits for; a commit takes the leftmost lane waiting
/// for it, hands it to its first parent and opens lanes for the others.
pub fn layout(commits: &[Commit]) -> Vec<Row> {
    let mut lanes: Vec<Option<&str>> = Vec::new();
    commits
        .iter()
        .map(|c| {
            let me = Some(c.hash.as_str());
            let lane = lanes.iter().position(|l| *l == me).unwrap_or_else(|| free_lane(&mut lanes));
            // every open lane comes down; those waiting for this commit bend into it
            let top: Vec<(usize, usize)> =
                lanes.iter().enumerate().filter_map(|(i, l)| l.map(|_| (i, if *l == me { lane } else { i }))).collect();
            for l in lanes.iter_mut().filter(|l| **l == me) {
                *l = None;
            }
            let mut bottom: Vec<(usize, usize)> = lanes.iter().enumerate().filter_map(|(i, l)| l.map(|_| (i, i))).collect();
            for (k, p) in c.parents.iter().enumerate() {
                let p = Some(p.as_str());
                // the first parent goes on in this lane, even if another waits for it too:
                // they meet at the parent, in the leftmost of them, so a branch stays straight
                let to = match lanes.iter().position(|l| *l == p) {
                    Some(j) if k > 0 => j,
                    _ => {
                        let j = if k == 0 { lane } else { free_lane(&mut lanes) };
                        lanes[j] = p;
                        j
                    }
                };
                bottom.push((lane, to));
            }
            while lanes.last() == Some(&None) {
                lanes.pop();
            }
            let width = top.iter().chain(&bottom).flat_map(|&(a, b)| [a, b]).chain([lane]).max().unwrap_or(0) + 1;
            Row { lane, top, bottom, width }
        })
        .collect()
}

// ------------------------------------------------------- the editor gutter

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ChangeGutter {
        pub lines: RefCell<Vec<u8>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ChangeGutter {
        const NAME: &'static str = "PlarsChangeGutter";
        type Type = super::ChangeGutter;
        type ParentType = sourceview5::GutterRenderer;
    }

    impl ObjectImpl for ChangeGutter {}
    impl WidgetImpl for ChangeGutter {}

    impl GutterRendererImpl for ChangeGutter {
        fn snapshot_line(&self, snapshot: &gtk::Snapshot, lines: &sourceview5::GutterLines, line: u32) {
            let kind = self.lines.borrow().get(line as usize).copied().unwrap_or(0);
            let (r, g, b) = match kind {
                ADDED => COLORS[2],
                MODIFIED => COLORS[0],
                DELETED => COLORS[5],
                _ => return,
            };
            let (y, h) = lines.line_yrange(line, sourceview5::GutterRendererAlignmentMode::Cell);
            // deleted lines: a notch where they were, at the top of the line after them
            let (y, h) = if kind == DELETED { (y as f32 - 3.0, 6.0) } else { (y as f32, h as f32) };
            let rect = gtk::graphene::Rect::new(0.0, y, self.obj().width() as f32, h);
            snapshot.append_color(&gdk::RGBA::new(r as f32, g as f32, b as f32, 1.0), &rect);
        }
    }
}

glib::wrapper! {
    /// Bars beside the line numbers: green added, blue changed, a red notch for deleted lines.
    pub struct ChangeGutter(ObjectSubclass<imp::ChangeGutter>)
        @extends sourceview5::GutterRenderer, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ChangeGutter {
    pub fn new() -> Self {
        glib::Object::builder().property("width-request", 4).build()
    }

    /// One of `ADDED`, `MODIFIED`, `DELETED` or 0 per line.
    pub fn set_lines(&self, lines: Vec<u8>) {
        *self.imp().lines.borrow_mut() = lines;
        self.queue_draw();
    }
}

// ------------------------------------------------------------------ diffs

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// `@@ -8,4 +8,5 @@`
    Hunk,
    /// says why there are no lines (a binary file, no text changes)
    Note,
}

/// byte ranges in a line
type Spans = Vec<(usize, usize)>;

#[derive(Debug, PartialEq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
    /// the words that changed against the paired line
    pub words: Spans,
}

#[derive(Debug, PartialEq)]
pub struct FileDiff {
    pub path: String,
    /// where a renamed file came from
    pub from: Option<String>,
    /// `A` added, `D` deleted, `R` renamed, `M` modified
    pub status: char,
    pub added: u32,
    pub removed: u32,
    pub lines: Vec<DiffLine>,
}

impl FileDiff {
    fn new(path: &str) -> Self {
        FileDiff { path: path.to_owned(), from: None, status: 'M', added: 0, removed: 0, lines: Vec::new() }
    }

    fn note(mut self, text: &str) -> Self {
        (self.added, self.removed) = (0, 0);
        self.lines = vec![DiffLine { kind: LineKind::Note, old: None, new: None, text: text.to_owned(), words: Vec::new() }];
        self
    }

    /// A NUL byte means a binary file git took for text (a PDF): GTK refuses such text, and nobody reads it.
    fn finish(self) -> Self {
        if self.lines.iter().any(|l| l.text.contains('\0')) {
            self.note("Binary file: not shown")
        } else if self.lines.is_empty() {
            self.note("No changes in the text")
        } else {
            let mut f = self;
            mark_words(&mut f.lines);
            f
        }
    }
}

/// The path in `diff --git a/P b/P`; a rename names two, and `rename to` corrects it.
fn header_path(rest: &str) -> &str {
    let n = rest.len().saturating_sub(5) / 2;
    match (rest.get(2..2 + n), rest.get(n + 5..)) {
        (Some(a), Some(b)) if a == b && rest.starts_with("a/") => a,
        _ => rest.split_once(" b/").map_or(rest, |(a, _)| a.trim_start_matches("a/")),
    }
}

/// The files, hunks and lines of a unified diff, as `git show` or `unified_diff` writes it.
pub fn parse_diff(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    // lines left in the current hunk, and the next line numbers
    let (mut old_left, mut new_left, mut old, mut new) = (0u32, 0u32, 0u32, 0u32);
    for line in text.lines() {
        // a hunk line starts with ' ', '+', '-' or '\'; anything else ends it, whatever its counts said
        let in_hunk = (old_left > 0 || new_left > 0) && matches!(line.as_bytes().first(), None | Some(b' ' | b'+' | b'-' | b'\\'));
        if let (true, Some(f)) = (in_hunk, files.last_mut()) {
            let kind = match line.as_bytes().first() {
                Some(b'+') => LineKind::Added,
                Some(b'-') => LineKind::Removed,
                Some(b'\\') => continue, // "\ No newline at end of file"
                _ => LineKind::Context,
            };
            let (o, n) = match kind {
                LineKind::Added => (None, Some(new)),
                LineKind::Removed => (Some(old), None),
                _ => (Some(old), Some(new)),
            };
            if o.is_some() {
                old += 1;
                old_left = old_left.saturating_sub(1);
            }
            if n.is_some() {
                new += 1;
                new_left = new_left.saturating_sub(1);
            }
            f.added += (kind == LineKind::Added) as u32;
            f.removed += (kind == LineKind::Removed) as u32;
            f.lines.push(DiffLine { kind, old: o, new: n, text: line.get(1..).unwrap_or("").to_owned(), words: Vec::new() });
            continue;
        }
        let path = |p: &str, side: &str| p.trim_end_matches('\t').strip_prefix(side).unwrap_or(p).to_owned();
        if let Some(rest) = line.strip_prefix("diff --git ") {
            files.push(FileDiff::new(header_path(rest)));
        } else if let Some(h) = line.strip_prefix("@@ ") {
            let (ranges, context) = h.split_once(" @@").unwrap_or((h, ""));
            let range = |r: Option<&str>, sign: char| {
                let r = r.and_then(|r| r.strip_prefix(sign)).unwrap_or("0");
                let (start, len) = r.split_once(',').unwrap_or((r, "1"));
                (start.parse().unwrap_or(0), len.parse().unwrap_or(1))
            };
            let mut it = ranges.split(' ');
            (old, old_left) = range(it.next(), '-');
            (new, new_left) = range(it.next(), '+');
            if let Some(f) = files.last_mut() {
                f.lines.push(DiffLine { kind: LineKind::Hunk, old: None, new: None, text: format!("@@ {ranges} @@{context}"), words: Vec::new() });
            }
        } else if let Some(p) = line.strip_prefix("--- ") {
            // `unified_diff` writes no `diff --git` line: its file starts here
            if files.last().is_none_or(|f| !f.lines.is_empty()) {
                files.push(FileDiff::new(&path(p, "a/")));
            }
            if p == "/dev/null" {
                files.last_mut().unwrap().status = 'A';
            }
        } else if let (Some(p), Some(f)) = (line.strip_prefix("+++ "), files.last_mut()) {
            match p {
                "/dev/null" => f.status = 'D',
                _ => f.path = path(p, "b/"),
            }
        } else if let Some(f) = files.last_mut() {
            if line.starts_with("new file mode") {
                f.status = 'A';
            } else if line.starts_with("deleted file mode") {
                f.status = 'D';
            } else if let Some(p) = line.strip_prefix("rename from ") {
                (f.from, f.status) = (Some(p.to_owned()), 'R');
            } else if let Some(p) = line.strip_prefix("rename to ") {
                f.path = p.to_owned();
            } else if line.starts_with("Binary files ") {
                f.lines.push(DiffLine { kind: LineKind::Note, old: None, new: None, text: "Binary file: not shown".into(), words: Vec::new() });
            }
        }
    }
    files.into_iter().map(FileDiff::finish).collect()
}

/// Pair each run of removed lines with the added lines after it, and mark the words that changed.
fn mark_words(lines: &mut [DiffLine]) {
    let mut i = 0;
    while i < lines.len() {
        let dels = lines[i..].iter().take_while(|l| l.kind == LineKind::Removed).count();
        let adds = lines[i + dels..].iter().take_while(|l| l.kind == LineKind::Added).count();
        // each added line with the next removed one alike enough, in order; a few ahead at
        // most, so a block replaced by unrelated text stays cheap
        let mut from = 0;
        for t in 0..adds {
            for d in from..dels.min(from + 8) {
                if let Some((o, n)) = word_spans(&lines[i + d].text, &lines[i + dels + t].text) {
                    lines[i + d].words = o;
                    lines[i + dels + t].words = n;
                    from = d + 1;
                    break;
                }
            }
        }
        i += (dels + adds).max(1);
    }
}

/// Byte ranges of the words that differ between two versions of a line, when
/// the lines are alike enough for that to help.
fn word_spans(old: &str, new: &str) -> Option<(Spans, Spans)> {
    let diff = similar::TextDiff::configure().timeout(Duration::from_millis(10)).diff_words(old, new);
    if diff.ratio() < 0.5 {
        return None;
    }
    let (mut o, mut n, mut os, mut ns) = (0, 0, Vec::new(), Vec::new());
    for c in diff.iter_all_changes() {
        let len = c.value().len();
        match c.tag() {
            similar::ChangeTag::Equal => {
                o += len;
                n += len;
            }
            similar::ChangeTag::Delete => {
                os.push((o, o + len));
                o += len;
            }
            similar::ChangeTag::Insert => {
                ns.push((n, n + len));
                n += len;
            }
        }
    }
    Some((os, ns))
}

/// What the diff viewer lists: the commit's description, a file, a line of one.
enum Item {
    Info(String),
    File(Rc<FileDiff>),
    Line(Rc<FileDiff>, usize),
}

/// The changed words of a line, on a stronger background.
fn word_attrs(l: &DiffLine) -> Option<gtk::pango::AttrList> {
    if l.words.is_empty() {
        return None;
    }
    let (r, g, b) = if l.kind == LineKind::Added { COLORS[2] } else { COLORS[5] };
    let c = |v: f64| (v * 65535.0) as u16;
    let attrs = gtk::pango::AttrList::new();
    for &(s, e) in &l.words {
        let mut bg = gtk::pango::AttrColor::new_background(c(r), c(g), c(b));
        let mut alpha = gtk::pango::AttrInt::new_background_alpha(c(0.35));
        for a in [&mut *bg, &mut *alpha] {
            a.set_start_index(s as u32);
            a.set_end_index(e as u32);
        }
        attrs.insert(bg);
        attrs.insert(alpha);
    }
    Some(attrs)
}

/// Diffs in a dialog: a section per file that folds, with line numbers,
/// coloured lines and changed words. `info` (Pango markup) goes above them;
/// with `open`, a button opens the file.
fn show_diff(parent: &gtk::Widget, win: Option<Rc<Window>>, title: &str, info: Option<String>, files: Vec<FileDiff>, open: Option<PathBuf>) {
    let digits = files.iter().flat_map(|f| &f.lines).filter_map(|l| l.old.max(l.new)).max().unwrap_or(0).to_string().len().max(3) as i32;
    let many = files.len() > 1;
    let root = gio::ListStore::new::<glib::BoxedAnyObject>();
    if let Some(i) = info {
        root.append(&glib::BoxedAnyObject::new(Item::Info(i)));
    }
    for f in files {
        root.append(&glib::BoxedAnyObject::new(Item::File(Rc::new(f))));
    }
    let tree = gtk::TreeListModel::new(root.clone(), false, true, |obj| {
        let obj = obj.downcast_ref::<glib::BoxedAnyObject>()?;
        let Item::File(f) = &*obj.borrow::<Item>() else { return None };
        let lines: Vec<glib::BoxedAnyObject> = (0..f.lines.len()).map(|i| glib::BoxedAnyObject::new(Item::Line(f.clone(), i))).collect();
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        store.extend_from_slice(&lines);
        Some(store.upcast())
    });

    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let info = gtk::Label::builder().wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.0)
            .selectable(true).css_classes(["info"]).build();
        // a focused selectable label selects all of itself when the dialog opens
        info.set_focusable(false);
        let file = gtk::Box::builder().spacing(8).build();
        file.append(&gtk::Label::builder().width_chars(1).css_classes(["monospace"]).build());
        file.append(&gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::Start).css_classes(["heading"]).build());
        file.append(&gtk::Label::builder().css_classes(["numeric", "success"]).build());
        file.append(&gtk::Label::builder().css_classes(["numeric", "error"]).build());
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for _ in 0..2 {
            line.append(&gtk::Label::builder().width_chars(digits).xalign(1.0).valign(gtk::Align::Start).css_classes(["monospace", "ln"]).build());
        }
        line.append(&gtk::Label::builder().width_chars(1).valign(gtk::Align::Start).css_classes(["monospace", "ln"]).build());
        line.append(&gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char)
            .css_classes(["monospace"]).build());
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bx.append(&info);
        bx.append(&file);
        bx.append(&line);
        let ex = gtk::TreeExpander::builder().child(&bx).indent_for_depth(false).build();
        // a click on a file's header folds it
        let click = gtk::GestureClick::new();
        let e = ex.downgrade();
        click.connect_released(move |_, _, _, _| {
            if let Some(row) = e.upgrade().and_then(|e| e.list_row()) {
                row.set_expanded(!row.is_expanded());
            }
        });
        file.add_controller(click);
        item.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&ex));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else { return };
        let Some(obj) = row.item().and_downcast::<glib::BoxedAnyObject>() else { return };
        let ex = item.child().and_downcast::<gtk::TreeExpander>().unwrap();
        ex.set_list_row(Some(&row));
        let info = ex.child().and_then(|b| b.first_child()).and_downcast::<gtk::Label>().unwrap();
        let file = info.next_sibling().unwrap();
        let line = file.next_sibling().unwrap();
        let labels = |w: &gtk::Widget| {
            std::iter::successors(w.first_child(), |c| c.next_sibling()).filter_map(|c| c.downcast::<gtk::Label>().ok()).collect::<Vec<_>>()
        };
        let it = obj.borrow::<Item>();
        info.set_visible(matches!(*it, Item::Info(_)));
        file.set_visible(matches!(*it, Item::File(_)));
        line.set_visible(matches!(*it, Item::Line(..)));
        ex.set_indent_for_icon(matches!(*it, Item::File(_)));
        match &*it {
            Item::Info(markup) => {
                ex.set_css_classes(&[]);
                info.set_markup(markup);
            }
            Item::File(f) => {
                ex.set_css_classes(&["file"]);
                let l = labels(&file);
                l[0].set_label(&f.status.to_string());
                l[0].set_css_classes(&["monospace", class(f.status)]);
                l[1].set_label(&match &f.from {
                    Some(from) => format!("{from} → {}", f.path),
                    None => f.path.clone(),
                });
                l[2].set_label(&format!("+{}", f.added));
                l[3].set_label(&format!("−{}", f.removed));
            }
            Item::Line(f, i) => {
                let d = &f.lines[*i];
                ex.set_css_classes(match d.kind {
                    LineKind::Added => &["add"],
                    LineKind::Removed => &["del"],
                    LineKind::Hunk => &["hunk"],
                    LineKind::Note => &["note"],
                    LineKind::Context => &[],
                });
                let l = labels(&line);
                let num = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
                l[0].set_label(&num(d.old));
                l[1].set_label(&num(d.new));
                l[2].set_label(match d.kind {
                    LineKind::Added => "+",
                    LineKind::Removed => "−",
                    _ => "",
                });
                l[3].set_label(&d.text);
                l[3].set_attributes(word_attrs(d).as_ref());
            }
        }
    });
    let list = gtk::ListView::builder().model(&gtk::NoSelection::new(Some(tree.clone()))).factory(&factory)
        .css_classes(["plars-diff"]).build();

    let header = adw::HeaderBar::new();
    let dialog = adw::Dialog::builder().title(title).content_width(960).content_height(680).build();
    if let (Some(path), Some(win)) = (open, win) {
        let button = gtk::Button::builder().label("Open File").build();
        let (d, w) = (dialog.downgrade(), Rc::downgrade(&win));
        button.connect_clicked(move |_| {
            if let (Some(d), Some(w)) = (d.upgrade(), w.upgrade()) {
                d.close();
                w.open_file(&path);
            }
        });
        header.pack_start(&button);
    }
    if many {
        let fold = gtk::Button::builder().label("Collapse All").build();
        fold.connect_clicked(move |b| {
            let expand = b.label().as_deref() == Some("Expand All");
            for i in 0..root.n_items() {
                if let Some(row) = tree.child_row(i) {
                    row.set_expanded(expand);
                }
            }
            b.set_label(if expand { "Collapse All" } else { "Expand All" });
        });
        header.pack_end(&fold);
    }
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&list).build()));
    dialog.set_child(Some(&tv));
    dialog.present(Some(parent));
}

// ------------------------------------------------------------------ panel

const LANE: f64 = 14.0;
const ROW_HEIGHT: i32 = 26;
/// Adwaita's palette
const COLORS: [(f64, f64, f64); 8] = [
    (0.21, 0.52, 0.89), (0.90, 0.38, 0.0), (0.18, 0.76, 0.49), (0.57, 0.25, 0.67),
    (0.96, 0.83, 0.18), (0.88, 0.11, 0.14), (0.53, 0.37, 0.24), (0.11, 0.44, 0.85),
];

thread_local!(static CSS: gtk::CssProvider = {
    let p = gtk::CssProvider::new();
    p.load_from_string(
        ".plars-git-log > row { padding: 0 8px 0 0; min-height: 0; }\
         .plars-git-ref { font-size: smaller; padding: 0 5px; border-radius: 5px; background-color: alpha(currentColor, 0.1); }\
         .plars-git-ref.head { font-weight: bold; background-color: alpha(@accent_bg_color, 0.3); }\
         .plars-git-ref.tag { background-color: alpha(@warning_bg_color, 0.3); }\
         .plars-diff > row { padding: 0; min-height: 0; }\
         .plars-diff > row:hover { background-color: transparent; }\
         .plars-diff .add { background-color: alpha(@success_color, 0.15); }\
         .plars-diff .del { background-color: alpha(@error_color, 0.15); }\
         .plars-diff .hunk { background-color: alpha(@accent_color, 0.1); color: alpha(currentColor, 0.7); }\
         .plars-diff .note { color: alpha(currentColor, 0.6); font-style: italic; padding: 6px 0; }\
         .plars-diff .file { background-color: alpha(currentColor, 0.06); border-top: 1px solid alpha(currentColor, 0.15); padding: 6px 12px 6px 4px; }\
         .plars-diff .ln { color: alpha(currentColor, 0.45); padding: 0 6px; }\
         .plars-diff .info { padding: 12px 16px; }");
    gtk::style_context_add_provider_for_display(&gtk::gdk::Display::default().unwrap(), &p,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    p
});

fn draw_row(cr: &gtk::cairo::Context, row: &Row, h: f64) {
    let x = |i: usize| i as f64 * LANE + LANE / 2.0;
    let color = |i: usize| {
        let (r, g, b) = COLORS[i % COLORS.len()];
        cr.set_source_rgb(r, g, b);
    };
    let mid = h / 2.0;
    cr.set_line_width(2.0);
    // upper half coloured by the lane it comes from, lower half by the lane it goes to
    for &(a, b) in &row.top {
        color(a);
        cr.move_to(x(a), 0.0);
        cr.curve_to(x(a), mid / 2.0, x(b), mid / 2.0, x(b), mid);
        let _ = cr.stroke();
    }
    for &(a, b) in &row.bottom {
        color(b);
        cr.move_to(x(a), mid);
        cr.curve_to(x(a), mid * 1.5, x(b), mid * 1.5, x(b), h);
        let _ = cr.stroke();
    }
    color(row.lane);
    cr.arc(x(row.lane), mid, 4.0, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
}

pub struct GitPanel {
    pub root: gtk::Stack,
    /// the project folder, and the repository's top folder once known
    dir: RefCell<Option<PathBuf>>,
    top: RefCell<Option<PathBuf>>,
    note: gtk::Label,
    init: gtk::Button,
    branch: gtk::Label,
    branches: gtk::ListBox,
    message: gtk::TextView,
    commit: gtk::Button,
    pull: gtk::Button,
    push: gtk::Button,
    /// off while an operation runs
    controls: RefCell<Vec<gtk::Widget>>,
    status: gtk::Label,
    changes: gtk::ListBox,
    log: gio::ListStore,
    graph_width: Rc<Cell<i32>>,
    state: RefCell<Status>,
    /// counts refreshes, so a slow one can't overwrite a newer one
    generation: Cell<u32>,
    /// Preferences → Git
    enabled: Cell<bool>,
    soon: RefCell<Option<glib::SourceId>>,
    win: RefCell<Weak<Window>>,
}

impl GitPanel {
    pub fn new() -> Rc<GitPanel> {
        CSS.with(|_| {});
        let note = gtk::Label::builder().wrap(true).css_classes(["dim-label"]).build();
        let init = gtk::Button::builder().label("Create Repository").halign(gtk::Align::Center).build();
        let none = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).valign(gtk::Align::Center).build();
        none.append(&note);
        none.append(&init);

        let branch = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["heading"]).build();
        let branches = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
        let new_branch = gtk::Entry::builder().placeholder_text("New branch from here").build();
        let pbox = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).width_request(260).build();
        pbox.append(&gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(320).propagate_natural_height(true).child(&branches).build());
        pbox.append(&new_branch);
        let popover = gtk::Popover::builder().child(&pbox).build();
        let branch_btn = gtk::MenuButton::builder().child(&branch).popover(&popover).always_show_arrow(true)
            .hexpand(true).css_classes(["flat"]).build();
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Refresh").css_classes(["flat"]).build();
        let head = gtk::Box::builder().spacing(6).build();
        head.append(&branch_btn);
        head.append(&refresh);
        let fetch = gtk::Button::builder().label("Fetch").tooltip_text("Fetch from all remotes").build();
        let pull = gtk::Button::builder().label("Pull").tooltip_text("Bring this branch’s upstream into it").build();
        let push = gtk::Button::builder().label("Push").tooltip_text("Push this branch to its remote").build();
        let remote = gtk::Box::builder().homogeneous(true).css_classes(["linked"]).build();
        remote.append(&fetch);
        remote.append(&pull);
        remote.append(&push);
        let message = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).accepts_tab(false)
            .top_margin(6).bottom_margin(6).left_margin(8).right_margin(8).build();
        let msg_box = gtk::Frame::builder().child(&gtk::ScrolledWindow::builder()
            .min_content_height(56).max_content_height(120).propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never).child(&message).build()).build();
        message.update_property(&[gtk::accessible::Property::Label("Commit message")]);
        let commit = gtk::Button::builder().label("Commit").css_classes(["suggested-action"]).build();
        let status = gtk::Label::builder().wrap(true).xalign(0.0).visible(false).css_classes(["caption"]).build();
        let changes = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
        let left = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6)
            .margin_start(8).margin_end(8).margin_top(6).margin_bottom(6).width_request(260).build();
        left.append(&head);
        left.append(&remote);
        left.append(&gtk::Label::builder().label("Message").xalign(0.0).css_classes(["caption-heading", "dim-label"]).build());
        left.append(&msg_box);
        left.append(&commit);
        left.append(&status);
        left.append(&gtk::ScrolledWindow::builder().vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).child(&changes).build());

        let log = gio::ListStore::new::<glib::BoxedAnyObject>();
        let graph_width = Rc::new(Cell::new(LANE as i32));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let row = gtk::Box::builder().spacing(8).build();
            row.append(&gtk::DrawingArea::builder().content_height(ROW_HEIGHT).build());
            row.append(&gtk::Box::builder().spacing(4).valign(gtk::Align::Center).build());
            row.append(&gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
            row.append(&gtk::Label::builder().xalign(0.0).width_chars(14).max_width_chars(18).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim-label"]).build());
            row.append(&gtk::Label::builder().xalign(1.0).css_classes(["dim-label", "numeric"]).build());
            row.append(&gtk::Label::builder().css_classes(["dim-label", "monospace"]).build());
            item.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&row));
        });
        let gw = graph_width.clone();
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let (Some(row), Some(obj)) = (item.child(), item.item().and_downcast::<glib::BoxedAnyObject>()) else { return };
            let entry = obj.borrow::<Rc<(Commit, Row)>>().clone();
            let c = &entry.0;
            let area = row.first_child().and_downcast::<gtk::DrawingArea>().unwrap();
            area.set_content_width(gw.get());
            let e = entry.clone();
            area.set_draw_func(move |_, cr, _, h| draw_row(cr, &e.1, h as f64));
            let refs = area.next_sibling().and_downcast::<gtk::Box>().unwrap();
            while let Some(child) = refs.first_child() {
                refs.remove(&child);
            }
            for r in &c.refs {
                let (text, class) = match r.strip_prefix("HEAD -> ") {
                    Some(b) => (b, "head"),
                    None if r == "HEAD" => ("HEAD", "head"),
                    None => match r.strip_prefix("tag: ") {
                        Some(t) => (t, "tag"),
                        None if r.ends_with("/HEAD") => continue,
                        None => (r.as_str(), ""),
                    },
                };
                refs.append(&gtk::Label::builder().label(text).css_classes(["plars-git-ref", class]).build());
            }
            let subject = refs.next_sibling().and_downcast::<gtk::Label>().unwrap();
            subject.set_label(&c.subject);
            let author = subject.next_sibling().and_downcast::<gtk::Label>().unwrap();
            author.set_label(&c.author);
            let date = author.next_sibling().and_downcast::<gtk::Label>().unwrap();
            date.set_label(&crate::universe::date(c.time));
            let hash = date.next_sibling().and_downcast::<gtk::Label>().unwrap();
            hash.set_label(&c.hash[..c.hash.len().min(7)]);
            row.set_tooltip_text(Some(&format!("{}\n{} <{}>\n{}\nClick for the changes", c.subject, c.author, c.email, c.hash)));
        });
        let list = gtk::ListView::builder().model(&gtk::NoSelection::new(Some(log.clone()))).factory(&factory)
            .single_click_activate(true).css_classes(["plars-git-log"]).build();
        let paned = gtk::Paned::builder()
            .start_child(&left)
            .end_child(&gtk::ScrolledWindow::builder().child(&list).build())
            .resize_start_child(false).shrink_start_child(false).position(320)
            .build();

        let root = gtk::Stack::new();
        root.add_named(&none, Some("none"));
        root.add_named(&paned, Some("repo"));
        let controls = [branch_btn.upcast_ref::<gtk::Widget>(), refresh.upcast_ref(), fetch.upcast_ref(), pull.upcast_ref(),
                        push.upcast_ref(), commit.upcast_ref(), init.upcast_ref(), changes.upcast_ref()].map(|w| w.clone()).to_vec().into();
        let panel = Rc::new(GitPanel {
            root, dir: RefCell::default(), top: RefCell::default(), note, init, branch, branches, message, commit,
            pull, push, controls, status, changes, log, graph_width, state: RefCell::default(),
            generation: Cell::new(0), enabled: Cell::new(true), soon: RefCell::default(), win: RefCell::default(),
        });

        let w = Rc::downgrade(&panel);
        panel.root.connect_map(move |_| {
            if let Some(p) = w.upgrade() {
                p.refresh();
            }
        });
        let w = Rc::downgrade(&panel);
        refresh.connect_clicked(move |_| {
            if let Some(p) = w.upgrade() {
                p.show_status("", false);
                p.refresh();
            }
        });
        let w = Rc::downgrade(&panel);
        fetch.connect_clicked(move |_| {
            if let Some(p) = w.upgrade() {
                p.fetch();
            }
        });
        let w = Rc::downgrade(&panel);
        panel.pull.connect_clicked(move |_| {
            let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
            if p.unsaved() {
                return;
            }
            p.run("Pulling…", async move {
                // git won't choose between merging and rebasing diverged branches unless told:
                // merge, its old default, unless the user picked
                let picked = git(&top, &["config", "--get", "pull.rebase"]).await.is_ok();
                let args: &[&str] = if picked { &["pull", "--no-edit"] } else { &["pull", "--no-edit", "--no-rebase"] };
                git(&top, args).await?;
                Ok("Pulled.".into())
            });
        });
        let w = Rc::downgrade(&panel);
        panel.push.connect_clicked(move |_| {
            let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
            let upstream = p.state.borrow().upstream.clone();
            p.run("Pushing…", async move {
                match upstream {
                    Some(u) => {
                        git(&top, &["push"]).await?;
                        Ok(format!("Pushed to {u}."))
                    }
                    None => {
                        let remotes = git(&top, &["remote"]).await?;
                        let remote = remotes.lines().find(|r| *r == "origin").or_else(|| remotes.lines().next())
                            .ok_or_else(|| "This repository has no remote to push to.".to_owned())?;
                        git(&top, &["push", "--set-upstream", remote, "HEAD"]).await?;
                        Ok(format!("Pushed to {remote}."))
                    }
                }
            });
        });
        let w = Rc::downgrade(&panel);
        panel.commit.connect_clicked(move |_| {
            let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
            let buf = p.message.buffer();
            let msg = buf.text(&buf.start_iter(), &buf.end_iter(), false).trim().to_owned();
            if msg.is_empty() {
                p.show_status("Write a commit message first.", true);
                p.message.grab_focus();
                return;
            }
            // nothing staged: commit everything, as the button says
            let all = !p.state.borrow().changes.iter().any(Change::staged);
            p.run("Committing…", async move {
                if all {
                    git(&top, &["add", "-A"]).await?;
                }
                git(&top, &["commit", "-q", "-m", &msg]).await?;
                buf.set_text("");
                Ok("Committed.".into())
            });
        });
        let w = Rc::downgrade(&panel);
        panel.init.connect_clicked(move |_| {
            let Some(p) = w.upgrade() else { return };
            let Some(dir) = p.dir.borrow().clone() else { return };
            p.run("Creating the repository…", async move {
                git(&dir, &["init", "-q"]).await?;
                Ok(String::new())
            });
        });
        let w = Rc::downgrade(&panel);
        panel.changes.connect_row_activated(move |_, row| {
            if let Some(p) = w.upgrade() {
                p.show_file_diff(row.widget_name().to_string());
            }
        });
        let w = Rc::downgrade(&panel);
        list.connect_activate(move |_, pos| {
            let Some(p) = w.upgrade() else { return };
            if let Some(obj) = p.log.item(pos).and_downcast::<glib::BoxedAnyObject>() {
                let entry = obj.borrow::<Rc<(Commit, Row)>>().clone();
                p.show_commit(&entry.0);
            }
        });

        // branches
        let w = Rc::downgrade(&panel);
        popover.connect_show(move |_| {
            if let Some(p) = w.upgrade() {
                p.load_branches();
            }
        });
        let (w, pop) = (Rc::downgrade(&panel), popover.downgrade());
        panel.branches.connect_row_activated(move |_, row| {
            let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            let r = row.widget_name().to_string();
            if r == format!("refs/heads/{}", p.state.borrow().branch) || p.unsaved() {
                return;
            }
            p.run("Switching…", async move {
                let name = match r.strip_prefix("refs/heads/") {
                    Some(b) => {
                        git(&top, &["switch", b]).await?;
                        b
                    }
                    // a remote branch: switch to a new local one tracking it
                    None => {
                        let rb = r.trim_start_matches("refs/remotes/");
                        git(&top, &["switch", "--track", rb]).await?;
                        rb.split_once('/').map_or(rb, |(_, b)| b)
                    }
                };
                Ok(format!("Switched to {name}."))
            });
        });
        let (w, pop) = (Rc::downgrade(&panel), popover.downgrade());
        new_branch.connect_activate(move |e| {
            let name = e.text().trim().to_owned();
            let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
            if name.is_empty() {
                return;
            }
            e.set_text("");
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            // from HEAD, so the files stay as they are
            p.run("Creating the branch…", async move {
                git(&top, &["switch", "-c", &name]).await?;
                Ok(format!("Switched to the new branch {name}."))
            });
        });
        panel
    }

    pub fn set_window(&self, win: Weak<Window>) {
        *self.win.borrow_mut() = win;
    }

    fn window(&self) -> Option<Rc<Window>> {
        self.win.borrow().upgrade()
    }

    /// Show the repository holding `dir` (the project folder).
    pub fn set_dir(self: &Rc<Self>, dir: Option<PathBuf>) {
        *self.dir.borrow_mut() = dir;
        self.top.borrow_mut().take();
        self.show_status("", false);
        self.refresh();
    }

    /// Turn Git on or off (Preferences): off, nothing runs git and nothing shows its state.
    pub fn set_enabled(self: &Rc<Self>, on: bool) {
        self.enabled.set(on);
        if on {
            self.refresh();
        } else {
            self.generation.set(self.generation.get() + 1); // drop refreshes under way
            self.log.remove_all();
            self.set_repo(None, Status::default());
        }
    }

    fn top(&self) -> Option<PathBuf> {
        self.top.borrow().clone()
    }

    pub fn fetch(self: &Rc<Self>) {
        let Some(top) = self.top() else { return };
        self.run("Fetching…", async move {
            git(&top, &["fetch", "--all", "--prune"]).await?;
            Ok("Fetched.".into())
        });
    }

    /// Turned off with the panel's controls while git runs.
    pub fn add_control(&self, w: &impl IsA<gtk::Widget>) {
        self.controls.borrow_mut().push(w.clone().upcast());
    }

    /// The branch, with commits to push (↑) and pull (↓); None outside a repository.
    pub fn summary(&self) -> Option<String> {
        self.top.borrow().as_ref()?;
        let s = self.state.borrow();
        let mut text = s.branch.clone();
        if s.ahead > 0 {
            text.push_str(&format!(" ↑{}", s.ahead));
        }
        if s.behind > 0 {
            text.push_str(&format!(" ↓{}", s.behind));
        }
        Some(text)
    }

    fn show_status(&self, text: &str, error: bool) {
        // git's errors run long and would stretch the panel: the first lines here, all in the tooltip
        let lines: Vec<&str> = text.lines().collect();
        let short = if lines.len() > 3 { format!("{}\n…", lines[..3].join("\n")) } else { text.to_owned() };
        self.status.set_label(&short);
        self.status.set_tooltip_text((short != text).then_some(text));
        self.status.set_visible(!text.is_empty());
        self.status.set_css_classes(if error { &["caption", "error"] } else { &["caption", "dim-label"] });
    }

    /// Pull and switch rewrite files: not under tabs with unsaved changes,
    /// whose saving would undo them.
    fn unsaved(&self) -> bool {
        let unsaved = self.window().is_some_and(|w| w.has_unsaved());
        if unsaved {
            self.show_status("Save or close the files with unsaved changes first.", true);
        }
        unsaved
    }

    /// Run a git operation with the controls off, then show how it went.
    fn run(self: &Rc<Self>, busy: &str, op: impl Future<Output = Result<String, String>> + 'static) {
        for c in self.controls.borrow().iter() {
            c.set_sensitive(false);
        }
        self.show_status(busy, false);
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = op.await;
            for c in me.controls.borrow().iter() {
                c.set_sensitive(true);
            }
            let text = match &r {
                Ok(done) => done,
                Err(e) => e,
            };
            me.show_status(text, r.is_err());
            // started from the status bar, with the panel closed
            if let (false, Some(win), Some(first)) = (me.root.is_mapped(), me.window(), text.lines().next()) {
                win.toast(first);
            }
            // pull and switch change files: reload the tabs showing them
            if let Some(win) = me.window() {
                win.check_disk_changes();
            }
            me.refresh();
        });
    }

    fn show_none(&self, text: &str, can_init: bool) {
        self.note.set_label(text);
        self.init.set_visible(can_init);
        self.root.set_visible_child_name("none");
        self.set_repo(None, Status::default());
    }

    /// Keep the repository's state and tell the window, which colours the
    /// sidebar and, when HEAD moved, reloads the editors' change bars.
    fn set_repo(&self, top: Option<PathBuf>, s: Status) {
        let moved = *self.top.borrow() != top || self.state.borrow().oid != s.oid;
        *self.top.borrow_mut() = top;
        *self.state.borrow_mut() = s;
        if let Some(win) = self.window() {
            win.on_git_status(moved);
        }
    }

    /// Refresh once a burst of file changes (a save, a checkout) settles.
    pub fn refresh_soon(self: &Rc<Self>) {
        if self.soon.borrow().is_some() {
            return;
        }
        let w = Rc::downgrade(self);
        *self.soon.borrow_mut() = Some(glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if let Some(p) = w.upgrade() {
                p.soon.borrow_mut().take();
                p.refresh();
            }
        }));
    }

    /// Re-read the repository: its status always, the graph when it shows.
    pub fn refresh(self: &Rc<Self>) {
        if !self.enabled.get() {
            return;
        }
        let Some(dir) = self.dir.borrow().clone() else {
            return self.show_none("Open a project folder to use Git.", false);
        };
        if glib::find_program_in_path("git").is_none() {
            return self.show_none("Git isn’t installed.", false);
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let me = self.clone();
        glib::spawn_future_local(async move {
            let Ok(top) = git(&dir, &["rev-parse", "--show-toplevel"]).await else {
                if me.generation.get() == generation {
                    me.show_none("This project isn’t in a Git repository.", true);
                }
                return;
            };
            let top = PathBuf::from(top.trim());
            let status = git(&top, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"]).await
                .map(|s| parse_status(&s));
            let log = match &status {
                Ok(s) if s.unborn => Some(Ok(String::new())),
                Ok(_) if me.root.is_mapped() => Some(git(&top, &["log", "--all", "--topo-order", "-n", LOG_LIMIT, LOG_FORMAT]).await),
                _ => None,
            };
            if me.generation.get() != generation {
                return;
            }
            me.root.set_visible_child_name("repo");
            match status {
                Ok(s) => {
                    me.show_changes(&s);
                    me.set_repo(Some(top), s);
                    me.branch.set_label(&me.summary().unwrap_or_default());
                }
                Err(e) => me.show_status(&e, true),
            }
            if let Some(log) = log {
                me.show_log(parse_log(&log.unwrap_or_default()));
            }
        });
    }

    /// The sidebar's style class for each changed file and the folders above it.
    pub fn file_classes(&self) -> HashMap<PathBuf, &'static str> {
        let (Some(top), Some(dir)) = (self.top(), self.dir.borrow().clone()) else { return HashMap::new() };
        // git names files from the repository's real path; the tree, from the folder as opened
        let real = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        let Ok(prefix) = real.strip_prefix(&top) else { return HashMap::new() };
        tree_classes(&self.state.borrow().changes, prefix).into_iter().map(|(k, v)| (dir.join(k), v)).collect()
    }

    /// Give `page` the text its file has at HEAD, for its change bars;
    /// none when Git is off or the file isn't in HEAD.
    pub fn load_base(&self, page: &Rc<EditorPage>) {
        let rel = self.top().filter(|_| self.enabled.get())
            .and_then(|top| Some((page.path().strip_prefix(&top).ok()?.to_string_lossy().into_owned(), top)));
        let Some((rel, top)) = rel else { return page.set_git_base(None) };
        let page = Rc::downgrade(page);
        glib::spawn_future_local(async move {
            let base = git(&top, &["show", &format!("HEAD:{rel}")]).await.ok();
            if let Some(p) = page.upgrade() {
                p.set_git_base(base);
            }
        });
    }

    fn show_changes(self: &Rc<Self>, s: &Status) {
        self.branch.set_tooltip_text(Some(&match &s.upstream {
            _ if s.unborn => "No commits yet".into(),
            Some(u) => format!("Tracking {u}: {} to push, {} to pull. Click to switch branches", s.ahead, s.behind),
            None => "No upstream branch: Push sets one. Click to switch branches".into(),
        }));
        self.push.set_sensitive(!s.unborn); // nothing to push yet
        self.pull.set_sensitive(s.upstream.is_some());
        self.changes.remove_all();
        // set again: remove_all takes the placeholder too
        self.changes.set_placeholder(Some(&gtk::Label::builder().label("No changes").css_classes(["dim-label"]).margin_top(12).build()));
        for c in &s.changes {
            let check = gtk::CheckButton::builder().active(c.staged())
                .inconsistent(c.staged() && c.worktree != '.')
                .tooltip_text(if c.staged() { "Staged: click to unstage" } else { "Click to stage" }).build();
            let state = c.state();
            let letter = gtk::Label::builder().label(match state { '?' => 'U', 'U' => '!', s => s }.to_string())
                .width_chars(1).css_classes(["monospace", class(state)]).tooltip_text(match state {
                    '?' => "Untracked",
                    'A' => "Added",
                    'D' => "Deleted",
                    'R' => "Renamed",
                    'C' => "Copied",
                    'U' => "Conflict",
                    _ => "Modified",
                }).build();
            let name = gtk::Label::builder().label(&c.path).xalign(0.0).hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::Start).tooltip_text(format!("{}\nClick for the changes", c.path)).build();
            let row = gtk::Box::builder().spacing(8).build();
            row.append(&check);
            row.append(&letter);
            row.append(&name);
            let lrow = gtk::ListBoxRow::builder().child(&row).name(&c.path).build();
            self.changes.append(&lrow);
            let (w, path, staged, unborn) = (Rc::downgrade(self), c.path.clone(), c.staged(), s.unborn);
            check.connect_toggled(move |_| {
                let Some((p, top)) = w.upgrade().and_then(|p| p.top().map(|t| (p, t))) else { return };
                let path = path.clone();
                p.run("", async move {
                    let args: &[&str] = match (staged, unborn) {
                        (false, _) => &["add", "-A", "--", &path],
                        (true, false) => &["restore", "--staged", "--", &path],
                        (true, true) => &["rm", "-q", "-r", "--cached", "--", &path],
                    };
                    git(&top, args).await?;
                    Ok(String::new())
                });
            });
        }
        let staged = s.changes.iter().any(Change::staged);
        self.commit.set_label(if staged || s.changes.is_empty() { "Commit" } else { "Commit All" });
        self.commit.set_tooltip_text(Some(if staged { "Commit the staged changes" } else { "Stage every change and commit" }));
        self.commit.set_sensitive(!s.changes.is_empty());
    }

    fn show_log(&self, commits: Vec<Commit>) {
        let rows = layout(&commits);
        // shortcut: very wide graphs are clipped at 16 lanes
        let lanes = rows.iter().map(|r| r.width).max().unwrap_or(1).min(16);
        self.graph_width.set((lanes as f64 * LANE) as i32);
        let objs: Vec<glib::BoxedAnyObject> =
            commits.into_iter().zip(rows).map(|e| glib::BoxedAnyObject::new(Rc::new(e))).collect();
        self.log.splice(0, self.log.n_items(), &objs);
    }

    fn load_branches(self: &Rc<Self>) {
        let Some(top) = self.top() else { return };
        let me = self.clone();
        glib::spawn_future_local(async move {
            let out = git(&top, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/remotes"]).await.unwrap_or_default();
            me.branches.remove_all();
            let current = format!("refs/heads/{}", me.state.borrow().branch);
            for r in parse_branches(&out) {
                let local = r.strip_prefix("refs/heads/");
                let check = gtk::Image::from_icon_name("object-select-symbolic");
                check.set_opacity(if r == current { 1.0 } else { 0.0 });
                let label = gtk::Label::builder().label(local.unwrap_or_else(|| r.trim_start_matches("refs/remotes/")))
                    .xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
                if local.is_none() {
                    label.add_css_class("dim-label");
                    label.set_tooltip_text(Some("Remote branch: switching makes a local branch that tracks it"));
                }
                let row = gtk::Box::builder().spacing(6).build();
                row.append(&check);
                row.append(&label);
                me.branches.append(&gtk::ListBoxRow::builder().child(&row).name(&r).build());
            }
        });
    }

    /// The file at HEAD (nothing when it's new) against the file on disk (nothing when deleted).
    fn show_file_diff(self: &Rc<Self>, rel: String) {
        let Some(top) = self.top() else { return };
        let state = self.state.borrow().changes.iter().find(|c| c.path == rel).map_or('M', Change::state);
        let me = self.clone();
        glib::spawn_future_local(async move {
            let old = git(&top, &["show", &format!("HEAD:{rel}")]).await.unwrap_or_default();
            let path = top.join(&rel);
            let new = std::fs::read(&path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let binary = old.contains('\0') || new.contains('\0');
            let mut f = match binary {
                true => FileDiff::new(&rel).note("Binary file: not shown"),
                false => parse_diff(&unified_diff(&old, &new, &rel)).pop().unwrap_or_else(|| FileDiff::new(&rel).finish()),
            };
            f.status = if state == '?' { 'A' } else { state };
            show_diff(me.root.upcast_ref(), me.window(), &rel, None, vec![f], path.is_file().then_some(path));
        });
    }

    fn show_commit(self: &Rc<Self>, c: &Commit) {
        let Some(top) = self.top() else { return };
        let esc = |s: &str| glib::markup_escape_text(s).to_string();
        let when = glib::DateTime::from_unix_local(c.time).ok().and_then(|d| d.format("%c").ok()).map(|d| d.to_string()).unwrap_or_default();
        let head = format!("<b>{}</b>", esc(&c.subject));
        let byline = format!("<small>{} &lt;{}&gt; · {} · {}</small>", esc(&c.author), esc(&c.email), esc(&when), c.hash);
        let (me, hash, subject) = (self.clone(), c.hash.clone(), c.subject.clone());
        glib::spawn_future_local(async move {
            let body = git(&top, &["show", "-s", "--format=%b", &hash]).await.unwrap_or_default();
            // a merge shows what it brought in: its changes against the first parent
            let diff = git(&top, &["show", "--format=", "--patch", "-M", "--no-color", "--no-ext-diff", "--no-textconv", "--diff-merges=first-parent", &hash]).await;
            let (files, summary) = match diff {
                Ok(d) => {
                    let files = parse_diff(&d);
                    let (a, r) = files.iter().fold((0, 0), |(a, r), f| (a + f.added, r + f.removed));
                    let summary = match files.len() {
                        0 => "No files changed".to_owned(),
                        n => format!("{n} file{} changed, +{a} −{r}", if n == 1 { "" } else { "s" }),
                    };
                    (files, summary)
                }
                Err(e) => (Vec::new(), e),
            };
            let body = body.trim();
            let info = format!("{head}{}\n\n{byline}\n<small>{}</small>",
                               if body.is_empty() { String::new() } else { format!("\n\n{}", esc(body)) }, esc(&summary));
            show_diff(me.root.upcast_ref(), me.window(), &subject, Some(info), files, None);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_status_reads_branch_and_changes() {
        let out = "# branch.oid 1234\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
                   1 .M N... 100644 100644 100644 aaa bbb src/a file.typ\0\
                   2 R. N... 100644 100644 100644 aaa bbb R100 new.typ\0old.typ\0\
                   ? notes.txt\0";
        let s = parse_status(out);
        assert_eq!(parse_status("u AA N... 100644 100644 100644 100644 a b c both.typ\0").changes,
                   vec![Change { path: "both.typ".into(), index: 'U', worktree: 'U' }]);
        assert_eq!((s.branch.as_str(), s.upstream.as_deref(), s.ahead, s.behind, s.unborn), ("main", Some("origin/main"), 2, 1, false));
        assert_eq!(s.changes, vec![
            Change { path: "src/a file.typ".into(), index: '.', worktree: 'M' },
            Change { path: "new.typ".into(), index: 'R', worktree: '.' },
            Change { path: "notes.txt".into(), index: '?', worktree: '?' },
        ]);
        assert!(parse_status("# branch.oid (initial)\0# branch.head main\0").unborn);
        assert_eq!(s.oid, "1234");
    }

    fn commit(hash: &str, parents: &[&str]) -> Commit {
        Commit { hash: hash.into(), parents: parents.iter().map(|p| p.to_string()).collect(), author: String::new(),
                 email: String::new(), time: 0, refs: vec![], subject: String::new() }
    }

    #[test]
    fn layout_draws_branches_and_merges() {
        // m merges b into a; both come from r
        let rows = layout(&[commit("m", &["a", "b"]), commit("a", &["r"]), commit("b", &["r"]), commit("r", &[])]);
        assert_eq!(rows, vec![
            Row { lane: 0, top: vec![], bottom: vec![(0, 0), (0, 1)], width: 2 },
            Row { lane: 0, top: vec![(0, 0), (1, 1)], bottom: vec![(1, 1), (0, 0)], width: 2 },
            Row { lane: 1, top: vec![(0, 0), (1, 1)], bottom: vec![(0, 0), (1, 1)], width: 2 },
            Row { lane: 0, top: vec![(0, 0), (1, 0)], bottom: vec![], width: 2 },
        ]);
    }

    #[test]
    fn line_changes_marks_added_changed_and_deleted_lines() {
        // b changed, d added; then a line deleted between a and c
        assert_eq!(line_changes("a\nb\nc\n", "a\nB\nc\nd\n"), vec![0, MODIFIED, 0, ADDED, 0]);
        assert_eq!(line_changes("a\nb\nc\n", "a\nc\n"), vec![0, DELETED, 0]);
        // the last lines deleted: the notch sits on the last line
        assert_eq!(line_changes("a\nb\n", "a\n"), vec![0, DELETED]);
        assert_eq!(line_changes("", ""), vec![0]);
    }

    #[test]
    fn tree_classes_colour_files_and_their_folders() {
        let ch = |path: &str, index, worktree| Change { path: path.into(), index, worktree };
        let m = tree_classes(&[ch("doc/a.typ", '.', 'M'), ch("doc/new.typ", '?', '?'), ch("doc/fig/x.png", 'U', 'U'),
                               ch("old.typ", 'D', '.'), ch("gone/b.typ", '.', 'D'), ch("other/c.typ", '.', 'M')], Path::new(""));
        let get = |p: &str| m.get(Path::new(p)).copied();
        assert_eq!((get("doc/a.typ"), get("doc/new.typ"), get("old.typ")), (Some("warning"), Some("success"), Some("error")));
        // a folder takes its most serious change; a deleted file only marks its folder changed
        assert_eq!((get("doc"), get("doc/fig"), get("gone")), (Some("error"), Some("error"), Some("warning")));
        // relative to a project in a subfolder of the repository
        let sub = tree_classes(&[ch("doc/a.typ", '.', 'M'), ch("other/c.typ", '.', 'M')], Path::new("doc"));
        assert_eq!(sub.into_iter().collect::<Vec<_>>(), vec![(PathBuf::from("a.typ"), "warning")]);
    }

    #[test]
    fn parse_branches_lists_local_then_untracked_remote() {
        let out = "refs/heads/main\nrefs/heads/feature/x\nrefs/remotes/origin/HEAD\nrefs/remotes/origin/main\n\
                   refs/remotes/origin/feature/x\nrefs/remotes/origin/fix\n";
        assert_eq!(parse_branches(out), ["refs/heads/main", "refs/heads/feature/x", "refs/remotes/origin/fix"]);
    }

    #[test]
    fn parse_diff_reads_files_hunks_and_lines() {
        let out = "diff --git a/doc/a file.typ b/doc/a file.typ\nindex 1..2 100644\n--- a/doc/a file.typ\n+++ b/doc/a file.typ\n\
                   @@ -1,3 +1,2 @@ = Title\n keep\n--- a rule\n-Hello world.\n+Hello there.\n\\ No newline at end of file\n\
                   diff --git a/new.typ b/new.typ\nnew file mode 100644\n--- /dev/null\n+++ b/new.typ\n@@ -0,0 +1 @@\n+x\n\
                   diff --git a/old.typ b/moved.typ\nsimilarity index 100%\nrename from old.typ\nrename to moved.typ\n\
                   diff --git a/fig.png b/fig.png\nBinary files a/fig.png and b/fig.png differ\n\
                   diff --git a/doc.pdf b/doc.pdf\n--- a/doc.pdf\n+++ b/doc.pdf\n@@ -1 +1 @@\n-%PDF\n+%PDF\0\x01\n";
        let files = parse_diff(out);
        let summary: Vec<(&str, char, u32, u32, usize)> =
            files.iter().map(|f| (f.path.as_str(), f.status, f.added, f.removed, f.lines.len())).collect();
        assert_eq!(summary, [("doc/a file.typ", 'M', 1, 2, 5), ("new.typ", 'A', 1, 0, 2), ("moved.typ", 'R', 0, 0, 1),
                             ("fig.png", 'M', 0, 0, 1), ("doc.pdf", 'M', 0, 0, 1)]);
        let a = &files[0].lines;
        assert_eq!((a[0].kind, a[0].text.as_str()), (LineKind::Hunk, "@@ -1,3 +1,2 @@ = Title"));
        // a removed line that starts with "--" is a line, not a file header
        assert_eq!((a[2].kind, a[2].text.as_str(), a[2].old, a[2].new), (LineKind::Removed, "-- a rule", Some(2), None));
        assert_eq!((a[4].kind, a[4].old, a[4].new), (LineKind::Added, None, Some(2)));
        // the paired lines mark the word that changed
        fn word(l: &DiffLine) -> Vec<&str> {
            l.words.iter().map(|&(s, e)| &l.text[s..e]).collect()
        }
        assert_eq!((word(&a[3]), word(&a[4])), (vec!["world."], vec!["there."]));
        assert_eq!(files[2].from.as_deref(), Some("old.typ"));
        // a NUL in a "text" diff is a binary file: GTK can't show it
        assert_eq!((files[4].lines[0].kind, files[4].lines[0].text.as_str()), (LineKind::Note, "Binary file: not shown"));
        // what unified_diff writes, without `diff --git`
        let own = parse_diff(&unified_diff("a\nb\n", "a\nc\n", "x.typ"));
        assert_eq!((own.len(), own[0].path.as_str(), own[0].added, own[0].removed), (1, "x.typ", 1, 1));
    }

    #[test]
    fn parse_log_reads_records() {
        let out = "abc\x1fdef 123\x1fAda\x1fada@x\x1f1700000000\x1fHEAD -> main, tag: v1\x1fFix it\x1e\n\
                   def\x1f\x1fAda\x1fada@x\x1f1690000000\x1f\x1fStart\x1e\n";
        let log = parse_log(out);
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].parents.len(), log[0].refs.clone(), log[0].subject.as_str()), (2, vec!["HEAD -> main".into(), "tag: v1".into()], "Fix it"));
        assert!(log[1].parents.is_empty() && log[1].refs.is_empty());
    }
}
