//! Typst Universe: browse, search, filter and bookmark the packages and
//! templates on packages.typst.org, start projects from templates, and manage
//! the packages on this computer (your local packages and Typst's download
//! cache).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::LazyLock;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use serde::Deserialize;
use typst::syntax::package::{PackageSpec, PackageVersion};
use typst_kit::downloader::{Downloader, SystemDownloader};
use typst_kit::packages::{FsPackages, SystemPackages};
#[cfg(feature = "webkit")]
use webkit6::prelude::*;

use crate::settings::Settings;
use crate::util::{copy_all, write_atomic, USER_AGENT};
use crate::window::Window;

const REGISTRY: &str = "https://packages.typst.org/preview";
/// READMEs come from the registry's source repository, where the relative
/// images in them resolve too.
const SOURCES: &str = "https://raw.githubusercontent.com/typst/packages/main/packages/preview";
const WEBSITE: &str = "https://typst.app/universe/package";
/// As Typst Universe lists them: package categories, then template ones.
const CATEGORIES: [&[&str]; 2] = [
    &["components", "visualization", "model", "layout", "text", "languages", "scripting", "integration", "utility", "fun"],
    &["book", "report", "paper", "thesis", "poster", "flyer", "presentation", "cv", "office"],
];
const YEAR: i64 = 365 * 24 * 3600;

// ------------------------------------------------------------------ data

/// One release of a package, as the registry index lists it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    name: String,
    version: String,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    license: String,
    #[serde(default)]
    description: String,
    repository: Option<String>,
    homepage: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    disciplines: Vec<String>,
    compiler: Option<String>,
    template: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    updated_at: i64,
}

/// A package and its releases, newest first.
struct Package {
    releases: Vec<Release>,
}

impl Package {
    fn latest(&self) -> &Release {
        &self.releases[0]
    }

    fn is_template(&self) -> bool {
        self.latest().template.is_some()
    }

    fn first_released(&self) -> i64 {
        self.releases.last().map_or(0, |r| r.updated_at)
    }
}

/// Group the index's releases by package (newest first), packages by name.
/// Entries this version can't read are skipped, as typst-kit does.
fn parse_index(data: &[u8]) -> Result<Vec<Package>, String> {
    let values: Vec<serde_json::Value> = serde_json::from_slice(data).map_err(|e| format!("Unreadable package index: {e}"))?;
    let mut by_name: BTreeMap<String, Vec<(PackageVersion, Release)>> = BTreeMap::new();
    for v in values {
        let Ok(r) = Release::deserialize(v) else { continue };
        let Ok(version) = r.version.parse::<PackageVersion>() else { continue };
        by_name.entry(r.name.clone()).or_default().push((version, r));
    }
    Ok(by_name
        .into_values()
        .map(|mut rs| {
            rs.sort_by(|a, b| b.0.cmp(&a.0));
            Package { releases: rs.into_iter().map(|(_, r)| r).collect() }
        })
        .collect())
}

/// A search: words that must each appear in a package, best in its name,
/// and optionally `author:"Some One"` (or `author:someone`).
struct Query {
    words: Vec<String>,
    author: Option<String>,
}

impl Query {
    fn parse(text: &str) -> Query {
        let mut text = text.to_lowercase();
        let mut author = None;
        if let Some(at) = text.find("author:") {
            let rest = &text[at + "author:".len()..];
            let (who, len) = match rest.strip_prefix('"') {
                Some(r) => {
                    let end = r.find('"').unwrap_or(r.len());
                    (&r[..end], (end + 2).min(rest.len()))
                }
                None => {
                    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                    (&rest[..end], end)
                }
            };
            author = Some(who.to_owned()).filter(|a| !a.is_empty());
            text.replace_range(at..at + "author:".len() + len, " ");
        }
        Query { words: text.split_whitespace().map(str::to_owned).collect(), author }
    }

    /// How well `r` matches, or None if it doesn't.
    fn score(&self, r: &Release) -> Option<u32> {
        let has = |list: &[String], w: &str| list.iter().any(|x| x.to_lowercase().contains(w));
        if let Some(a) = &self.author {
            if !has(&r.authors, a) {
                return None;
            }
        }
        let (name, desc) = (r.name.to_lowercase(), r.description.to_lowercase());
        let mut score = 0;
        for w in &self.words {
            score += if name == *w {
                100
            } else if name.starts_with(w.as_str()) {
                50
            } else if name.contains(w.as_str()) {
                30
            } else if has(&r.keywords, w) {
                20
            } else if desc.contains(w.as_str()) {
                10
            } else if has(&r.authors, w) {
                5
            } else {
                return None;
            };
        }
        Some(score)
    }
}

/// "computer-science" → "Computer Science", "cv" → "CV".
fn label(slug: &str) -> String {
    if slug == "cv" {
        return "CV".into();
    }
    slug.split('-')
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// "Name <https://…>" → ("Name", Some(url)).
fn author(s: &str) -> (&str, Option<&str>) {
    match s.split_once(" <") {
        Some((name, rest)) => (name.trim(), rest.strip_suffix('>').filter(|u| u.starts_with("http"))),
        None => (s.trim(), None),
    }
}

pub fn date(ts: i64) -> String {
    glib::DateTime::from_unix_local(ts)
        .and_then(|d| d.format("%-d %B %Y"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

// --------------------------------------------------------------- network

pub fn fetch(url: &str) -> std::io::Result<Vec<u8>> {
    static DOWNLOADER: LazyLock<SystemDownloader> = LazyLock::new(|| SystemDownloader::new(USER_AGENT));
    DOWNLOADER.download(&(), url)
}

/// Run `work` on gio's I/O thread pool, then `done` with its result here.
pub fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    glib::spawn_future_local(async move {
        if let Ok(v) = gio::spawn_blocking(work).await {
            done(v);
        }
    });
}

pub fn cache_dir() -> PathBuf {
    glib::user_cache_dir().join("plars")
}

/// The package list: the copy saved on disk while it's under a day old (and
/// `refresh` is false), else the registry's, falling back to the saved copy
/// offline. The note says when the saved copy stands in.
fn load_index(refresh: bool) -> Result<(Vec<Package>, Option<String>), String> {
    let path = cache_dir().join("universe-index.json");
    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 24 * 3600);
    if fresh && !refresh {
        if let Ok(pkgs) = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|d| parse_index(&d)) {
            return Ok((pkgs, None));
        }
    }
    match fetch(&format!("{REGISTRY}/index.json")) {
        Ok(data) => {
            let pkgs = parse_index(&data)?;
            if let Err(e) = write_atomic(&path, &data) {
                eprintln!("plars: could not save the package index: {e}");
            }
            Ok((pkgs, None))
        }
        Err(e) => {
            let data = std::fs::read(&path).map_err(|_| format!("Couldn’t reach Typst Universe ({e})"))?;
            Ok((parse_index(&data)?, Some(format!("Offline: showing the package list saved earlier ({e})"))))
        }
    }
}

/// Fetch thumbnail `file` (e.g. `name-1.0.0-small.webp`; kept on disk), at
/// most `width` pixels wide, and hand it to `done`.
fn thumbnail(file: String, width: u32, done: impl FnOnce(gdk::Texture) + 'static) {
    background(
        move || {
            let path = cache_dir().join("thumbnails").join(&file);
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(_) => {
                    let d = fetch(&format!("{REGISTRY}/thumbnails/{file}")).ok()?;
                    let _ = write_atomic(&path, &d);
                    d
                }
            };
            let img = image::load_from_memory(&data).ok()?;
            let img = if img.width() > width { img.thumbnail(width, u32::MAX) } else { img }.into_rgba8();
            Some((img.width(), img.height(), img.into_raw()))
        },
        move |img| {
            let Some((w, h, rgba)) = img else { return };
            let bytes = glib::Bytes::from_owned(rgba);
            done(gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &bytes, w as usize * 4).upcast());
        },
    );
}

