use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use adw::prelude::*;
use gettextrs::{gettext, ngettext};
use gtk::{gdk, gio, glib};

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "wma", "ape", "wv", "mka", "aiff", "aif",
];
const CURRENT_MARKER: &str = "#PLAYER-CURRENT:";

pub enum Event {
    Activate(usize),
    Remove(usize),
    /// Удалить файл трека с диска
    Trash(usize),
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum Repeat {
    #[default]
    Off,
    /// После последнего трека — снова первый
    Playlist,
    /// Текущий трек по кругу
    Track,
}

#[derive(Clone)]
pub struct TrackInfo {
    pub id: u64,
    pub uri: String,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<gst::ClockTime>,
}

struct Track {
    info: TrackInfo,
    row: gtk::ListBoxRow,
    title_label: gtk::Label,
    artist_label: gtk::Label,
    duration_label: gtk::Label,
    indicator: gtk::Image,
}

struct Meta {
    id: u64,
    title: Option<String>,
    artist: Option<String>,
    duration: Option<gst::ClockTime>,
}

/// Очередь треков и боковая панель для неё.
pub struct Playlist {
    widget: adw::ToolbarView,
    list: gtk::ListBox,
    summary: adw::WindowTitle,
    tracks: RefCell<Vec<Track>>,
    current: Cell<Option<usize>>,
    repeat: Cell<Repeat>,
    next_id: Cell<u64>,
    discover: mpsc::Sender<(u64, String)>,
    handler: RefCell<Option<Box<dyn Fn(Event)>>>,
}

impl Playlist {
    pub fn new() -> Rc<Self> {
        let summary = adw::WindowTitle::new(&gettext("Playlist"), "");

        let add_menu = gio::Menu::new();
        add_menu.append(Some(&gettext("Add Files…")), Some("win.add-files"));
        add_menu.append(Some(&gettext("Add Folder…")), Some("win.add-folder"));
        let add_button = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .menu_model(&add_menu)
            .tooltip_text(gettext("Add"))
            .build();

        let menu = gio::Menu::new();
        menu.append(Some(&gettext("Open Playlist…")), Some("win.open"));
        menu.append(Some(&gettext("Save Playlist…")), Some("win.save-playlist"));
        menu.append(Some(&gettext("Clear")), Some("win.clear-playlist"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&menu)
            .tooltip_text(gettext("Playlist Menu"))
            .build();

        let header = adw::HeaderBar::builder().title_widget(&summary).build();
        header.pack_start(&add_button);
        header.pack_end(&menu_button);

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(false)
            .css_classes(["navigation-sidebar"])
            .build();
        list.set_placeholder(Some(
            &adw::StatusPage::builder()
                .icon_name("view-list-bullet-symbolic")
                .title(gettext("Playlist Is Empty"))
                .description(gettext("Add files or drop them into the window"))
                .css_classes(["compact"])
                .build(),
        ));
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();

        let widget = adw::ToolbarView::new();
        widget.add_top_bar(&header);
        widget.set_content(Some(&scroller));

        let (discover, results) = spawn_discoverer();
        let this = Rc::new(Self {
            widget,
            list,
            summary,
            tracks: RefCell::new(Vec::new()),
            current: Cell::new(None),
            repeat: Cell::new(Repeat::Off),
            next_id: Cell::new(0),
            discover,
            handler: RefCell::new(None),
        });

        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            if let (Some(this), Ok(i)) = (weak.upgrade(), usize::try_from(row.index())) {
                this.emit(Event::Activate(i));
            }
        });

        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(meta) = results.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.apply_meta(meta);
            }
        });

        this.update_summary();
        this
    }

    pub fn widget(&self) -> &adw::ToolbarView {
        &self.widget
    }

    pub fn connect_event(&self, f: impl Fn(Event) + 'static) {
        self.handler.replace(Some(Box::new(f)));
    }

    fn emit(&self, event: Event) {
        if let Some(handler) = self.handler.borrow().as_ref() {
            handler(event);
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.tracks.borrow().iter().position(|t| t.info.id == id)
    }

    pub fn get(&self, i: usize) -> Option<TrackInfo> {
        self.tracks.borrow().get(i).map(|t| t.info.clone())
    }

    pub fn current(&self) -> Option<usize> {
        self.current.get()
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat.get()
    }

    pub fn set_repeat(&self, repeat: Repeat) {
        self.repeat.set(repeat);
    }

    /// При повторе плейлиста за последним треком идёт первый.
    pub fn next_index(&self) -> Option<usize> {
        let next = self.current.get().map_or(0, |i| i + 1);
        match self.repeat.get() {
            _ if next < self.len() => Some(next),
            Repeat::Playlist if !self.is_empty() => Some(0),
            _ => None,
        }
    }

    pub fn prev_index(&self) -> Option<usize> {
        let current = self.current.get()?;
        match self.repeat.get() {
            _ if current > 0 => Some(current - 1),
            Repeat::Playlist => self.len().checked_sub(1),
            _ => None,
        }
    }

    pub fn set_current(&self, index: Option<usize>) {
        let tracks = self.tracks.borrow();
        if let Some(t) = self.current.get().and_then(|i| tracks.get(i)) {
            t.indicator.set_opacity(0.0);
            t.row.remove_css_class("current-track");
        }
        if let Some(t) = index.and_then(|i| tracks.get(i)) {
            t.indicator.set_opacity(1.0);
            t.row.add_css_class("current-track");
        }
        self.current.set(index);
    }

    /// Добавляет треки в конец, возвращает индекс первого добавленного.
    pub fn add(self: &Rc<Self>, uris: Vec<String>) -> usize {
        let first = self.len();
        for uri in uris {
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            let track = self.build_track(id, uri);
            self.list.append(&track.row);
            let _ = self.discover.send((id, track.info.uri.clone()));
            self.tracks.borrow_mut().push(track);
        }
        self.update_summary();
        first
    }

    pub fn remove(&self, i: usize) {
        let mut tracks = self.tracks.borrow_mut();
        if i >= tracks.len() {
            return;
        }
        let track = tracks.remove(i);
        self.list.remove(&track.row);
        drop(tracks);
        self.current.set(match self.current.get() {
            Some(c) if c == i => None,
            Some(c) if c > i => Some(c - 1),
            c => c,
        });
        self.update_summary();
    }

    pub fn clear(&self) {
        self.list.remove_all();
        self.tracks.borrow_mut().clear();
        self.current.set(None);
        self.update_summary();
    }

    pub fn to_m3u(&self, with_current: bool) -> String {
        let mut out = String::from("#EXTM3U\n");
        if let (true, Some(c)) = (with_current, self.current.get()) {
            out.push_str(&format!("{CURRENT_MARKER}{c}\n"));
        }
        for t in self.tracks.borrow().iter() {
            let secs = t.info.duration.map_or(-1, |d| d.seconds() as i64);
            let name = match &t.info.artist {
                Some(artist) => format!("{artist} - {}", t.info.title),
                None => t.info.title.clone(),
            };
            out.push_str(&format!("#EXTINF:{secs},{name}\n"));
            let file = gio::File::for_uri(&t.info.uri);
            match file.path() {
                Some(path) => out.push_str(&path.to_string_lossy()),
                None => out.push_str(&t.info.uri),
            }
            out.push('\n');
        }
        out
    }

    fn build_track(self: &Rc<Self>, id: u64, uri: String) -> Track {
        let title = title_from_uri(&uri);

        let indicator = gtk::Image::from_icon_name("media-playback-start-symbolic");
        indicator.set_opacity(0.0);
        indicator.add_css_class("track-indicator");
        let title_label = gtk::Label::builder()
            .label(&title)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["track-title"])
            .build();
        let artist_label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .visible(false)
            .css_classes(["caption", "dim-label"])
            .build();
        let labels = gtk::Box::new(gtk::Orientation::Vertical, 2);
        labels.set_hexpand(true);
        labels.set_valign(gtk::Align::Center);
        labels.append(&title_label);
        labels.append(&artist_label);

        let duration_label = gtk::Label::builder()
            .css_classes(["caption", "numeric", "dim-label"])
            .build();
        let remove_button = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Remove From Playlist"))
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular", "remove-button"])
            .build();

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.append(&indicator);
        content.append(&labels);
        content.append(&duration_label);
        content.append(&remove_button);
        let row = gtk::ListBoxRow::builder().child(&content).build();

        let emit = {
            let weak = Rc::downgrade(self);
            let row = row.downgrade();
            move |event: fn(usize) -> Event| {
                let (Some(this), Some(row)) = (weak.upgrade(), row.upgrade()) else { return };
                if let Ok(i) = usize::try_from(row.index()) {
                    this.emit(event(i));
                }
            }
        };
        remove_button.connect_clicked({
            let emit = emit.clone();
            move |_| emit(Event::Remove)
        });

        // Контекстное меню строки
        let actions = gio::SimpleActionGroup::new();
        let remove_action = gio::SimpleAction::new("remove", None);
        remove_action.connect_activate({
            let emit = emit.clone();
            move |_, _| emit(Event::Remove)
        });
        let trash_action = gio::SimpleAction::new("trash", None);
        trash_action.set_enabled(gio::File::for_uri(&uri).path().is_some());
        trash_action.connect_activate(move |_, _| emit(Event::Trash));
        actions.add_action(&remove_action);
        actions.add_action(&trash_action);
        row.insert_action_group("track", Some(&actions));

        let menu = gio::Menu::new();
        menu.append(Some(&gettext("Remove From Playlist")), Some("track.remove"));
        menu.append(Some(&gettext("Move to Trash")), Some("track.trash"));
        let popover = gtk::PopoverMenu::builder()
            .menu_model(&menu)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        popover.set_parent(&row);
        row.connect_destroy(glib::clone!(
            #[weak]
            popover,
            move |_| popover.unparent()
        ));
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        click.connect_pressed(glib::clone!(
            #[weak]
            popover,
            move |_, _, x, y| {
                popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
            }
        ));
        row.add_controller(click);

        Track {
            info: TrackInfo {
                id,
                uri,
                title,
                artist: None,
                duration: None,
            },
            row,
            title_label,
            artist_label,
            duration_label,
            indicator,
        }
    }

    fn apply_meta(&self, meta: Meta) {
        let mut tracks = self.tracks.borrow_mut();
        let Some(track) = tracks.iter_mut().find(|t| t.info.id == meta.id) else {
            return;
        };
        if let Some(title) = meta.title {
            track.title_label.set_label(&title);
            track.info.title = title;
        }
        if let Some(artist) = meta.artist {
            track.artist_label.set_label(&artist);
            track.artist_label.set_visible(true);
            track.info.artist = Some(artist);
        }
        if let Some(duration) = meta.duration {
            track.duration_label.set_label(&format_duration(duration));
            track.info.duration = Some(duration);
        }
        drop(tracks);
        self.update_summary();
    }

    fn update_summary(&self) {
        let tracks = self.tracks.borrow();
        if tracks.is_empty() {
            self.summary.set_subtitle("");
            return;
        }
        let total: gst::ClockTime = tracks.iter().filter_map(|t| t.info.duration).sum();
        let n = tracks.len();
        let count = ngettext("{} track", "{} tracks", n as u32).replace("{}", &n.to_string());
        self.summary
            .set_subtitle(&format!("{count} · {}", format_duration(total)));
    }
}

