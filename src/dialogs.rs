//! Preferences, new project from a template, and the Typst documentation window.

use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
#[cfg(feature = "webkit")]
use webkit6::prelude::*;

use crate::settings::Settings;

pub fn preferences(settings: &Rc<Settings>) -> adw::PreferencesDialog {
    let dlg = adw::PreferencesDialog::builder().title("Preferences").search_enabled(true).build();
    let s = settings.get().clone();

    let editor = adw::PreferencesPage::builder().title("Editor").icon_name("document-edit-symbolic").build();
    let appearance = adw::PreferencesGroup::builder().title("Appearance").build();
    let mgr = sourceview5::StyleSchemeManager::default();
    let mut ids: Vec<String> = vec!["auto".into()];
    ids.extend(mgr.scheme_ids().iter().map(|s| s.to_string()));
    let names: Vec<String> = ids
        .iter()
        .map(|id| if id == "auto" { "Follow system (Adwaita)".into() } else { mgr.scheme(id).map(|s| s.name().to_string()).unwrap_or(id.clone()) })
        .collect();
    let names_ref: Vec<&str> = names.iter().map(String::as_str).collect();
    let scheme = adw::ComboRow::builder().title("Color scheme").model(&gtk::StringList::new(&names_ref)).build();
    scheme.set_selected(ids.iter().position(|i| *i == s.style_scheme).unwrap_or(0) as u32);
    let st = settings.clone();
    scheme.connect_selected_notify(move |r| {
        let id = ids[r.selected() as usize].clone();
        st.set("style_scheme", |d| d.style_scheme = id);
    });
    appearance.add(&scheme);

    let font_row = adw::ActionRow::builder().title("Font").build();
    let font_btn = gtk::FontDialogButton::builder()
        .dialog(&gtk::FontDialog::new())
        .valign(gtk::Align::Center)
        .use_font(true)
        .level(gtk::FontLevel::Family)
        .build();
    font_btn.set_font_desc(&gtk::pango::FontDescription::from_string(&s.font_family));
    let st = settings.clone();
    font_btn.connect_font_desc_notify(move |b| {
        if let Some(fam) = b.font_desc().and_then(|d| d.family()) {
            st.set("font_family", |d| d.font_family = fam.to_string());
        }
    });
    font_row.add_suffix(&font_btn);
    appearance.add(&font_row);
    let size = adw::SpinRow::with_range(6.0, 48.0, 1.0);
    size.set_title("Font size");
    size.set_value(s.font_size as f64);
    let st = settings.clone();
    size.connect_value_notify(move |r| st.set("font_size", |d| d.font_size = r.value() as i32));
    appearance.add(&size);
    editor.add(&appearance);

    let behaviour = adw::PreferencesGroup::builder().title("Behaviour").build();
    type Get = fn(&crate::settings::Data) -> bool;
    type Put = fn(&mut crate::settings::Data, bool);
    let keymaps = crate::keymap::KEYMAPS;
    let names: Vec<&str> = keymaps.iter().map(|k| k.name).collect();
    let km = adw::ComboRow::builder()
        .title("Keymap")
        .subtitle("Key bindings modelled on another editor")
        .model(&gtk::StringList::new(&names))
        .build();
    km.set_selected(keymaps.iter().position(|k| k.id == s.keymap).unwrap_or(0) as u32);
    let st = settings.clone();
    km.connect_selected_notify(move |r| {
        let id = keymaps[r.selected() as usize].id.to_owned();
        st.set("keymap", |d| d.keymap = id);
    });
    behaviour.add(&km);
    let switches: [(&str, &str, &str, Get, Put); 5] = [
        ("show_line_numbers", "Line numbers", "", |d| d.show_line_numbers, |d, v| d.show_line_numbers = v),
        ("show_minimap", "Minimap", "A small view of the whole file beside it", |d| d.show_minimap, |d, v| d.show_minimap = v),
        ("highlight_current_line", "Highlight current line", "", |d| d.highlight_current_line, |d, v| d.highlight_current_line = v),
        ("wrap_text", "Wrap lines", "", |d| d.wrap_text, |d, v| d.wrap_text = v),
        ("auto_save", "Auto-save", "Save two seconds after you stop typing", |d| d.auto_save, |d, v| d.auto_save = v),
    ];
    for (key, title, subtitle, get, put) in switches {
        let row = adw::SwitchRow::builder().title(title).active(get(&s)).build();
        if !subtitle.is_empty() {
            row.set_subtitle(subtitle);
        }
        let st = settings.clone();
        row.connect_active_notify(move |r| st.set(key, |d| put(d, r.is_active())));
        behaviour.add(&row);
    }
    let tab = adw::SpinRow::with_range(1.0, 8.0, 1.0);
    tab.set_title("Indent width");
    tab.set_value(s.tab_width as f64);
    let st = settings.clone();
    tab.connect_value_notify(move |r| st.set("tab_width", |d| d.tab_width = r.value() as u32));
    behaviour.add(&tab);
    editor.add(&behaviour);

    let tabs = adw::PreferencesGroup::builder().title("Sidebar Tabs").build();
    let rows: Vec<adw::SwitchRow> = crate::sidebar::TABS.iter().map(|(name, title, icon)| {
        let row = adw::SwitchRow::builder().title(*title).active(!s.hidden_sidebar_tabs.iter().any(|h| h == name)).build();
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        tabs.add(&row);
        row
    }).collect();
    // weak: each row's handler holds them all
    let weak: Rc<Vec<glib::WeakRef<adw::SwitchRow>>> = Rc::new(rows.iter().map(|r| r.downgrade()).collect());
    // the last tab stays on: an empty sidebar would just be a blank pane
    let lock_last = {
        let weak = weak.clone();
        move || {
            let rows: Vec<adw::SwitchRow> = weak.iter().filter_map(|w| w.upgrade()).collect();
            let on = rows.iter().filter(|r| r.is_active()).count();
            for r in &rows {
                r.set_sensitive(!(on == 1 && r.is_active()));
            }
        }
    };
    lock_last();
    for row in &rows {
        let (st, weak, lock_last) = (settings.clone(), weak.clone(), lock_last.clone());
        row.connect_active_notify(move |_| {
            let hidden: Vec<String> = crate::sidebar::TABS.iter().zip(weak.iter())
                .filter(|(_, w)| w.upgrade().is_some_and(|r| !r.is_active()))
                .map(|((name, _, _), _)| (*name).to_owned()).collect();
            st.set("hidden_sidebar_tabs", |d| d.hidden_sidebar_tabs = hidden);
            lock_last();
        });
    }
    editor.add(&tabs);

    let vc = adw::PreferencesGroup::builder().title("Version Control").build();
    let git = adw::SwitchRow::builder().title("Git")
        .subtitle("The Git panel, change colours in the file tree and change bars beside the line numbers")
        .active(s.git_enabled).build();
    let st = settings.clone();
    git.connect_active_notify(move |r| st.set("git_enabled", |d| d.git_enabled = r.is_active()));
    vc.add(&git);
    editor.add(&vc);
    dlg.add(&editor);

    let typst = adw::PreferencesPage::builder().title("Typst").icon_name("applications-science-symbolic").build();
    let server = adw::PreferencesGroup::builder()
        .title("tinymist")
        .description("Language server, live preview and debug adapter")
        .build();
    let path = adw::EntryRow::builder()
        .title("tinymist executable (empty = search $PATH)")
        .text(&s.tinymist_path)
        .show_apply_button(true)
        .build();
    let st = settings.clone();
    path.connect_apply(move |r| {
        let t = r.text().trim().to_owned();
        st.set("tinymist_path", |d| d.tinymist_path = t);
    });
    server.add(&path);
    typst.add(&server);
    let prev = adw::PreferencesGroup::builder().title("Preview").build();
    let builtin = adw::SwitchRow::builder()
        .title("Built-in renderer")
        .subtitle("Compile inside Plars and show the pages as images, instead of tinymist’s web preview. Works without tinymist or WebKit.")
        .active(s.preview_renderer == "bitmap")
        .build();
    let st = settings.clone();
    builtin.connect_active_notify(move |r| {
        let m = if r.is_active() { "bitmap" } else { "tinymist" }.to_owned();
        st.set("preview_renderer", |d| d.preview_renderer = m);
    });
    prev.add(&builtin);
    let modes = ["never", "auto", "always"];
    let inv = adw::ComboRow::builder()
        .title("Invert preview colours")
        .subtitle("“Auto” follows the dark style")
        .model(&gtk::StringList::new(&["Never", "Auto", "Always"]))
        .build();
    inv.set_selected(modes.iter().position(|m| *m == s.preview_invert).unwrap_or(0) as u32);
    let st = settings.clone();
    inv.connect_selected_notify(move |r| {
        let m = modes[r.selected() as usize].to_owned();
        st.set("preview_invert", |d| d.preview_invert = m);
    });
    prev.add(&inv);
    let follow = adw::SwitchRow::builder().title("Follow cursor in preview").active(s.follow_cursor).build();
    let st = settings.clone();
    follow.connect_active_notify(move |r| st.set("follow_cursor", |d| d.follow_cursor = r.is_active()));
    prev.add(&follow);
    let partial = adw::SwitchRow::builder()
        .title("Partial rendering")
        .subtitle("Only render the visible pages; smoother scrolling in long documents (tinymist preview)")
        .active(s.partial_rendering)
        .sensitive(s.preview_renderer != "bitmap")
        .build();
    builtin.bind_property("active", &partial, "sensitive").invert_boolean().build();
    let st = settings.clone();
    partial.connect_active_notify(move |r| st.set("partial_rendering", |d| d.partial_rendering = r.is_active()));
    prev.add(&partial);
    typst.add(&prev);
    dlg.add(&typst);
    dlg
}

