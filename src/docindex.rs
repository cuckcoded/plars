//! The Documentation tab: the table of contents of typst.app/docs, read from
//! the site's own navigation and saved for offline use.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::universe::{background, cache_dir, fetch};
use crate::util::{write_atomic, DOCS_URL};

#[derive(Debug, Default, PartialEq)]
pub struct Node {
    pub title: String,
    /// Full URL; none for a section heading like "Library".
    pub url: Option<String>,
    pub children: Vec<Arc<Node>>,
}

/// The entries of the docs' navigation (`<nav class="folding">`): nested
/// `<ul>`s of `<li><a href>`, with plain `<li class="category">` headings.
pub fn parse_nav(html: &str) -> Vec<Arc<Node>> {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<nav class=\"folding\"") else { return Vec::new() };
    let end = lower[start..].find("</nav>").map_or(html.len(), |e| start + e);
    let tags = regex::Regex::new(r#"(?is)<(/?)(ul|li|a)\b([^>]*)>|<[^>]*>|([^<]+)"#).unwrap();
    let href = regex::Regex::new(r#"(?i)\bhref="([^"]*)""#).unwrap();
    let (mut lists, mut items): (Vec<Vec<Arc<Node>>>, Vec<Node>) = (Vec::new(), Vec::new());
    let (mut top, mut in_a) = (Vec::new(), false);
    for c in tags.captures_iter(&html[start..end]) {
        let closing = c.get(1).is_some_and(|m| !m.is_empty());
        match (c.get(2).map(|m| m.as_str().to_ascii_lowercase()).as_deref(), closing) {
            (Some("ul"), false) => lists.push(Vec::new()),
            (Some("ul"), true) => {
                let list = lists.pop().unwrap_or_default();
                match items.last_mut() {
                    Some(li) => li.children = list,
                    // the first top-level list holds search results, empty here
                    None if !list.is_empty() => top = list,
                    None => {}
                }
            }
            (Some("li"), false) => items.push(Node::default()),
            (Some("li"), true) => {
                if let (Some(li), Some(list)) = (items.pop(), lists.last_mut()) {
                    if !li.title.is_empty() {
                        list.push(Arc::new(li));
                    }
                }
            }
            (Some("a"), false) => {
                in_a = true;
                if let (Some(li), Some(h)) = (items.last_mut(), href.captures(&c[3])) {
                    let h = unescape(&h[1]);
                    li.url = Some(if h.starts_with('/') { format!("https://typst.app{h}") } else { h });
                }
            }
            (Some("a"), true) => in_a = false,
            _ => {
                let Some(text) = c.get(4) else { continue };
                // link text, or the bare text of a heading
                if let Some(li) = items.last_mut().filter(|li| li.title.is_empty() && (in_a || li.url.is_none())) {
                    li.title = unescape(text.as_str().trim());
                }
            }
        }
    }
    top
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&#x27;", "'").replace("&amp;", "&")
}

/// The contents: the copy saved on disk while it's under a week old (and
/// `refresh` is false), else the site's, falling back to the saved copy
/// offline. The note says when the saved copy stands in.
fn load(refresh: bool) -> Result<(Vec<Arc<Node>>, Option<String>), String> {
    let path = cache_dir().join("docs-index.html");
    let saved = || std::fs::read(&path).ok().map(|d| parse_nav(&String::from_utf8_lossy(&d))).filter(|n| !n.is_empty());
    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 7 * 24 * 3600);
    if fresh && !refresh {
        if let Some(nodes) = saved() {
            return Ok((nodes, None));
        }
    }
    let err = match fetch(DOCS_URL) {
        Ok(data) => {
            let nodes = parse_nav(&String::from_utf8_lossy(&data));
            if !nodes.is_empty() {
                if let Err(e) = write_atomic(&path, &data) {
                    eprintln!("plars: could not save the documentation index: {e}");
                }
                return Ok((nodes, None));
            }
            "couldn’t find its table of contents".to_owned()
        }
        Err(e) => e.to_string(),
    };
    match saved() {
        Some(nodes) => Ok((nodes, Some(format!("Showing the list saved earlier: typst.app {err}")))),
        None => Err(format!("Couldn’t load the documentation index from typst.app: {err}")),
    }
}

type Entry = (Arc<Node>, String);

fn entries(nodes: &[Arc<Node>], trail: &str) -> gio::ListStore {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    for n in nodes {
        store.append(&glib::BoxedAnyObject::new((n.clone(), trail.to_owned())));
    }
    store
}

fn tree(store: gio::ListStore) -> gtk::TreeListModel {
    gtk::TreeListModel::new(store, false, false, |o| {
        let entry = o.downcast_ref::<glib::BoxedAnyObject>()?;
        let (node, _) = &*entry.borrow::<Entry>();
        (!node.children.is_empty()).then(|| entries(&node.children, "").upcast())
    })
}

/// Every page whose title contains `query`, with where it sits ("Reference › Model").
fn matches(nodes: &[Arc<Node>], trail: &str, query: &str, out: &mut Vec<Entry>) {
    for n in nodes {
        if n.url.is_some() && n.title.to_lowercase().contains(query) {
            out.push((n.clone(), trail.to_owned()));
        }
        let t = if trail.is_empty() { n.title.clone() } else { format!("{trail} › {}", n.title) };
        matches(&n.children, &t, query, out);
    }
}