/// Раскрывает папки (рекурсивно) и M3U в список URI. Блокирующая — вызывать вне UI-потока.
/// Возвращает также индекс текущего трека, если он записан в плейлисте.
pub fn expand(uris: Vec<String>) -> (Vec<String>, Option<usize>) {
    let mut out = Vec::new();
    let mut current = None;
    for uri in uris {
        let file = gio::File::for_uri(&uri);
        match file.path() {
            Some(path) if path.is_dir() => collect_dir(&path, &mut out),
            Some(path) if is_playlist(&path) => {
                let (tracks, cur) = read_m3u(&path);
                current = current.or(cur.map(|c| c + out.len()));
                out.extend(tracks);
            }
            Some(path) => {
                if is_audio(&path) {
                    out.push(uri);
                }
            }
            None => out.push(uri),
        }
    }
    (out, current)
}

fn collect_dir(dir: &Path, out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    if let Ok(real) = dir.canonicalize() {
        seen.insert(real);
    }
    walk_dir(dir, out, &mut seen);
}

/// Канонический путь каждого каталога попадает в `seen` один раз: ссылка на уже
/// пройденный каталог пропускается, поэтому нет ни дублей, ни бесконечного цикла.
fn walk_dir(dir: &Path, out: &mut Vec<String>, seen: &mut HashSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<_> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let Ok(real) = path.canonicalize() else { continue };
            if !seen.insert(real) {
                continue;
            }
            walk_dir(&path, out, seen);
        } else if path.is_file() && is_audio(&path) {
            out.push(gio::File::for_path(&path).uri().to_string());
        }
    }
}