// -------------------------------------------------------- local packages

/// A package version on disk.
#[derive(Clone)]
struct Installed {
    namespace: String,
    name: String,
    version: String,
    dir: PathBuf,
    description: String,
    template: bool,
}

impl Installed {
    fn spec(&self) -> String {
        format!("@{}/{}:{}", self.namespace, self.name, self.version)
    }
}

/// The packages under a Typst package directory (`namespace/name/version`).
fn installed(root: &Path) -> Vec<Installed> {
    let dirs = |p: &Path| -> Vec<(String, PathBuf)> {
        let mut v: Vec<_> = std::fs::read_dir(p).into_iter().flatten().flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(n, _)| !n.starts_with('.')) // typst-kit's unfinished downloads
            .collect();
        v.sort();
        v
    };
    let mut out = Vec::new();
    for (namespace, ns_dir) in dirs(root) {
        for (name, name_dir) in dirs(&ns_dir) {
            let mut versions = dirs(&name_dir);
            versions.sort_by_key(|(v, _)| std::cmp::Reverse(v.parse::<PackageVersion>().ok()));
            for (version, dir) in versions {
                let manifest: toml::Table = std::fs::read_to_string(dir.join("typst.toml")).ok()
                    .and_then(|s| s.parse().ok()).unwrap_or_default();
                let description = manifest.get("package").and_then(|p| p.get("description"))
                    .and_then(|d| d.as_str()).unwrap_or_default().to_owned();
                let template = manifest.contains_key("template");
                out.push(Installed { namespace: namespace.clone(), name: name.clone(), version, dir, description, template });
            }
        }
    }
    out
}

fn dir_size(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| dir_size(&e.path())).sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Where Typst keeps downloaded Universe packages.
fn cache_root() -> Option<PathBuf> {
    FsPackages::system_cache().map(|p| p.path().to_path_buf())
}

/// Where your own packages go (`@local/…` and any other namespace).
fn data_root() -> Option<PathBuf> {
    FsPackages::system_data().map(|p| p.path().to_path_buf())
}

/// Start a new package (optionally a template) in `dir`.
fn scaffold(dir: &Path, name: &str, version: &str, template: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(dir.parent().unwrap_or(dir))?;
    std::fs::create_dir(dir)?; // fails rather than touch an existing package
    let mut manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nentrypoint = \"lib.typ\"\nauthors = []\ndescription = \"\"\n"
    );
    std::fs::write(dir.join("lib.typ"), "// Everything defined here can be imported by documents.\n\n#let template(doc) = {\n  set text(size: 11pt)\n  doc\n}\n")?;
    if template {
        manifest.push_str("\n[template]\npath = \"template\"\nentrypoint = \"main.typ\"\n");
        std::fs::create_dir(dir.join("template"))?;
        std::fs::write(dir.join("template/main.typ"), format!("#import \"@local/{name}:{version}\": template\n#show: template\n\n= Title\n"))?;
    }
    std::fs::write(dir.join("typst.toml"), manifest)
}

// ---------------------------------------------------------------- window

#[derive(Clone, Copy, PartialEq)]
pub enum Shelf {
    All,
    Packages,
    Templates,
    Bookmarks,
    Local,
}

const SHELVES: [(Shelf, &str, &str); 5] = [
    (Shelf::All, "All", "view-grid-symbolic"),
    (Shelf::Packages, "Packages", "package-x-generic-symbolic"),
    (Shelf::Templates, "Templates", "x-office-document-symbolic"),
    (Shelf::Bookmarks, "Bookmarks", "starred-symbolic"),
    (Shelf::Local, "On This Computer", "drive-harddisk-symbolic"),
];

#[derive(Default)]
struct Filters {
    sort: String,
    categories: BTreeSet<String>,
    disciplines: BTreeSet<String>,
    recent: bool,
    repo: bool,
}

pub struct Universe {
    pub window: adw::Window,
    editor: Weak<Window>,
    settings: Rc<Settings>,
    toasts: adw::ToastOverlay,
    packages: RefCell<Rc<Vec<Rc<Package>>>>,
    store: gio::ListStore,
    sidebar: gtk::ListBox,
    content_page: adw::NavigationPage,
    content: gtk::Stack,
    nav: adw::NavigationView,
    results: gtk::Stack,
    error: adw::StatusPage,
    banner: adw::Banner,
    search: gtk::SearchEntry,
    filter_btn: gtk::MenuButton,
    shelf: Cell<Shelf>,
    filters: RefCell<Filters>,
    actions: gio::SimpleActionGroup,
    disciplines: gio::Menu,
    local: adw::Bin,
}

impl Universe {
    pub fn new(editor: &Rc<Window>, settings: Rc<Settings>) -> Rc<Universe> {
        // not transient: the editor has to come to the front with a new project
        let window = adw::Window::builder().title("Typst Universe").default_width(1100).default_height(760).build();
        window.set_application(editor.widget.application().as_ref());
        let w = window.downgrade();
        editor.widget.connect_destroy(move |_| {
            if let Some(w) = w.upgrade() {
                w.close();
            }
        });
        let u = Rc::new(Universe {
            window,
            editor: Rc::downgrade(editor),
            settings,
            toasts: adw::ToastOverlay::new(),
            packages: RefCell::default(),
            store: gio::ListStore::new::<glib::BoxedAnyObject>(),
            sidebar: gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build(),
            content_page: adw::NavigationPage::builder().title("All").tag("content").build(),
            content: gtk::Stack::new(),
            nav: adw::NavigationView::new(),
            results: gtk::Stack::new(),
            error: adw::StatusPage::builder().icon_name("network-offline-symbolic").title("Typst Universe Is Unavailable").build(),
            banner: adw::Banner::new(""),
            search: gtk::SearchEntry::builder().placeholder_text("Search packages and templates").width_request(360).build(),
            filter_btn: gtk::MenuButton::builder().label("Filter").tooltip_text("Sort and filter").build(),
            shelf: Cell::new(Shelf::All),
            filters: RefCell::new(Filters { sort: "best".into(), ..Filters::default() }),
            actions: gio::SimpleActionGroup::new(),
            disciplines: gio::Menu::new(),
            local: adw::Bin::new(),
        });
        u.build();
        u.load(false);
        u
    }

