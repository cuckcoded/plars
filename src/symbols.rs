//! The Symbols tab: every symbol of Typst's `sym` and `emoji` modules, to
//! search, browse by kind and insert at the cursor.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};
use typst::foundations::Value;
use typst::syntax::{LinkedNode, Side, SyntaxKind};
use typst::{Library, LibraryExt};

struct Sym {
    /// e.g. `sym.arrow.r.long`
    name: String,
    glyph: String,
    kind: &'static str,
}

const KINDS: [&str; 11] =
    ["All", "Operators", "Arrows", "Greek", "Letters", "Punctuation", "Shapes", "Currency", "Spaces", "Other", "Emoji"];

/// A rough kind from the Unicode block: Typst's own grouping (comments in
/// codex's source) doesn't survive into the library.
fn kind(c: char) -> &'static str {
    match c as u32 {
        _ if c.is_whitespace() => "Spaces",
        0x200B..=0x200F | 0x2060..=0x206F | 0xFEFF => "Spaces",
        0x2B | 0x3C..=0x3E | 0x7C | 0x7E | 0xAC | 0xB1 | 0xD7 | 0xF7 => "Operators",
        0x24 | 0xA2..=0xA5 | 0x20A0..=0x20CF => "Currency",
        0x21..=0x2F | 0x3A..=0x40 | 0x5B..=0x60 | 0x7B..=0x7D | 0xA1..=0xBF | 0x2010..=0x205E | 0x2308..=0x230B
        | 0x2329..=0x232A | 0x23B4..=0x23B5 | 0x23DC..=0x23E1 | 0x27E6..=0x27EF | 0x2983..=0x2998 | 0x29FC..=0x29FD
        | 0x2E00..=0x2E7F | 0x3008..=0x301B => "Punctuation",
        0x2190..=0x21FF | 0x27F0..=0x27FF | 0x2900..=0x297F | 0x2B00..=0x2B11 | 0x2B30..=0x2B4F | 0x1F800..=0x1F8FF => "Arrows",
        0x2200..=0x22FF | 0x2A00..=0x2AFF | 0x27C0..=0x27E5 | 0x2980..=0x29FF => "Operators",
        0x0370..=0x03FF | 0x1F00..=0x1FFF | 0x1D6A8..=0x1D7CB => "Greek",
        0x41..=0x5A | 0x61..=0x7A | 0xC0..=0x24F | 0x0400..=0x05FF | 0x2070..=0x209F | 0x2100..=0x214F
        | 0x1D400..=0x1D7FF => "Letters",
        0x25A0..=0x25FF | 0x2B12..=0x2B2F | 0x2B50..=0x2B59 | 0x2500..=0x259F | 0x1F780..=0x1F7FF => "Shapes",
        _ => "Other",
    }
}

fn all_symbols() -> Vec<Sym> {
    let lib = Library::builder().build();
    let mut out = Vec::new();
    for module in ["sym", "emoji"] {
        let Some(Value::Module(m)) = lib.global.scope().get(module).map(|b| b.read()) else { continue };
        for (name, binding) in m.scope().iter() {
            let Value::Symbol(s) = binding.read() else { continue };
            if binding.deprecation().is_some() {
                continue;
            }
            for (mods, glyph, deprecated) in s.variants() {
                if deprecated.is_some() {
                    continue;
                }
                let name = std::iter::once(module).chain(std::iter::once(name.as_str())).chain(mods).collect::<Vec<_>>().join(".");
                let kind = if module == "emoji" { "Emoji" } else { kind(glyph.chars().next().unwrap_or(' ')) };
                out.push(Sym { name, glyph: glyph.to_owned(), kind });
            }
        }
    }
    out
}