fn has_extension(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn is_audio(path: &Path) -> bool {
    has_extension(path, AUDIO_EXTENSIONS)
}

fn is_playlist(path: &Path) -> bool {
    has_extension(path, &["m3u", "m3u8"])
}

/// Windows-1251 — типовая кодировка M3U из Windows (байт 0x80..0xFF -> символ).
const CP1251: [char; 128] = [
    'Ђ','Ѓ','\u{201a}','ѓ','\u{201e}','\u{2026}','\u{2020}','\u{2021}',
    '\u{20ac}','\u{2030}','Љ','\u{2039}','Њ','Ќ','Ћ','Џ',
    'ђ','\u{2018}','\u{2019}','\u{201c}','\u{201d}','\u{2022}','\u{2013}','\u{2014}',
    '\u{fffd}','\u{2122}','љ','\u{203a}','њ','ќ','ћ','џ',
    '\u{a0}','Ў','ў','Ј','¤','Ґ','¦','§',
    'Ё','©','Є','«','¬','\u{ad}','®','Ї',
    '°','±','І','і','ґ','µ','¶','·',
    'ё','\u{2116}','є','»','ј','Ѕ','ѕ','ї',
    'А','Б','В','Г','Д','Е','Ж','З',
    'И','Й','К','Л','М','Н','О','П',
    'Р','С','Т','У','Ф','Х','Ц','Ч',
    'Ш','Щ','Ъ','Ы','Ь','Э','Ю','Я',
    'а','б','в','г','д','е','ж','з',
    'и','й','к','л','м','н','о','п',
    'р','с','т','у','ф','х','ц','ч',
    'ш','щ','ъ','ы','ь','э','ю','я',
];

/// M3U читается как UTF-8, а если байты не UTF-8 — как Windows-1251: иначе список
/// из Windows молча становится пустым.
fn decode_text(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.trim_start_matches('\u{feff}').to_owned();
    }
    bytes
        .iter()
        .map(|&b| if b < 0x80 { b as char } else { CP1251[usize::from(b - 0x80)] })
        .collect()
}