    fn weak(self: &Rc<Self>) -> Weak<Universe> {
        Rc::downgrade(self)
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn build(self: &Rc<Self>) {
        // sidebar
        for (_, title, icon) in SHELVES {
            let row = gtk::Box::builder().spacing(12).build();
            row.append(&gtk::Image::from_icon_name(icon));
            row.append(&gtk::Label::new(Some(title)));
            self.sidebar.append(&row);
        }
        let w = self.weak();
        self.sidebar.connect_row_selected(move |_, row| {
            if let (Some(u), Some(row)) = (w.upgrade(), row) {
                u.open_shelf(SHELVES[row.index() as usize].0);
            }
        });
        let side_tv = adw::ToolbarView::new();
        side_tv.add_top_bar(&adw::HeaderBar::new());
        side_tv.set_content(Some(&gtk::ScrolledWindow::builder().child(&self.sidebar).build()));
        let side_page = adw::NavigationPage::builder().title("Typst Universe").child(&side_tv).build();

        // results
        let factory = gtk::SignalListItemFactory::new();
        let w = self.weak();
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::builder().spacing(12).margin_top(8).margin_bottom(8).margin_start(6).margin_end(6).build();
            let pic = gtk::Picture::builder().width_request(64).height_request(83).content_fit(gtk::ContentFit::Cover)
                .css_classes(["card"]).overflow(gtk::Overflow::Hidden).valign(gtk::Align::Start).build();
            let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(3).hexpand(true).build();
            let title = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let desc = gtk::Label::builder().xalign(0.0).wrap(true).lines(2).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let meta = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["caption", "dim-label"]).build();
            for l in [&title, &desc, &meta] {
                text.append(l);
            }
            let star = gtk::ToggleButton::builder().icon_name("non-starred-symbolic").tooltip_text("Bookmark")
                .valign(gtk::Align::Center).css_classes(["flat", "circular"]).build();
            star.connect_toggled(|b| b.set_icon_name(if b.is_active() { "starred-symbolic" } else { "non-starred-symbolic" }));
            let (w, li) = (w.clone(), item.downgrade());
            // clicked, unlike toggled, isn't emitted when bind sets the state
            star.connect_clicked(move |b| {
                let (Some(u), Some(pkg)) = (w.upgrade(), li.upgrade().and_then(|li| package_of(&li.item()?))) else { return };
                u.set_bookmark(&pkg.latest().name, b.is_active());
            });
            // a picture asks for its image's width; the clamp holds it to the slot
            row.append(&adw::Clamp::builder().maximum_size(64).tightening_threshold(64).child(&pic).build());
            row.append(&text);
            row.append(&star);
            item.set_child(Some(&row));
        });
        let w = self.weak();
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let (Some(u), Some(obj)) = (w.upgrade(), item.item()) else { return };
            let Some(pkg) = package_of(&obj) else { return };
            let r = pkg.latest();
            let row = item.child().unwrap();
            let clamp = row.first_child().and_downcast::<adw::Clamp>().unwrap();
            let pic = clamp.child().and_downcast::<gtk::Picture>().unwrap();
            let text = clamp.next_sibling().unwrap();
            let star = text.next_sibling().and_downcast::<gtk::ToggleButton>().unwrap();
            let title = text.first_child().and_downcast::<gtk::Label>().unwrap();
            let desc = title.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let meta = desc.next_sibling().and_downcast::<gtk::Label>().unwrap();
            title.set_markup(&format!("<b>{}</b>  <span alpha='55%'>{}</span>",
                glib::markup_escape_text(&r.name), glib::markup_escape_text(&r.version)));
            desc.set_label(&r.description);
            let mut bits: Vec<String> = r.categories.iter().map(|c| label(c)).collect();
            bits.extend(r.authors.first().map(|a| author(a).0.to_owned()));
            bits.push(date(r.updated_at));
            meta.set_label(&bits.join(" · "));
            star.set_active(u.is_bookmarked(&r.name));
            pic.set_paintable(gdk::Paintable::NONE);
            clamp.set_visible(pkg.is_template());
            if pkg.is_template() {
                let (li, pic) = (item.downgrade(), pic.downgrade());
                thumbnail(format!("{}-{}-small.webp", r.name, r.version), 128, move |tex| {
                    // the row may show another package by now
                    if let (Some(li), Some(pic)) = (li.upgrade(), pic.upgrade()) {
                        if li.item().as_ref() == Some(&obj) {
                            pic.set_paintable(Some(&tex));
                        }
                    }
                });
            }
        });
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(self.store.clone())))
            .factory(&factory)
            .single_click_activate(true)
            .build();
        let w = self.weak();
        list.connect_activate(move |_, pos| {
            let Some(u) = w.upgrade() else { return };
            if let Some(pkg) = u.store.item(pos).and_then(|o| package_of(&o)) {
                u.show_package(&pkg, 0);
            }
        });
        let empty = adw::StatusPage::builder().icon_name("system-search-symbolic").title("Nothing Found")
            .description("Try other words or fewer filters.").build();
        let retry = gtk::Button::builder().label("Try Again").halign(gtk::Align::Center).css_classes(["pill"]).build();
        let w = self.weak();
        retry.connect_clicked(move |_| {
            if let Some(u) = w.upgrade() {
                u.load(true);
            }
        });
        self.error.set_child(Some(&retry));
        self.results.add_named(&adw::Spinner::builder().width_request(48).height_request(48).halign(gtk::Align::Center).valign(gtk::Align::Center).build(), Some("loading"));
        self.results.add_named(&self.error, Some("error"));
        self.results.add_named(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build(), Some("list"));
        self.results.add_named(&empty, Some("empty"));

        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&self.search));
        header.pack_end(&self.filter_btn);
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Reload the package list").build();
        let w = self.weak();
        refresh.connect_clicked(move |_| {
            if let Some(u) = w.upgrade() {
                u.load(true);
            }
        });
        header.pack_end(&refresh);
        let w = self.weak();
        self.search.connect_search_changed(move |_| {
            if let Some(u) = w.upgrade() {
                u.refilter();
            }
        });
        let results_tv = adw::ToolbarView::new();
        results_tv.add_top_bar(&header);
        results_tv.add_top_bar(&self.banner);
        results_tv.set_content(Some(&self.results));
        self.nav.add(&adw::NavigationPage::builder().title("Typst Universe").tag("results").child(&results_tv).build());
        self.build_filters();

        self.content.add_named(&self.nav, Some("browse"));
        self.content.add_named(&self.local, Some("local"));
        self.content_page.set_child(Some(&self.content));
        let split = adw::NavigationSplitView::builder().sidebar(&side_page).content(&self.content_page)
            .min_sidebar_width(200.0).max_sidebar_width(240.0).build();
        self.toasts.set_child(Some(&split));
        self.window.set_content(Some(&self.toasts));
        self.window.insert_action_group("u", Some(&self.actions));
        self.sidebar.select_row(self.sidebar.row_at_index(0).as_ref());
    }

    /// The sort and filter menu, and the actions behind it.
    fn build_filters(self: &Rc<Self>) {
        let w = self.weak();
        let sort = gio::SimpleAction::new_stateful("sort", Some(glib::VariantTy::STRING), &"best".to_variant());
        sort.connect_change_state(move |a, v| {
            let (Some(u), Some(v)) = (w.upgrade(), v) else { return };
            a.set_state(v);
            u.filters.borrow_mut().sort = v.get::<String>().unwrap_or_default();
            u.refilter();
        });
        self.actions.add_action(&sort);
        self.add_toggle("recent", |f, on| f.recent = on);
        self.add_toggle("repo", |f, on| f.repo = on);
        let w = self.weak();
        let clear = gio::SimpleAction::new("clear", None);
        clear.connect_activate(move |_, _| {
            let Some(u) = w.upgrade() else { return };
            for name in u.actions.list_actions() {
                let a = u.actions.lookup_action(&name).unwrap();
                if a.state().is_some_and(|s| s.get::<bool>() == Some(true)) {
                    a.change_state(&false.to_variant());
                }
            }
        });
        self.actions.add_action(&clear);

        let menu = gio::Menu::new();
        let sorts = gio::Menu::new();
        for (l, a) in [("Best Match", "u.sort::best"), ("Last Updated", "u.sort::updated"), ("Newest", "u.sort::new")] {
            sorts.append(Some(l), Some(a));
        }
        menu.append_section(Some("Sort"), &sorts);
        let cats = gio::Menu::new();
        for (title, slugs) in [("Packages", CATEGORIES[0]), ("Templates", CATEGORIES[1])] {
            let section = gio::Menu::new();
            for slug in slugs {
                let s = slug.to_string();
                self.add_toggle(&format!("cat-{slug}"), move |f, on| toggle_in(&mut f.categories, &s, on));
                section.append(Some(&label(slug)), Some(&format!("u.cat-{slug}")));
            }
            cats.append_section(Some(title), &section);
        }
        let groups = gio::Menu::new();
        groups.append_submenu(Some("Categories"), &cats);
        groups.append_submenu(Some("Disciplines"), &self.disciplines);
        menu.append_section(Some("Filter"), &groups);
        let only = gio::Menu::new();
        only.append(Some("Only Updated in the Last Year"), Some("u.recent"));
        only.append(Some("Only With a Repository"), Some("u.repo"));
        only.append(Some("Clear Filters"), Some("u.clear"));
        menu.append_section(None, &only);
        self.filter_btn.set_menu_model(Some(&menu));
    }

    /// A check item `u.<name>` that sets a filter and searches again.
    fn add_toggle(self: &Rc<Self>, name: &str, apply: impl Fn(&mut Filters, bool) + 'static) {
        if self.actions.has_action(name) {
            return;
        }
        let act = gio::SimpleAction::new_stateful(name, None, &false.to_variant());
        let w = self.weak();
        act.connect_change_state(move |a, v| {
            let (Some(u), Some(v)) = (w.upgrade(), v) else { return };
            a.set_state(v);
            apply(&mut u.filters.borrow_mut(), v.get::<bool>() == Some(true));
            u.refilter();
        });
        self.actions.add_action(&act);
    }

    fn load(self: &Rc<Self>, refresh: bool) {
        if self.packages.borrow().is_empty() {
            self.results.set_visible_child_name("loading");
        }
        let w = self.weak();
        background(move || load_index(refresh), move |res| {
            let Some(u) = w.upgrade() else { return };
            match res {
                Ok((pkgs, note)) => {
                    u.banner.set_title(note.as_deref().unwrap_or(""));
                    u.banner.set_revealed(note.is_some());
                    let disciplines: BTreeSet<&String> = pkgs.iter().flat_map(|p| &p.latest().disciplines).collect();
                    u.disciplines.remove_all();
                    for d in disciplines {
                        let s = d.clone();
                        u.add_toggle(&format!("disc-{d}"), move |f, on| toggle_in(&mut f.disciplines, &s, on));
                        u.disciplines.append(Some(&label(d)), Some(&format!("u.disc-{d}")));
                    }
                    *u.packages.borrow_mut() = Rc::new(pkgs.into_iter().map(Rc::new).collect());
                    u.refilter();
                }
                Err(e) if u.packages.borrow().is_empty() => {
                    u.error.set_description(Some(&e));
                    u.results.set_visible_child_name("error");
                }
                Err(e) => u.toast(&e),
            }
        });
    }

    pub fn open_shelf(self: &Rc<Self>, shelf: Shelf) {
        let i = SHELVES.iter().position(|s| s.0 == shelf).unwrap();
        if self.sidebar.selected_row().map(|r| r.index()) != Some(i as i32) {
            self.sidebar.select_row(self.sidebar.row_at_index(i as i32).as_ref()); // comes back here
            return;
        }
        self.shelf.set(shelf);
        self.content_page.set_title(SHELVES[i].1);
        if shelf == Shelf::Local {
            self.content.set_visible_child_name("local");
            self.rebuild_local();
        } else {
            self.content.set_visible_child_name("browse");
            self.nav.pop_to_tag("results");
            self.refilter();
        }
    }

    fn refilter(&self) {
        let pkgs = self.packages.borrow().clone();
        if pkgs.is_empty() {
            return;
        }
        let q = Query::parse(&self.search.text());
        let f = self.filters.borrow();
        let n = f.categories.len() + f.disciplines.len() + f.recent as usize + f.repo as usize;
        self.filter_btn.set_label(&if n == 0 { "Filter".into() } else { format!("Filter ({n})") });
        let shelf = self.shelf.get();
        let bookmarks: HashSet<String> = self.settings.get().bookmarks.iter().cloned().collect();
        let now = glib::DateTime::now_utc().map_or(0, |d| d.to_unix());
        let mut hits: Vec<(u32, &Rc<Package>)> = pkgs.iter()
            .filter(|p| {
                let r = p.latest();
                (match shelf {
                    Shelf::Packages => !p.is_template(),
                    Shelf::Templates => p.is_template(),
                    Shelf::Bookmarks => bookmarks.contains(&r.name),
                    Shelf::All | Shelf::Local => true,
                }) && (f.categories.is_empty() || r.categories.iter().any(|c| f.categories.contains(c)))
                    && (f.disciplines.is_empty() || r.disciplines.iter().any(|d| f.disciplines.contains(d)))
                    && (!f.recent || now - r.updated_at < YEAR)
                    && (!f.repo || r.repository.is_some())
            })
            .filter_map(|p| Some((q.score(p.latest())?, p)))
            .collect();
        match f.sort.as_str() {
            "updated" => hits.sort_by_key(|(_, p)| std::cmp::Reverse(p.latest().updated_at)),
            "new" => hits.sort_by_key(|(_, p)| std::cmp::Reverse(p.first_released())),
            _ => hits.sort_by_key(|(s, _)| std::cmp::Reverse(*s)), // stable: ties stay by name
        }
        let objs: Vec<glib::BoxedAnyObject> = hits.into_iter().map(|(_, p)| glib::BoxedAnyObject::new(p.clone())).collect();
        self.store.splice(0, self.store.n_items(), &objs);
        self.results.set_visible_child_name(if objs.is_empty() { "empty" } else { "list" });
    }

    fn is_bookmarked(&self, name: &str) -> bool {
        self.settings.get().bookmarks.iter().any(|b| b == name)
    }

    fn set_bookmark(&self, name: &str, on: bool) {
        self.settings.set("bookmarks", |d| {
            d.bookmarks.retain(|b| b != name);
            if on {
                d.bookmarks.push(name.to_owned());
            }
        });
        if self.shelf.get() == Shelf::Bookmarks {
            self.refilter();
        }
    }

    /// Search again from a link on a package's page.
    fn search_for(self: &Rc<Self>, text: &str) {
        self.search.set_text(text);
        self.nav.pop_to_tag("results");
    }

    fn set_filter(self: &Rc<Self>, action: &str) {
        self.actions.change_action_state(action, &true.to_variant());
        self.nav.pop_to_tag("results");
    }

    fn find(&self, name: &str) -> Option<Rc<Package>> {
        self.packages.borrow().iter().find(|p| p.latest().name == name).cloned()
    }

    fn new_project(&self, spec: &str, name: &str) {
        if let Some(editor) = self.editor.upgrade() {
            crate::dialogs::new_project_dialog(&editor, spec, name).present(Some(&self.window));
        }
    }

    // ---------------------------------------------------------- package page

    /// Push the page of release `idx` of `pkg`.
    fn show_package(self: &Rc<Self>, pkg: &Rc<Package>, idx: usize) {
        let r = &pkg.releases[idx];
        let latest = pkg.latest();
        let spec = format!("@preview/{}:{}", r.name, r.version);

        let side = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(18)
            .margin_top(18).margin_bottom(18).margin_start(18).margin_end(18).build();
        if r.template.is_some() {
            let pic = gtk::Picture::builder().height_request(320).content_fit(gtk::ContentFit::Contain).build();
            let p = pic.downgrade();
            thumbnail(format!("{}-{}-small.webp", r.name, r.version), 640, move |tex| {
                if let Some(p) = p.upgrade() {
                    p.set_paintable(Some(&tex));
                }
            });
            side.append(&pic);
        }
        let head = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
        head.append(&gtk::Label::builder().label(&r.name).xalign(0.0).wrap(true).css_classes(["title-1"]).build());
        let version = if idx == 0 { r.version.clone() } else { format!("{} (newest is {})", r.version, latest.version) };
        head.append(&gtk::Label::builder().label(&version).xalign(0.0).css_classes(["dim-label"]).build());
        head.append(&gtk::Label::builder().label(&r.description).xalign(0.0).wrap(true).build());
        side.append(&head);

        let buttons = gtk::Box::builder().spacing(8).build();
        if r.template.is_some() {
            let b = gtk::Button::builder().label("Create Project…").css_classes(["pill", "suggested-action"]).build();
            let (w, spec, name) = (self.weak(), spec.clone(), r.name.clone());
            b.connect_clicked(move |_| {
                if let Some(u) = w.upgrade() {
                    u.new_project(&spec, &name);
                }
            });
            buttons.append(&b);
        }
        buttons.append(&self.download_button(&r.name, &r.version));
        side.append(&buttons);

        let usage = adw::PreferencesGroup::builder().title("How to Use").build();
        usage.add(&self.code_row(&format!("#import \"{spec}\"")));
        if r.template.is_some() {
            usage.add(&self.code_row(&format!("typst init {spec}")));
        }
        side.append(&usage);

        let about = adw::PreferencesGroup::builder().title("About").build();
        let prop = |title: &str, value: &str| {
            let row = adw::ActionRow::builder().title(title).subtitle(value).subtitle_selectable(true).use_markup(false).css_classes(["property"]).build();
            about.add(&row);
            row
        };
        for a in &r.authors {
            let (name, url) = author(a);
            let row = prop("Author", name);
            if let Some(url) = url {
                row.add_suffix(&link_button(url, "Author’s page"));
            }
            let more = gtk::Button::builder().icon_name("system-search-symbolic").tooltip_text("More by this author")
                .valign(gtk::Align::Center).css_classes(["flat"]).build();
            let (w, q) = (self.weak(), format!("author:\"{name}\""));
            more.connect_clicked(move |_| {
                if let Some(u) = w.upgrade() {
                    u.search_for(&q);
                }
            });
            row.add_suffix(&more);
        }
        prop("License", &r.license);
        prop("Current version", &latest.version);
        prop("Last updated", &date(latest.updated_at));
        prop("First released", &date(pkg.first_released()));
        if let Some(c) = &r.compiler {
            prop("Minimum Typst version", c);
        }
        for (title, url) in [("Repository", &r.repository), ("Homepage", &r.homepage)] {
            if let Some(url) = url {
                prop(title, url).add_suffix(&link_button(url, "Open in the web browser"));
            }
        }
        for (title, slugs, prefix) in [("Categories", &r.categories, "cat"), ("Disciplines", &r.disciplines, "disc")] {
            if slugs.is_empty() {
                continue;
            }
            let row = prop(title, "");
            let chips = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).max_children_per_line(4).valign(gtk::Align::Center).build();
            for slug in slugs {
                let b = gtk::Button::builder().label(label(slug)).tooltip_text("Show everything in it").css_classes(["flat"]).build();
                let (w, a) = (self.weak(), format!("{prefix}-{slug}"));
                b.connect_clicked(move |_| {
                    if let Some(u) = w.upgrade() {
                        u.set_filter(&a);
                    }
                });
                chips.append(&b);
            }
            row.add_suffix(&chips);
        }
        if !r.keywords.is_empty() {
            prop("Keywords", &r.keywords.join(", "));
        }
        side.append(&about);

        let history = adw::PreferencesGroup::builder().title("Version History").build();
        for (i, rel) in pkg.releases.iter().enumerate() {
            let row = adw::ActionRow::builder().title(&rel.version).subtitle(date(rel.updated_at)).activatable(i != idx).use_markup(false).build();
            if i == idx {
                row.add_suffix(&gtk::Image::from_icon_name("object-select-symbolic"));
            }
            let (w, p) = (self.weak(), pkg.clone());
            row.connect_activated(move |_| {
                if let Some(u) = w.upgrade() {
                    u.show_package(&p, i);
                }
            });
            history.add(&row);
        }
        side.append(&history);

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        body.append(&readme(self, &r.name, &r.version));
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        // hexpand set explicitly: the rows inside would otherwise make it share the width with the README
        body.append(&gtk::ScrolledWindow::builder().child(&side).width_request(380).hexpand(false).hscrollbar_policy(gtk::PolicyType::Never).build());

        let header = adw::HeaderBar::new();
        let star = gtk::ToggleButton::builder().icon_name("non-starred-symbolic").tooltip_text("Bookmark").build();
        star.connect_toggled(|b| b.set_icon_name(if b.is_active() { "starred-symbolic" } else { "non-starred-symbolic" }));
        star.set_active(self.is_bookmarked(&r.name));
        let (w, name) = (self.weak(), r.name.clone());
        star.connect_clicked(move |b| {
            if let Some(u) = w.upgrade() {
                u.set_bookmark(&name, b.is_active());
            }
        });
        header.pack_end(&star);
        header.pack_end(&link_button(&format!("{WEBSITE}/{}/{}/", r.name, r.version), "Open on typst.app"));
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&header);
        tv.set_content(Some(&body));
        self.nav.push(&adw::NavigationPage::builder().title(&r.name).child(&tv).build());
    }

    /// A line to copy, e.g. the import.
    fn code_row(&self, code: &str) -> adw::ActionRow {
        let row = adw::ActionRow::builder().title(code).title_selectable(true).use_markup(false).css_classes(["monospace"]).build();
        let copy = gtk::Button::builder().icon_name("edit-copy-symbolic").tooltip_text("Copy").valign(gtk::Align::Center).css_classes(["flat"]).build();
        let (code, t) = (code.to_owned(), self.toasts.clone());
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&code);
            t.add_toast(adw::Toast::new("Copied"));
        });
        row.add_suffix(&copy);
        row
    }

    /// Download a release into Typst's package cache for offline use, or
    /// remove the download.
    fn download_button(self: &Rc<Self>, name: &str, version: &str) -> gtk::Button {
        let dir = cache_root().map(|c| c.join("preview").join(name).join(version));
        let b = gtk::Button::builder().css_classes(["pill"]).build();
        let update = {
            let (b, dir) = (b.clone(), dir.clone());
            move || {
                let have = dir.as_ref().is_some_and(|d| d.exists());
                b.set_label(if have { "Remove Download" } else { "Download" });
                b.set_tooltip_text(Some(if have { "Remove it from Typst’s package cache" } else { "Keep a copy for working offline" }));
            }
        };
        update();
        let (w, spec) = (self.weak(), format!("@preview/{name}:{version}"));
        b.connect_clicked(move |b| {
            let (Some(u), Some(dir)) = (w.upgrade(), dir.clone()) else { return };
            if dir.exists() {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    u.toast(&e.to_string());
                }
                update();
                return;
            }
            b.set_sensitive(false);
            b.set_label("Downloading…");
            let (b, update, spec, w) = (b.clone(), update.clone(), spec.clone(), w.clone());
            background(
                move || -> Result<(), String> {
                    let spec: PackageSpec = spec.parse().map_err(|e| format!("{e}"))?;
                    SystemPackages::new(SystemDownloader::new(USER_AGENT)).obtain(&spec).map(|_| ()).map_err(|e| e.to_string())
                },
                move |res| {
                    b.set_sensitive(true);
                    update();
                    if let (Err(e), Some(u)) = (res, w.upgrade()) {
                        u.toast(&e);
                    }
                },
            );
        });
        b
    }

    // ------------------------------------------------------ on this computer

    fn rebuild_local(self: &Rc<Self>) {
        let page = adw::PreferencesPage::new();
        let ours = adw::PreferencesGroup::builder().title("Your Packages").build();
        let data = data_root();
        if let Some(d) = &data {
            ours.set_description(Some(&format!("Imported as @local/name:version. Kept in {}", d.display())));
        }
        let add = gtk::Box::builder().spacing(6).build();
        for (label, tip, local) in [("New…", "Start a package or template", true), ("Add Folder…", "Copy a package folder (with a typst.toml) in", false)] {
            let b = gtk::Button::builder().label(label).tooltip_text(tip).css_classes(["flat"]).build();
            let w = self.weak();
            b.connect_clicked(move |_| {
                if let Some(u) = w.upgrade() {
                    if local { u.new_local_package() } else { u.add_folder() }
                }
            });
            add.append(&b);
        }
        ours.set_header_suffix(Some(&add));
        let mine = data.as_deref().map(installed).unwrap_or_default();
        if mine.is_empty() {
            ours.add(&adw::ActionRow::builder().title("No local packages yet").subtitle("Make one, or add a folder you have").build());
        }
        for p in &mine {
            let row = adw::ActionRow::builder().title(p.spec()).subtitle(&p.description).use_markup(false).build();
            if p.template {
                row.add_suffix(&self.local_button("document-new-symbolic", "Create a project from this template", p, |u, p| u.new_project(&p.spec(), &p.name)));
            }
            row.add_suffix(&self.local_button("document-edit-symbolic", "Open in a new Plars window", p, |u, p| {
                if let Some(app) = u.editor.upgrade().and_then(|e| e.widget.application()) {
                    app.open(&[gio::File::for_path(&p.dir)], "");
                }
            }));
            row.add_suffix(&self.local_button("folder-open-symbolic", "Show in the file manager", p, |u, p| {
                gtk::FileLauncher::new(Some(&gio::File::for_path(&p.dir))).launch(Some(&u.window), gio::Cancellable::NONE, |_| {});
            }));
            row.add_suffix(&self.local_button("user-trash-symbolic", "Move to Trash", p, |u, p| {
                match gio::File::for_path(&p.dir).trash(gio::Cancellable::NONE) {
                    Ok(()) => u.rebuild_local(),
                    Err(e) => u.toast(e.message()),
                }
            }));
            ours.add(&row);
        }
        page.add(&ours);

        let cache = cache_root();
        let downloaded = cache.as_deref().map(installed).unwrap_or_default();
        let cached = adw::PreferencesGroup::builder().title("Downloaded from Typst Universe").build();
        if let Some(c) = &cache {
            let total: u64 = downloaded.iter().map(|p| dir_size(&p.dir)).sum();
            cached.set_description(Some(&format!("{} in {}. Removed packages are downloaded again when a document needs them.",
                glib::format_size(total), c.display())));
        }
        if downloaded.is_empty() {
            cached.add(&adw::ActionRow::builder().title("Nothing downloaded yet").build());
        }
        // shortcut: sizes are summed on the main thread; move to background if caches get huge
        for p in &downloaded {
            let row = adw::ActionRow::builder().title(p.spec()).subtitle(glib::format_size(dir_size(&p.dir))).build();
            if p.template {
                row.add_suffix(&self.local_button("document-new-symbolic", "Create a project from this template", p, |u, p| u.new_project(&p.spec(), &p.name)));
            }
            if p.namespace == "preview" && self.find(&p.name).is_some() {
                row.add_suffix(&self.local_button("go-next-symbolic", "Show on Typst Universe", p, |u, p| {
                    let pkg = u.find(&p.name).unwrap();
                    let idx = pkg.releases.iter().position(|r| r.version == p.version).unwrap_or(0);
                    u.open_shelf(Shelf::All);
                    u.show_package(&pkg, idx);
                }));
            }
            row.add_suffix(&self.local_button("user-trash-symbolic", "Remove the download", p, |u, p| {
                match std::fs::remove_dir_all(&p.dir) {
                    Ok(()) => u.rebuild_local(),
                    Err(e) => u.toast(&e.to_string()),
                }
            }));
            cached.add(&row);
        }
        page.add(&cached);

        let header = adw::HeaderBar::new();
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Look again").build();
        let w = self.weak();
        refresh.connect_clicked(move |_| {
            if let Some(u) = w.upgrade() {
                u.rebuild_local();
            }
        });
        header.pack_end(&refresh);
        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&header);
        tv.set_content(Some(&page));
        self.local.set_child(Some(&tv));
    }

    fn local_button(self: &Rc<Self>, icon: &str, tip: &str, p: &Installed, f: impl Fn(&Rc<Universe>, &Installed) + 'static) -> gtk::Button {
        let b = gtk::Button::builder().icon_name(icon).tooltip_text(tip).valign(gtk::Align::Center).css_classes(["flat"]).build();
        let (w, p) = (self.weak(), p.clone());
        b.connect_clicked(move |_| {
            if let Some(u) = w.upgrade() {
                f(&u, &p);
            }
        });
        b
    }

    fn new_local_package(self: &Rc<Self>) {
        let Some(data) = data_root() else { return };
        let name = adw::EntryRow::builder().title("Name").build();
        let version = adw::EntryRow::builder().title("Version").text("0.1.0").build();
        let template = adw::SwitchRow::builder().title("Template").subtitle("Projects can be started from it").build();
        let list = gtk::ListBox::builder().css_classes(["boxed-list"]).selection_mode(gtk::SelectionMode::None).build();
        list.append(&name);
        list.append(&version);
        list.append(&template);
        let dlg = adw::AlertDialog::builder().heading("New Local Package").body("Documents import it as @local/name:version.").extra_child(&list).build();
        dlg.add_responses(&[("cancel", "Cancel"), ("create", "Create")]);
        dlg.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dlg.set_close_response("cancel");
        let w = self.weak();
        dlg.connect_response(Some("create"), move |_, _| {
            let Some(u) = w.upgrade() else { return };
            let (n, v) = (name.text().trim().to_owned(), version.text().trim().to_owned());
            let spec = format!("@local/{n}:{v}");
            if let Err(e) = spec.parse::<PackageSpec>() {
                u.toast(&format!("{spec}: {e}"));
                return;
            }
            let dir = data.join("local").join(&n).join(&v);
            if let Err(e) = scaffold(&dir, &n, &v, template.is_active()) {
                u.toast(&format!("{spec}: {e}"));
                return;
            }
            u.rebuild_local();
            if let Some(app) = u.editor.upgrade().and_then(|e| e.widget.application()) {
                app.open(&[gio::File::for_path(&dir)], "");
            }
        });
        dlg.present(Some(&self.window));
    }

    /// Copy a package folder into the local packages, where its typst.toml says.
    fn add_folder(self: &Rc<Self>) {
        let w = self.weak();
        gtk::FileDialog::builder().title("Choose a package folder").build().select_folder(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let (Some(u), Some(src)) = (w.upgrade(), res.ok().and_then(|f| f.path())) else { return };
            let manifest: Option<toml::Table> = std::fs::read_to_string(src.join("typst.toml")).ok().and_then(|s| s.parse().ok());
            let field = |k: &str| manifest.as_ref()?.get("package")?.get(k)?.as_str().map(str::to_owned);
            let (Some(name), Some(version), Some(data)) = (field("name"), field("version"), data_root()) else {
                u.toast("That folder has no typst.toml with a package name and version");
                return;
            };
            let spec = format!("@local/{name}:{version}");
            if let Err(e) = spec.parse::<PackageSpec>() {
                u.toast(&format!("{spec}: {e}"));
                return;
            }
            let dest = data.join("local").join(&name).join(&version);
            if dest.exists() {
                u.toast(&format!("{spec} is already there"));
                return;
            }
            let res = std::fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())
                .and_then(|_| copy_all(&gio::File::for_path(&src), &gio::File::for_path(&dest)).map_err(|e| e.message().to_owned()));
            match res {
                Ok(()) => {
                    u.toast(&format!("Added {spec}"));
                    u.rebuild_local();
                }
                Err(e) => u.toast(&e),
            }
        });
    }
}