/// Name and place a new project made from template `spec` (`@preview/name:1.0.0`,
/// `@local/…`; without a version, the newest), then open it in `win`.
pub fn new_project_dialog(win: &Rc<crate::window::Window>, spec: &str, name: &str) -> adw::Dialog {
    let dlg = adw::Dialog::builder().title("New Project from Template").content_width(480).build();
    let tv = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let create = gtk::Button::builder().label("Create").css_classes(["suggested-action"]).build();
    header.pack_end(&create);
    tv.add_top_bar(&header);

    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::new();
    let spec = adw::EntryRow::builder().title("Template").text(spec).build();
    let name = adw::EntryRow::builder().title("Project name").text(name).build();
    group.add(&spec);
    group.add(&name);
    let parent = Rc::new(std::cell::RefCell::new(glib::home_dir()));
    let loc = adw::ActionRow::builder().title("Create in").subtitle(parent.borrow().to_string_lossy()).activatable(true).build();
    loc.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    let (p, d) = (parent.clone(), dlg.downgrade());
    loc.connect_activated(move |row| {
        let (p, row) = (p.clone(), row.clone());
        let root = d.upgrade().and_then(|d| d.root()).and_downcast::<gtk::Window>();
        gtk::FileDialog::builder().title("Choose where to create the project").build().select_folder(
            root.as_ref(),
            gio::Cancellable::NONE,
            move |res| {
                if let Some(path) = res.ok().and_then(|f| f.path()) {
                    row.set_subtitle(&path.to_string_lossy());
                    *p.borrow_mut() = path;
                }
            },
        );
    });
    group.add(&loc);
    page.add(&group);
    let spinner = adw::Spinner::builder().visible(false).height_request(32).margin_bottom(12).build();
    tv.set_content(Some(&page));
    tv.add_bottom_bar(&spinner);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&tv));
    dlg.set_child(Some(&toasts));

    let validate = {
        let (spec, name, create) = (spec.clone(), name.clone(), create.clone());
        move || create.set_sensitive(!spec.text().trim().is_empty() && !name.text().trim().is_empty())
    };
    validate();
    let v = validate.clone();
    spec.connect_changed(move |_| v());
    name.connect_changed(move |_| validate());

    let (w, d) = (Rc::downgrade(win), dlg.downgrade());
    create.connect_clicked(move |btn| {
        let mut spec_s = spec.text().trim().to_owned();
        if !spec_s.starts_with('@') {
            spec_s = format!("@preview/{spec_s}");
        }
        let dest = parent.borrow().join(name.text().trim());
        if dest.exists() {
            toasts.add_toast(adw::Toast::new(&format!("{} already exists", dest.display())));
            return;
        }
        spinner.set_visible(true);
        btn.set_sensitive(false);
        let (spinner, btn, toasts, d, w) = (spinner.clone(), btn.clone(), toasts.clone(), d.clone(), w.clone());
        let to = dest.clone();
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(move || init_template(&spec_s, &to)).await
                .unwrap_or_else(|_| Err("Creating the project failed".into()));
            spinner.set_visible(false);
            btn.set_sensitive(true);
            match res {
                Err(e) => toasts.add_toast(adw::Toast::builder().title(e).timeout(10).build()),
                Ok(()) => {
                    if let Some(d) = d.upgrade() {
                        d.close();
                    }
                    if let Some(win) = w.upgrade() {
                        win.open_folder(&dest, true);
                        win.widget.present();
                    }
                }
            }
        });
    });
    dlg
}