fn read_m3u(path: &Path) -> (Vec<String>, Option<usize>) {
    let Ok(bytes) = std::fs::read(path) else {
        return (Vec::new(), None);
    };
    let content = decode_text(&bytes);
    let base = path.parent().unwrap_or(Path::new("/"));
    let mut uris = Vec::new();
    let mut current = None;
    for line in content.lines().map(str::trim) {
        if let Some(c) = line.strip_prefix(CURRENT_MARKER) {
            current = c.parse().ok();
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else if line.contains("://") {
            uris.push(line.to_owned());
        } else {
            uris.push(gio::File::for_path(base.join(line)).uri().to_string());
        }
    }
    (uris, current)
}

fn spawn_discoverer() -> (mpsc::Sender<(u64, String)>, async_channel::Receiver<Meta>) {
    let (tx, rx) = mpsc::channel::<(u64, String)>();
    let (result_tx, result_rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        let Ok(discoverer) = gst_pbutils::Discoverer::new(gst::ClockTime::from_seconds(5)) else {
            return;
        };
        for (id, uri) in rx {
            let Ok(info) = discoverer.discover_uri(&uri) else { continue };
            let tags = info.tags();
            let tag = |get: fn(&gst::TagListRef) -> Option<String>| tags.as_ref().and_then(|t| get(t));
            let meta = Meta {
                id,
                title: tag(|t| t.get::<gst::tags::Title>().map(|v| v.get().to_owned())),
                artist: tag(|t| t.get::<gst::tags::Artist>().map(|v| v.get().to_owned())),
                duration: info.duration(),
            };
            if result_tx.send_blocking(meta).is_err() {
                break;
            }
        }
    });
    (tx, result_rx)
}