fn toggle_in(set: &mut BTreeSet<String>, item: &str, on: bool) {
    if on {
        set.insert(item.to_owned());
    } else {
        set.remove(item);
    }
}

fn package_of(obj: &glib::Object) -> Option<Rc<Package>> {
    Some(obj.downcast_ref::<glib::BoxedAnyObject>()?.borrow::<Rc<Package>>().clone())
}

fn link_button(url: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::builder().icon_name("adw-external-link-symbolic").tooltip_text(tip).valign(gtk::Align::Center).css_classes(["flat"]).build();
    let url = url.to_owned();
    b.connect_clicked(move |b| {
        let root = b.root().and_downcast::<gtk::Window>();
        gtk::UriLauncher::new(&url).launch(root.as_ref(), gio::Cancellable::NONE, |_| {});
    });
    b
}

// ---------------------------------------------------------------- README

#[cfg(feature = "webkit")]
const README_CSS: &str = "
:root { color-scheme: light dark; }
body { font: 15px/1.55 system-ui, sans-serif; margin: 24px 32px; max-width: 860px; background: transparent; }
img, video { max-width: 100%; height: auto; }
pre { padding: 12px; border-radius: 8px; overflow-x: auto; background: rgba(127,127,127,.12); }
code { font: 13px ui-monospace, monospace; }
:not(pre) > code { padding: 1px 4px; border-radius: 4px; background: rgba(127,127,127,.15); }
table { border-collapse: collapse; } td, th { border: 1px solid rgba(127,127,127,.35); padding: 4px 8px; }
blockquote { margin-left: 0; padding-left: 14px; border-left: 3px solid rgba(127,127,127,.4); opacity: .85; }
a { color: #3584e4; }
";

/// A release's README, rendered, with links opening in the browser (or here,
/// for other Typst Universe packages).
#[cfg(feature = "webkit")]
fn readme(u: &Rc<Universe>, name: &str, version: &str) -> gtk::Widget {
    let web = webkit6::WebView::builder().hexpand(true).vexpand(true).build();
    if let Some(s) = WebViewExt::settings(&web) {
        s.set_enable_javascript(false); // READMEs are untrusted
    }
    web.set_background_color(&gdk::RGBA::TRANSPARENT);
    let base = format!("{SOURCES}/{name}/{version}/");
    let w = Rc::downgrade(u);
    let b = base.clone();
    web.connect_decide_policy(move |_, decision, kind| {
        if kind != webkit6::PolicyDecisionType::NavigationAction {
            return false;
        }
        let Some(nav) = decision.downcast_ref::<webkit6::NavigationPolicyDecision>() else { return false };
        let Some(action) = nav.navigation_action() else { return false };
        let uri = action.request().and_then(|r| r.uri()).map(|u| u.to_string()).unwrap_or_default();
        if action.navigation_type() != webkit6::NavigationType::LinkClicked || uri.split('#').next() == Some(b.as_str()) {
            return false; // our own page, or a jump within it
        }
        decision.ignore();
        let Some(u) = w.upgrade() else { return true };
        let other = uri.strip_prefix(WEBSITE).and_then(|r| r.trim_matches('/').split('/').next()).and_then(|n| u.find(n));
        match other {
            Some(pkg) => u.show_package(&pkg, 0),
            None => gtk::UriLauncher::new(&uri).launch(Some(&u.window), gio::Cancellable::NONE, |_| {}),
        }
        true
    });
    web.load_html("<p style='opacity:.6;font-family:system-ui'>Loading the README…</p>", None);
    let (wv, url) = (web.downgrade(), format!("{base}README.md"));
    background(move || fetch(&url).map(|d| String::from_utf8_lossy(&d).into_owned()), move |res| {
        let Some(web) = wv.upgrade() else { return };
        let body = match res {
            Ok(md) => {
                let mut html = String::new();
                let opts = pulldown_cmark::Options::ENABLE_TABLES | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
                    | pulldown_cmark::Options::ENABLE_TASKLISTS | pulldown_cmark::Options::ENABLE_FOOTNOTES;
                pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new_ext(&md, opts));
                html
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "<p>This package has no README.</p>".into(),
            Err(e) => format!("<p>Couldn’t load the README: {}</p>", glib::markup_escape_text(&e.to_string())),
        };
        web.load_html(&format!("<!DOCTYPE html><html><head><meta charset='utf-8'><style>{README_CSS}</style></head><body>{body}</body></html>"), Some(&base));
    });
    web.upcast()
}

/// Without WebKit, the README's Markdown source.
#[cfg(not(feature = "webkit"))]
fn readme(_: &Rc<Universe>, name: &str, version: &str) -> gtk::Widget {
    use sourceview5::prelude::*;
    let buffer = sourceview5::Buffer::new(None);
    buffer.set_language(sourceview5::LanguageManager::default().language("markdown").as_ref());
    buffer.set_text("Loading the README…");
    let view = sourceview5::View::builder().buffer(&buffer).editable(false).monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar).left_margin(24).right_margin(24).top_margin(18).build();
    let url = format!("{SOURCES}/{name}/{version}/README.md");
    background(move || fetch(&url).map(|d| String::from_utf8_lossy(&d).into_owned()), move |res| {
        buffer.set_text(&res.unwrap_or_else(|e| format!("Couldn’t load the README: {e}")));
    });
    gtk::ScrolledWindow::builder().child(&view).hexpand(true).vexpand(true).build().upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_groups_releases_newest_first() {
        let data = br#"[
            {"name": "b", "version": "0.9.0", "updatedAt": 1, "template": {"path": "t"}},
            {"name": "a", "version": "0.1.0", "updatedAt": 5},
            {"name": "b", "version": "0.10.0", "updatedAt": 2, "categories": ["cv"]},
            {"name": "c", "version": "not-a-version"}
        ]"#;
        let pkgs = parse_index(data).unwrap();
        assert_eq!(pkgs.iter().map(|p| p.latest().name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(pkgs[1].latest().version, "0.10.0");
        assert_eq!(pkgs[1].first_released(), 1);
        assert!(!pkgs[1].is_template() && !pkgs[0].is_template());
        assert!(pkgs[1].releases[1].template.is_some());
    }

    #[test]
    fn query_scores_names_first_and_filters_authors() {
        let data = br#"[
            {"name": "cetz", "version": "0.1.0", "description": "Drawing", "authors": ["Johannes Wolf <https://x>"]},
            {"name": "fletcher", "version": "0.1.0", "description": "Diagrams with cetz", "authors": ["Joseph"]}
        ]"#;
        let pkgs = parse_index(data).unwrap();
        let score = |q: &str, i: usize| Query::parse(q).score(pkgs[i].latest());
        assert_eq!(score("cetz", 0), Some(100));
        assert_eq!(score("cetz", 1), Some(10));
        assert_eq!(score("cetz nope", 0), None);
        assert_eq!(score("author:\"johannes wolf\" draw", 0), Some(10));
        assert_eq!(score("author:joseph", 0), None);
        assert_eq!(score("", 1), Some(0));
        assert_eq!(author("Johannes Wolf <https://x>"), ("Johannes Wolf", Some("https://x")));
        assert_eq!(label("computer-science"), "Computer Science");
    }
}