/// What `typst init` does: fetch the package into Typst's package cache
/// (or find it among the local packages) and copy its template folder to `dest`.
pub fn init_template(spec: &str, dest: &Path) -> Result<(), String> {
    use typst::syntax::package::{PackageSpec, VersionlessPackageSpec};
    let packages = typst_kit::packages::SystemPackages::new(
        typst_kit::downloader::SystemDownloader::new(crate::util::USER_AGENT));
    let spec = match spec.parse::<PackageSpec>() {
        Ok(s) => s,
        Err(_) => {
            let v = spec.parse::<VersionlessPackageSpec>().map_err(|e| e.to_string())?;
            let version = packages.latest_version(&v).map_err(|e| e.to_string())?;
            v.at(version)
        }
    };
    let root = packages.obtain(&spec).map_err(|e| e.to_string())?;
    let manifest = std::fs::read_to_string(root.path().join("typst.toml")).map_err(|e| e.to_string())?;
    let manifest: toml::Table = manifest.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let dir = manifest.get("template").and_then(|t| t.get("path")).and_then(|p| p.as_str())
        .ok_or_else(|| format!("{spec} is not a template"))?;
    crate::util::copy_all(&gio::File::for_path(root.path().join(dir)), &gio::File::for_path(dest))
        .map_err(|e| e.message().to_owned())
}

#[cfg(feature = "webkit")]
/// The docs window, opened at `uri`.
pub fn docs_window(parent: &impl IsA<gtk::Window>, uri: &str) -> adw::Window {
    let win = adw::Window::builder()
        .title("Typst Documentation")
        .default_width(1000)
        .default_height(760)
        .transient_for(parent)
        .build();
    let web = webkit6::WebView::builder().vexpand(true).build();
    let header = adw::HeaderBar::new();
    for (icon, tip, act) in [("go-previous-symbolic", "Back", 0), ("go-next-symbolic", "Forward", 1), ("go-home-symbolic", "Overview", 2)] {
        let b = gtk::Button::builder().icon_name(icon).tooltip_text(tip).build();
        let web = web.clone();
        b.connect_clicked(move |_| match act {
            0 => web.go_back(),
            1 => web.go_forward(),
            _ => web.load_uri(crate::util::DOCS_URL),
        });
        header.pack_start(&b);
    }
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&web));
    win.set_content(Some(&tv));
    web.load_uri(uri);
    win
}