fn title_from_uri(uri: &str) -> String {
    let file = gio::File::for_uri(uri);
    file.basename()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| uri.to_owned())
}

pub fn format_duration(t: gst::ClockTime) -> String {
    let s = t.seconds();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}


/// Папка с фикстурами для тестов `expand`; убирается за собой.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("volna-fixtures-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("нет папки для фикстур");
            Self(dir)
        }

        fn file(&self, rel: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, []).unwrap();
        }

        fn link(&self, target: &str, rel: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(target, &path).unwrap();
        }

        /// Треки, которые `expand` найдёт в указанной папке.
        fn tracks(&self, rel: &str) -> Vec<String> {
            let uri = gio::File::for_path(self.0.join(rel)).uri().to_string();
            let (mut out, _) = expand(vec![uri]);
            out.sort();
            out
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn link_to_own_folder_is_walked_once() {
        let f = Fixture::new("self-link");
        f.file("x.mp3");
        f.file("y.mp3");
        f.link(".", "link");
        let got = f.tracks(".");
        assert_eq!(got.len(), 2, "самоссылка на папку: {got:?}");
    }

    #[test]
    fn two_links_to_one_folder_give_one_pass() {
        let f = Fixture::new("two-links");
        f.file("shared/s1.mp3");
        f.file("shared/s2.mp3");
        f.link("../shared", "pair/a");
        f.link("../shared", "pair/b");
        let got = f.tracks(".");
        assert_eq!(got.len(), 2, "две ссылки на одну папку: {got:?}");
    }

    #[test]
    fn link_to_parent_does_not_loop() {
        let f = Fixture::new("parent-link");
        f.file("c1.mp3");
        f.file("c2.mp3");
        f.link("..", "sub/back");
        let got = f.tracks(".");
        assert_eq!(got.len(), 2, "ссылка на родителя: {got:?}");
    }

    #[test]
    fn not_a_regular_file_is_not_a_track() {
        let f = Fixture::new("not-file");
        f.file("x.mp3");
        f.file("inner.mp3/z.mp3");
        f.link("/volna/does-not-exist.mp3", "broken.mp3");
        std::os::unix::net::UnixListener::bind(f.0.join("socket.mp3")).unwrap();
        let got = f.tracks(".");
        assert_eq!(got.len(), 2, "битая ссылка и сокет: {got:?}");
    }

    #[test]
    fn dragged_non_audio_files_are_dropped() {
        let f = Fixture::new("drop-filter");
        f.file("video.mkv");
        f.file("notes.txt");
        f.file("broken.mp3");
        f.file("tone.wav");
        let uris = ["video.mkv", "notes.txt", "broken.mp3", "tone.wav"]
            .iter()
            .map(|n| gio::File::for_path(f.0.join(n)).uri().to_string())
            .collect();
        let (mut got, _) = expand(uris);
        got.sort();
        assert_eq!(got.len(), 2, "не-аудио попало в плейлист: {got:?}");
        assert!(got.iter().all(|u| u.ends_with(".mp3") || u.ends_with(".wav")));
    }

    #[test]
    fn m3u_entries_are_kept_as_is() {
        let f = Fixture::new("m3u");
        std::fs::write(f.0.join("list.m3u"), "missing.mp3\ntone.wav\n").unwrap();
        f.file("tone.wav");
        let uri = gio::File::for_path(f.0.join("list.m3u")).uri().to_string();
        let (got, _) = expand(vec![uri]);
        assert_eq!(got.len(), 2, "m3u должен раскрываться как раньше: {got:?}");
    }

    #[test]
    fn real_subfolders_are_still_found() {
        let f = Fixture::new("nested");
        f.file("one/a.mp3");
        f.file("two/b.flac");
        f.file("two/deep/c.ogg");
        let got = f.tracks(".");
        assert_eq!(got.len(), 3, "потерялись обычные папки: {got:?}");
    }
}
