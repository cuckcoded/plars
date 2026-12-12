//! Persistent JSON settings in $XDG_CONFIG_HOME/plars/settings.json.

use std::cell::{Ref, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::glib;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Data {
    pub style_scheme: String,
    pub font_family: String,
    pub font_size: i32,
    pub show_line_numbers: bool,
    pub highlight_current_line: bool,
    pub wrap_text: bool,
    /// Legacy switch, migrated to `keymap = "vim"`.
    pub vim_mode: bool,
    pub keymap: String,
    pub auto_save: bool,
    pub tab_width: u32,
    pub tinymist_path: String,
    pub preview_invert: String,
    /// "tinymist" (its web preview) or "bitmap" (the built-in renderer).
    pub preview_renderer: String,
    pub follow_cursor: bool,
    pub partial_rendering: bool,
    pub recent_projects: Vec<String>,
    /// Typst Universe package names.
    pub bookmarks: Vec<String>,
    /// Names of the sidebar tabs turned off (see `sidebar::TABS`), so new tabs show up.
    pub hidden_sidebar_tabs: Vec<String>,
    pub show_minimap: bool,
    /// The Git panel, the sidebar's file colours and the editor's change bars.
    pub git_enabled: bool,
}

impl Default for Data {
    fn default() -> Self {
        Data {
            style_scheme: "auto".into(),
            font_family: "Monospace".into(),
            font_size: 12,
            show_line_numbers: true,
            highlight_current_line: true,
            wrap_text: true,
            vim_mode: false,
            keymap: "default".into(),
            auto_save: false,
            tab_width: 2,
            tinymist_path: String::new(),
            preview_invert: "never".into(),
            preview_renderer: "bitmap".into(),
            follow_cursor: true,
            partial_rendering: true,
            recent_projects: Vec::new(),
            bookmarks: Vec::new(),
            hidden_sidebar_tabs: Vec::new(),
            show_minimap: true,
            git_enabled: true,
        }
    }
}

type Listener = Rc<dyn Fn(&str)>;

pub struct Settings {
    path: PathBuf,
    data: RefCell<Data>,
    listeners: RefCell<Vec<Listener>>,
}

impl Settings {
    pub fn load() -> Rc<Settings> {
        let path = glib::user_config_dir().join("plars").join("settings.json");
        let mut data: Data = match std::fs::read_to_string(&path) {
            Err(_) => Data::default(),
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                // keep it: the next save would otherwise replace it with the defaults
                let bad = path.with_extension("json.bad");
                eprintln!("plars: can't read {} ({e}); moved it to {} and started with defaults",
                          path.display(), bad.display());
                let _ = std::fs::rename(&path, &bad);
                Data::default()
            }),
        };
        if std::mem::take(&mut data.vim_mode) && data.keymap == "default" {
            data.keymap = "vim".into();
        }
        Rc::new(Settings { path, data: RefCell::new(data), listeners: RefCell::new(Vec::new()) })
    }

    pub fn get(&self) -> Ref<'_, Data> {
        self.data.borrow()
    }

    /// Mutate one setting, persist, then notify listeners with `key`.
    pub fn set(&self, key: &str, f: impl FnOnce(&mut Data)) {
        f(&mut self.data.borrow_mut());
        self.save();
        let listeners: Vec<Listener> = self.listeners.borrow().clone();
        for l in listeners {
            l(key);
        }
    }

    pub fn connect(&self, f: impl Fn(&str) + 'static) {
        self.listeners.borrow_mut().push(Rc::new(f));
    }

    fn save(&self) {
        let s = serde_json::to_string_pretty(&*self.data.borrow()).expect("settings serialize");
        if let Err(e) = crate::util::write_atomic(&self.path, s.as_bytes()) {
            eprintln!("plars: could not save settings to {}: {e}", self.path.display());
        }
    }

    pub fn add_recent(&self, folder: &str) {
        self.set("recent_projects", |d| {
            d.recent_projects.retain(|p| p != folder);
            d.recent_projects.insert(0, folder.to_owned());
            d.recent_projects.truncate(10);
        });
    }

    pub fn remove_recent(&self, folder: &str) {
        self.set("recent_projects", |d| d.recent_projects.retain(|p| p != folder));
    }
}