/// How to write symbol `name` (`sym.arrow.r`, `emoji.cat`) at byte `offset`
/// of Typst source `text`: as `#sym.arrow.r` in markup, `arrow.r` in math,
/// `sym.arrow.r` in code, and the character itself in strings, raw text and
/// comments.
pub fn snippet(text: &str, offset: usize, name: &str, glyph: &str) -> String {
    #[derive(PartialEq)]
    enum Mode { Markup, Math, Code, Literal }
    let root = typst::syntax::parse(text);
    let leaf = LinkedNode::new(&root).leaf_at(offset, Side::Before);
    let mode = leaf.as_ref().map_or(Mode::Markup, |leaf| {
        let inside = leaf.offset() < offset && offset < leaf.offset() + leaf.len();
        if matches!(leaf.kind(), SyntaxKind::LineComment | SyntaxKind::BlockComment) || (inside && leaf.kind() == SyntaxKind::Str) {
            return Mode::Literal;
        }
        // just past a closing bracket or `$`, the cursor is outside its group
        let closing = matches!(leaf.kind(), SyntaxKind::RightParen | SyntaxKind::RightBrace | SyntaxKind::RightBracket)
            || (leaf.kind() == SyntaxKind::Dollar && leaf.next_sibling().is_none() && leaf.prev_sibling().is_some());
        let mut node = leaf.parent().cloned();
        if closing && !inside {
            node = node.and_then(|n| n.parent().cloned());
        }
        while let Some(n) = node {
            match n.kind() {
                SyntaxKind::Raw => return Mode::Literal,
                SyntaxKind::Equation | SyntaxKind::Math => return Mode::Math,
                SyntaxKind::Markup => return Mode::Markup,
                SyntaxKind::Code | SyntaxKind::CodeBlock | SyntaxKind::Args | SyntaxKind::Array
                | SyntaxKind::Dict | SyntaxKind::Parenthesized => return Mode::Code,
                _ => node = n.parent().cloned(),
            }
        }
        Mode::Markup
    });
    let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let (before, after) = (text[..offset].chars().next_back(), text[offset..].chars().next());
    // keep it from running into the text around it
    let pad = |s: String| {
        let s = if ident(before) { format!(" {s}") } else { s };
        if ident(after) || after == Some('.') { format!("{s} ") } else { s }
    };
    match mode {
        Mode::Literal => glyph.to_owned(),
        Mode::Math => pad(name.strip_prefix("sym.").map_or(format!("#{name}"), str::to_owned)),
        Mode::Code => pad(name.to_owned()),
        Mode::Markup if ident(after) || matches!(after, Some('-' | '.' | '(' | '[')) => format!("#{name};"),
        Mode::Markup => format!("#{name}"),
    }
}

