//! Shared helpers: tinymist lookup, URIs, LSP <-> GtkTextIter positions.

use std::path::{Path, PathBuf};

use gtk::prelude::*;
use gtk::{gio, glib};
use serde_json::Value;

/// How Plars introduces itself when downloading packages and the package index.
pub const USER_AGENT: &str = concat!("plars/", env!("CARGO_PKG_VERSION"));
pub const DOCS_URL: &str = "https://typst.app/docs/";

pub fn find_tinymist(configured: &str) -> Option<String> {
    let env = std::env::var("PLARS_TINYMIST").unwrap_or_default();
    for cand in [configured, env.as_str()] {
        if !cand.is_empty() && is_executable(Path::new(cand)) {
            return Some(cand.to_owned());
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(TINYMIST);
            if is_executable(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    let home = glib::home_dir();
    for dir in [".local/bin", ".cargo/bin"] {
        let cand = home.join(dir).join(TINYMIST);
        if is_executable(&cand) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

const TINYMIST: &str = if cfg!(windows) { "tinymist.exe" } else { "tinymist" };

pub fn path_to_uri(path: &Path) -> String {
    gio::File::for_path(path).uri().to_string()
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    gio::File::for_uri(uri).path()
}

pub fn is_typst(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "typ")
}

// LSP positions are (line, UTF-16 code unit); GTK iters count code points.

pub fn lsp_position(buf: &impl IsA<gtk::TextBuffer>, it: &gtk::TextIter) -> Value {
    let mut start = *it;
    start.set_line_offset(0);
    let text = buf.as_ref().text(&start, it, true);
    let units: usize = text.chars().map(char::len_utf16).sum();
    serde_json::json!({ "line": it.line(), "character": units })
}

pub fn iter_at_lsp(buf: &impl IsA<gtk::TextBuffer>, line: i64, character: i64) -> gtk::TextIter {
    let buf = buf.as_ref();
    if line >= buf.line_count() as i64 {
        return buf.end_iter();
    }
    let Some(mut it) = buf.iter_at_line(line.max(0) as i32) else { return buf.end_iter() };
    let mut end = it;
    if !end.ends_line() {
        end.forward_to_line_end();
    }
    let text = buf.text(&it, &end, true);
    let (mut units, mut chars) = (0i64, 0i32);
    for ch in text.chars() {
        if units >= character {
            break;
        }
        units += ch.len_utf16() as i64;
        chars += 1;
    }
    it.set_line_offset(chars);
    it
}

pub fn pos_of(v: &Value) -> (i64, i64) {
    (v["line"].as_i64().unwrap_or(0), v["character"].as_i64().unwrap_or(0))
}

pub fn range_iters(buf: &impl IsA<gtk::TextBuffer>, range: &Value) -> (gtk::TextIter, gtk::TextIter) {
    let (sl, sc) = pos_of(&range["start"]);
    let (el, ec) = pos_of(&range["end"]);
    (iter_at_lsp(buf, sl, sc), iter_at_lsp(buf, el, ec))
}

/// Apply LSP TextEdits bottom-most first so earlier ranges stay valid.
pub fn apply_text_edits(buf: &impl IsA<gtk::TextBuffer>, edits: &[Value]) {
    let buf = buf.as_ref();
    let mut edits: Vec<&Value> = edits.iter().collect();
    edits.sort_by_key(|e| pos_of(&e["range"]["start"]));
    buf.begin_user_action();
    for e in edits.into_iter().rev() {
        let (mut s, mut en) = range_iters(buf, &e["range"]);
        let mark = buf.create_mark(None, &s, true);
        buf.delete(&mut s, &mut en);
        let mut at = buf.iter_at_mark(&mark);
        buf.insert(&mut at, e["newText"].as_str().unwrap_or_default());
        buf.delete_mark(&mark);
    }
    buf.end_user_action();
}

/// A piece of Markdown that gets its own widget: text as Pango markup, a
/// code block, or a horizontal rule.
#[derive(Debug, PartialEq)]
pub enum MdBlock {
    Text(String),
    Code(String),
    Rule,
}

/// Markdown as tinymist writes it for hovers and completion docs, as blocks.
pub fn markdown_blocks(md: &str) -> Vec<MdBlock> {
    use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    fn flush(text: &mut String, blocks: &mut Vec<MdBlock>) {
        let t = text.trim();
        if !t.is_empty() {
            blocks.push(MdBlock::Text(t.to_owned()));
        }
        text.clear();
    }
    let (mut blocks, mut text, mut code) = (Vec::new(), String::new(), None::<String>);
    // per open list: the number of its next item, None for bullets
    let mut lists: Vec<Option<u64>> = Vec::new();
    for ev in Parser::new_ext(md, Options::ENABLE_STRIKETHROUGH) {
        if let Some(c) = code.as_mut() {
            match ev {
                Event::Text(t) => c.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    // Typst's doc examples: `>>>` lines only run, `<<< ` lines are only shown
                    let shown: Vec<&str> = c.lines().filter(|l| !l.starts_with(">>>"))
                        .map(|l| l.strip_prefix("<<< ").unwrap_or(l)).collect();
                    blocks.push(MdBlock::Code(shown.join("\n")));
                    code = None;
                }
                _ => {}
            }
            continue;
        }
        match ev {
            Event::Start(Tag::CodeBlock(_)) => {
                flush(&mut text, &mut blocks);
                code = Some(String::new());
            }
            Event::Rule => {
                flush(&mut text, &mut blocks);
                blocks.push(MdBlock::Rule);
            }
            Event::End(TagEnd::Paragraph) => text.push_str(if lists.is_empty() { "\n\n" } else { "\n" }),
            Event::Start(Tag::Heading { level: HeadingLevel::H1, .. }) => text.push_str("<span size='large' weight='bold'>"),
            Event::End(TagEnd::Heading(HeadingLevel::H1)) => text.push_str("</span>\n\n"),
            Event::Start(Tag::Heading { .. }) => text.push_str("<b>"),
            Event::End(TagEnd::Heading(_)) => text.push_str("</b>\n\n"),
            Event::Start(Tag::List(first)) => lists.push(first),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                if lists.is_empty() {
                    text.push('\n');
                }
            }
            Event::Start(Tag::Item) => {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&"    ".repeat(lists.len().saturating_sub(1)));
                match lists.last_mut() {
                    Some(Some(n)) => {
                        text.push_str(&format!("{n}. "));
                        *n += 1;
                    }
                    _ => text.push_str("• "),
                }
            }
            Event::End(TagEnd::Item) if !text.ends_with('\n') => text.push('\n'),
            Event::Start(Tag::Emphasis) => text.push_str("<i>"),
            Event::End(TagEnd::Emphasis) => text.push_str("</i>"),
            Event::Start(Tag::Strong) => text.push_str("<b>"),
            Event::End(TagEnd::Strong) => text.push_str("</b>"),
            Event::Start(Tag::Strikethrough) => text.push_str("<s>"),
            Event::End(TagEnd::Strikethrough) => text.push_str("</s>"),
            Event::Start(Tag::Link { dest_url, .. }) => text.push_str(&format!("<a href=\"{}\">", esc(&dest_url))),
            Event::End(TagEnd::Link) => text.push_str("</a>"),
            Event::Code(c) => text.push_str(&format!("<tt>{}</tt>", esc(&c))),
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => text.push_str(&esc(&t)),
            Event::SoftBreak => text.push(' '),
            Event::HardBreak => text.push('\n'),
            _ => {}
        }
    }
    flush(&mut text, &mut blocks);
    blocks
}

/// The same Markdown as one piece of markup, for a single label.
pub fn markdown_to_pango(md: &str) -> String {
    markdown_blocks(md).into_iter()
        .filter_map(|b| match b {
            MdBlock::Text(t) => Some(t),
            MdBlock::Code(c) => Some(format!("<tt>{}</tt>", glib::markup_escape_text(&c))),
            MdBlock::Rule => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn basename(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn relative(p: &Path, root: Option<&Path>) -> String {
    root.and_then(|r| p.strip_prefix(r).ok())
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

/// `p`, or if that's taken the first free `stem 2.ext`, `stem 3.ext`, …
pub fn free_name(p: &Path) -> PathBuf {
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    std::iter::once(p.to_path_buf())
        .chain((2..).map(|i| p.with_file_name(format!("{stem} {i}{ext}"))))
        .find(|c| !c.exists())
        .unwrap()
}

/// Write `data` to `path` through a temporary file, so an interrupted write
/// never leaves half a file. Keeps the file's permissions (a script stays
/// executable) and writes through a symlink rather than replacing it.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // hidden, so the file tree never shows it
    let tmp = path.with_file_name(format!(".{}.plars-tmp", basename(&path)));
    std::fs::write(&tmp, data)?;
    if let Ok(m) = std::fs::metadata(&path) {
        std::fs::set_permissions(&tmp, m.permissions())?;
    }
    std::fs::rename(&tmp, &path)
}

/// Copy a file or a whole folder; symlinks are copied as links, never followed.
pub fn copy_all(from: &gio::File, to: &gio::File) -> Result<(), glib::Error> {
    let nofollow = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
    if from.query_file_type(nofollow, gio::Cancellable::NONE) != gio::FileType::Directory {
        return from.copy(to, gio::FileCopyFlags::NOFOLLOW_SYMLINKS, gio::Cancellable::NONE, None);
    }
    to.make_directory(gio::Cancellable::NONE)?;
    for info in from.enumerate_children("standard::name", nofollow, gio::Cancellable::NONE)? {
        let name = info?.name();
        copy_all(&from.child(&name), &to.child(&name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_all_copies_folders_next_to_a_free_name() {
        let tmp = std::env::temp_dir().join(format!("plars-test-{}", std::process::id()));
        let src = tmp.join("a.d");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/x.typ"), "hi").unwrap();

        let to = free_name(&src);
        assert_eq!(to, tmp.join("a 2.d"));
        copy_all(&gio::File::for_path(&src), &gio::File::for_path(&to)).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("sub/x.typ")).unwrap(), "hi");
        assert_eq!(free_name(&src), tmp.join("a 3.d"));
        // never overwrites
        assert!(copy_all(&gio::File::for_path(&src), &gio::File::for_path(&to)).is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn markdown_blocks_from_a_tinymist_hover() {
        // shortened from tinymist's hover on `lorem`
        let md = "```typc\nlet lorem(\n  words: int,\n) = str;\n```\n\n---\n\nCreates blind text.\n\n\
                  This yields a _Lorem Ipsum_ text of `words` words.\n\n## Example\n\n\
                  ```typ\n>>> #set page(width: 5cm)\n= Blind Text\n#lorem(30)\n```\n\n\
                  # Positional Parameters\n\n- one\n- two & <more>\n\n---\n\n\
                  [Open docs](https://typst.app/docs/reference/text/lorem/?a=1&b=2)";
        assert_eq!(markdown_blocks(md), vec![
            MdBlock::Code("let lorem(\n  words: int,\n) = str;".into()),
            MdBlock::Rule,
            MdBlock::Text("Creates blind text.\n\nThis yields a <i>Lorem Ipsum</i> text of <tt>words</tt> words.\n\n\
                           <b>Example</b>".into()),
            MdBlock::Code("= Blind Text\n#lorem(30)".into()),
            MdBlock::Text("<span size='large' weight='bold'>Positional Parameters</span>\n\n\
                           • one\n• two &amp; &lt;more&gt;".into()),
            MdBlock::Rule,
            MdBlock::Text("<a href=\"https://typst.app/docs/reference/text/lorem/?a=1&amp;b=2\">Open docs</a>".into()),
        ]);
        assert_eq!(markdown_to_pango("Hi `x`\n\n```\na<b\n```"), "Hi <tt>x</tt>\n\n<tt>a&lt;b</tt>");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("plars-test-atomic-{}", std::process::id()));
        let script = tmp.join("build.sh");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = tmp.join("link.sh");
        std::os::unix::fs::symlink(&script, &link).unwrap();

        write_atomic(&link, b"new").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "new");
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);
        // a new file in a new folder, and no temporary file left behind
        write_atomic(&tmp.join("sub/new.typ"), b"x").unwrap();
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 3);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