/// The tab. `on_open` gets the URL of a page that's clicked.
pub fn docs_index(on_open: impl Fn(&str) + 'static) -> gtk::Widget {
    let root = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(6).build();
    let search = gtk::SearchEntry::builder().placeholder_text("Search the documentation").hexpand(true).build();
    let reload = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Reload from typst.app").build();
    let top = gtk::Box::builder().spacing(6).margin_start(6).margin_end(6).build();
    top.append(&search);
    top.append(&reload);
    root.append(&top);
    let status = gtk::Label::builder().wrap(true).xalign(0.0).margin_start(12).margin_end(12)
        .css_classes(["dim-label", "caption"]).visible(false).build();
    root.append(&status);

    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let bx = gtk::Box::builder().orientation(gtk::Orientation::Vertical).valign(gtk::Align::Center).build();
        bx.append(&gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
        bx.append(&gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim-label", "caption"]).build());
        item.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&gtk::TreeExpander::builder().child(&bx).build()));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else { return };
        let expander = item.child().and_downcast::<gtk::TreeExpander>().unwrap();
        expander.set_list_row(Some(&row));
        let Some(entry) = row.item().and_downcast::<glib::BoxedAnyObject>() else { return };
        let (node, trail) = &*entry.borrow::<Entry>();
        let bx = expander.child().unwrap();
        let title = bx.first_child().and_downcast::<gtk::Label>().unwrap();
        let sub = bx.last_child().and_downcast::<gtk::Label>().unwrap();
        title.set_label(&node.title);
        let heading: &[&str] = if node.url.is_none() { &["dim-label", "caption-heading"] } else { &[] };
        title.set_css_classes(heading);
        sub.set_label(trail);
        sub.set_visible(!trail.is_empty());
        item.set_activatable(node.url.is_some() || !node.children.is_empty());
    });
    let selection = gtk::SingleSelection::builder().autoselect(false).can_unselect(true).build();
    let list = gtk::ListView::builder().model(&selection).factory(&factory).single_click_activate(true)
        .css_classes(["navigation-sidebar"]).build();
    list.connect_activate(move |lv, pos| {
        let Some(row) = lv.model().and_then(|m| m.item(pos)).and_downcast::<gtk::TreeListRow>() else { return };
        let Some(entry) = row.item().and_downcast::<glib::BoxedAnyObject>() else { return };
        let (node, _) = &*entry.borrow::<Entry>();
        if let Some(url) = &node.url {
            on_open(url);
        }
        if !node.children.is_empty() {
            row.set_expanded(!row.is_expanded());
        }
    });
    root.append(&gtk::ScrolledWindow::builder().vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).child(&list).build());

    let nodes: Rc<std::cell::RefCell<Vec<Arc<Node>>>> = Rc::default();
    let show = {
        let (nodes, selection, search) = (nodes.clone(), selection.clone(), search.clone());
        move || {
            let query = search.text().trim().to_lowercase();
            let nodes = nodes.borrow();
            let store = if query.is_empty() {
                entries(&nodes, "")
            } else {
                let mut found = Vec::new();
                matches(&nodes, "", &query, &mut found);
                let store = gio::ListStore::new::<glib::BoxedAnyObject>();
                for e in found {
                    store.append(&glib::BoxedAnyObject::new(e));
                }
                store
            };
            selection.set_model(Some(&tree(store)));
        }
    };
    let s = show.clone();
    search.connect_search_changed(move |_| s());
    let load_into = Rc::new({
        let (nodes, status, reload) = (nodes.clone(), status.clone(), reload.clone());
        move |refresh: bool| {
            status.set_label("Loading…");
            status.set_visible(true);
            reload.set_sensitive(false);
            let (nodes, status, reload, show) = (nodes.clone(), status.clone(), reload.clone(), show.clone());
            background(move || load(refresh), move |r| {
                reload.set_sensitive(true);
                match r {
                    Ok((n, note)) => {
                        *nodes.borrow_mut() = n;
                        status.set_label(note.as_deref().unwrap_or(""));
                        status.set_visible(note.is_some());
                        show();
                    }
                    Err(e) => status.set_label(&e),
                }
            });
        }
    });
    let l = load_into.clone();
    reload.connect_clicked(move |_| l(true));
    // fetched when the tab is first shown, not at every start
    let loaded = Cell::new(false);
    root.connect_map(move |_| {
        if !loaded.replace(true) {
            load_into(false);
        }
    });
    root.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_nav_reads_the_docs_contents() {
        // shaped like typst.app/docs: a header nav first, upper-case tags
        let html = r#"<nav><ul><li><a href="/">Home</a></li></ul></nav>
            <NAV class="folding"><DIV class="search"><INPUT/></DIV><UL id="search-results"></UL>
            <UL><LI aria-expanded="false"><A href="/docs/" aria-current="page">Overview</A></LI>
            <LI><A href="/docs/reference/">Reference</A><BUTTON><IMG alt="Expand"/></BUTTON>
              <UL><LI class="category">Library</LI>
                <LI><A href="/docs/reference/model/">Model</A>
                  <UL><LI><A href="/docs/reference/model/cite/">Cite &amp; Quote</A></LI></UL></LI>
              </UL></LI></UL></NAV><footer><a href="/x">X</a></footer>"#;
        let leaf = |t: &str, u: &str, c: Vec<Arc<Node>>| Arc::new(Node { title: t.into(), url: Some(format!("https://typst.app{u}")), children: c });
        assert_eq!(parse_nav(html), vec![
            leaf("Overview", "/docs/", vec![]),
            leaf("Reference", "/docs/reference/", vec![
                Arc::new(Node { title: "Library".into(), url: None, children: vec![] }),
                leaf("Model", "/docs/reference/model/", vec![leaf("Cite & Quote", "/docs/reference/model/cite/", vec![])]),
            ]),
        ]);
        let mut found = Vec::new();
        matches(&parse_nav(html), "", "cite", &mut found);
        assert_eq!(found.iter().map(|(n, t)| (n.title.as_str(), t.as_str())).collect::<Vec<_>>(), [("Cite & Quote", "Reference › Model")]);
    }
}