/// The tab. `on_pick` gets a symbol's name and character when it's clicked.
pub fn symbol_library(on_pick: impl Fn(&str, &str) + 'static) -> gtk::Widget {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let search = gtk::SearchEntry::builder().placeholder_text("Search symbols").hexpand(true).build();
    let kinds = gtk::DropDown::from_strings(&KINDS);
    kinds.set_tooltip_text(Some("Kind of symbol"));
    let top = gtk::Box::builder().spacing(6).margin_start(6).margin_end(6).build();
    top.append(&search);
    top.append(&kinds);
    root.append(&top);

    // built on first show: a Typst library takes a moment
    let syms: Rc<RefCell<Vec<Sym>>> = Rc::default();
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let query = Rc::new(RefCell::new((String::new(), 0u32)));
    let (q, s) = (query.clone(), syms.clone());
    let filter = gtk::CustomFilter::new(move |o| {
        let i = *o.downcast_ref::<glib::BoxedAnyObject>().unwrap().borrow::<usize>();
        let (text, kind) = &*q.borrow();
        let syms = s.borrow();
        let sym = &syms[i];
        (*kind == 0 || sym.kind == KINDS[*kind as usize])
            && (sym.glyph == *text || text.split_whitespace().all(|t| sym.name.to_lowercase().contains(t)))
    });
    let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));

    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = gtk::Label::builder().width_request(40).height_request(40).build();
        item.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&label));
    });
    let s = syms.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let (Some(label), Some(obj)) = (item.child().and_downcast::<gtk::Label>(), item.item().and_downcast::<glib::BoxedAnyObject>()) else { return };
        let syms = s.borrow();
        let sym = &syms[*obj.borrow::<usize>()];
        let shown = if sym.kind == "Spaces" { "␣" } else { &sym.glyph };
        label.set_markup(&format!("<span size='x-large'>{}</span>", glib::markup_escape_text(shown)));
        let codes: Vec<String> = sym.glyph.chars().map(|c| format!("U+{:04X}", c as u32)).collect();
        label.set_tooltip_text(Some(&format!("{}  {}\n{}", sym.glyph, sym.name, codes.join(" "))));
    });
    let grid = gtk::GridView::builder()
        .model(&gtk::NoSelection::new(Some(filtered.clone())))
        .factory(&factory)
        .min_columns(4).max_columns(20)
        .single_click_activate(true)
        .build();
    let s = syms.clone();
    grid.connect_activate(move |g, pos| {
        let Some(obj) = g.model().and_then(|m| m.item(pos)).and_downcast::<glib::BoxedAnyObject>() else { return };
        let syms = s.borrow();
        let sym = &syms[*obj.borrow::<usize>()];
        on_pick(&sym.name, &sym.glyph);
    });
    let empty = gtk::Label::builder().label("No symbols match.").css_classes(["dim-label"]).margin_top(24).visible(false).build();
    let e = empty.clone();
    filtered.connect_items_changed(move |m, _, _, _| e.set_visible(m.n_items() == 0));
    root.append(&empty);
    root.append(&gtk::ScrolledWindow::builder().vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).child(&grid).build());

    let changed = {
        let (query, filter, search, kinds) = (query.clone(), filter.clone(), search.clone(), kinds.clone());
        move || {
            *query.borrow_mut() = (search.text().trim().to_lowercase(), kinds.selected());
            filter.changed(gtk::FilterChange::Different);
        }
    };
    let c = changed.clone();
    search.connect_search_changed(move |_| c());
    kinds.connect_selected_notify(move |_| changed());
    root.connect_map(move |_| {
        if syms.borrow().is_empty() {
            *syms.borrow_mut() = all_symbols();
            let objs: Vec<glib::BoxedAnyObject> = (0..syms.borrow().len()).map(glib::BoxedAnyObject::new).collect();
            store.extend_from_slice(&objs);
        }
    });
    root.set_margin_top(6);
    root.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with `|` marking the cursor
    fn at(text: &str, name: &str) -> String {
        let offset = text.find('|').unwrap();
        snippet(&text.replace('|', ""), offset, name, "→")
    }

    #[test]
    fn snippet_fits_the_mode_at_the_cursor() {
        assert_eq!(at("Hello | world", "sym.arrow.r"), "#sym.arrow.r");
        assert_eq!(at("Hello |world", "sym.arrow.r"), "#sym.arrow.r;");
        assert_eq!(at("$ a | b $", "sym.arrow.r"), "arrow.r");
        assert_eq!(at("$a|$", "sym.arrow.r"), " arrow.r");
        assert_eq!(at("$ a |$", "emoji.cat"), "#emoji.cat");
        assert_eq!(at("$x$|", "sym.arrow.r"), "#sym.arrow.r");
        assert_eq!(at("#let x = (|)", "sym.arrow.r"), "sym.arrow.r");
        assert_eq!(at("#f(1)| after", "sym.arrow.r"), "#sym.arrow.r");
        assert_eq!(at("#f[a | b]", "sym.arrow.r"), "#sym.arrow.r");
        assert_eq!(at("#let s = \"a|b\"", "sym.arrow.r"), "→");
        assert_eq!(at("// note |", "sym.arrow.r"), "→");
        assert_eq!(at("```\ncode | here\n```", "sym.arrow.r"), "→");
    }

    #[test]
    fn library_has_symbols_of_every_kind() {
        let syms = all_symbols();
        let arrow = syms.iter().find(|s| s.name == "sym.arrow.r.long").unwrap();
        assert_eq!((arrow.glyph.as_str(), arrow.kind), ("⟶", "Arrows"));
        assert_eq!(syms.iter().find(|s| s.name == "sym.alpha").unwrap().kind, "Greek");
        for k in &KINDS[1..] {
            assert!(syms.iter().any(|s| s.kind == *k), "no symbol of kind {k}");
        }
    }
}
