//! Экран «Медиатека»: исполнители, альбомы, поиск и папки с музыкой.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use eframe::egui::{self, Align, Color32, Layout, RichText};

use super::App;
use crate::library::{Album, Artist, Library, ScanStats, Track};
use crate::loader::MediaSource;

const SEARCH_LIMIT: u32 = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Artists,
    Albums,
}

enum ScanMsg {
    Progress(usize),
    Done(Result<ScanStats, String>),
}

/// Что пользователь попросил сделать с треками.
enum Action {
    /// Заменить плейлист этими треками и играть с `start`.
    Play(Vec<PathBuf>, usize),
    /// Добавить в конец плейлиста.
    Enqueue(Vec<PathBuf>),
}

pub struct LibraryView {
    db_path: PathBuf,
    ctx: egui::Context,
    /// Соединение для чтения. `None`, если базу открыть не удалось.
    db: Option<Library>,
    error: Option<String>,

    scan_rx: Option<Receiver<ScanMsg>>,
    scan_progress: usize,
    last_scan: Option<ScanStats>,

    mode: Mode,
    search: String,
    selected_artist: Option<String>,
    selected_album: Option<(String, String)>,

    // Кэш результатов запросов; `dirty` — перечитать из базы.
    dirty: bool,
    folders: Vec<PathBuf>,
    track_count: u32,
    artists: Vec<Artist>,
    albums: Vec<Album>,
    tracks: Vec<Track>,
    searched: Option<String>,
}

impl LibraryView {
    pub fn open(db_path: PathBuf, ctx: egui::Context) -> Self {
        let (db, error) = match Library::open(&db_path) {
            Ok(db) => (Some(db), None),
            Err(e) => {
                tracing::warn!("медиатека недоступна: {e:#}");
                (None, Some(format!("Медиатека недоступна: {e:#}")))
            }
        };
        Self {
            db_path,
            ctx,
            db,
            error,
            scan_rx: None,
            scan_progress: 0,
            last_scan: None,
            mode: Mode::default(),
            search: String::new(),
            selected_artist: None,
            selected_album: None,
            dirty: true,
            folders: Vec::new(),
            track_count: 0,
            artists: Vec::new(),
            albums: Vec::new(),
            tracks: Vec::new(),
            searched: None,
        }
    }

    pub fn scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    /// Сканирует папки медиатеки в фоновом потоке со своим соединением с базой.
    pub fn rescan(&mut self) {
        if self.db.is_none() || self.scanning() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (path, ctx) = (self.db_path.clone(), self.ctx.clone());
        std::thread::Builder::new()
            .name("library-scan".into())
            .spawn(move || {
                let result = Library::open(&path).and_then(|mut lib| {
                    lib.scan_all(|n| {
                        let _ = tx.send(ScanMsg::Progress(n));
                        ctx.request_repaint();
                    })
                });
                let _ = tx.send(ScanMsg::Done(result.map_err(|e| format!("{e:#}"))));
                ctx.request_repaint();
            })
            .ok();
        self.scan_progress = 0;
        self.scan_rx = Some(rx);
    }

    /// Забирает новости от сканера. Вызывается каждый кадр.
    pub fn poll(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        let mut done = None;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ScanMsg::Progress(n) => self.scan_progress = n,
                ScanMsg::Done(result) => done = Some(result),
            }
        }
        if let Some(result) = done {
            self.scan_rx = None;
            match result {
                Ok(stats) => {
                    tracing::info!("медиатека: {stats:?}");
                    self.last_scan = Some(stats);
                }
                Err(e) => self.error = Some(e),
            }
            self.dirty = true;
            self.searched = None;
        } else if self.scan_progress > 0 {
            // Во время долгого сканирования показываем уже найденное.
            self.ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn add_folder(&mut self) {
        let Some(db) = &self.db else { return };
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Папка с музыкой")
            .pick_folder()
        {
            if let Err(e) = db.add_folder(&folder) {
                self.error = Some(format!("{e:#}"));
            }
            self.dirty = true;
            self.rescan();
        }
    }

    fn remove_folder(&mut self, folder: &std::path::Path) {
        let Some(db) = &self.db else { return };
        if let Err(e) = db.remove_folder(folder) {
            self.error = Some(format!("{e:#}"));
        }
        self.dirty = true;
        self.searched = None;
    }

    /// Перечитывает списки из базы, если что-то поменялось.
    fn refresh(&mut self) {
        let Some(db) = &self.db else { return };
        let query = self.search.trim().to_owned();
        let search_changed = self.searched.as_deref() != Some(query.as_str());
        if !self.dirty && !search_changed {
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            if self.dirty {
                self.folders = db.folders()?;
                self.track_count = db.track_count()?;
                self.artists = db.artists()?;
                if self
                    .selected_artist
                    .as_ref()
                    .is_some_and(|a| !self.artists.iter().any(|x| &x.name == a))
                {
                    self.selected_artist = None;
                }
                self.albums = match self.mode {
                    Mode::Artists => match &self.selected_artist {
                        Some(a) => db.albums(Some(a))?,
                        None => Vec::new(),
                    },
                    Mode::Albums => db.albums(None)?,
                };
            }
            self.tracks = if !query.is_empty() {
                db.search(&query, SEARCH_LIMIT)?
            } else {
                match (self.mode, &self.selected_artist, &self.selected_album) {
                    (Mode::Artists, Some(artist), None) => db.artist_tracks(artist)?,
                    (_, _, Some((artist, album))) => db.album_tracks(artist, album)?,
                    _ => Vec::new(),
                }
            };
            Ok(())
        })();
        if let Err(e) = result {
            self.error = Some(format!("{e:#}"));
        }
        self.dirty = false;
        self.searched = Some(query);
    }

    fn select_artist(&mut self, artist: Option<String>) {
        self.mode = Mode::Artists;
        self.selected_artist = artist;
        self.selected_album = None;
        self.search.clear();
        self.dirty = true;
    }

    fn select_album(&mut self, artist: String, album: String) {
        if self.mode == Mode::Artists {
            self.selected_artist = Some(artist.clone());
        }
        self.selected_album = Some((artist, album));
        self.search.clear();
        self.dirty = true;
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        if self.scanning() && self.scan_progress > 0 {
            // Сканер пишет в базу: подгружаем свежие списки.
            self.dirty = true;
        }
        self.refresh();
        let mut action = None;

        self.toolbar(ui);
        if let Some(err) = self.error.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(Color32::LIGHT_RED, err);
                if ui.small_button("✖").clicked() {
                    self.error = None;
                }
            });
        }
        ui.separator();

        self.db.as_ref()?;
        if self.folders.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Медиатека пуста").size(20.0));
                ui.label("Добавьте папку с музыкой: треки появятся здесь, сгруппированные по исполнителям и альбомам.");
                ui.add_space(8.0);
                if ui.button("📁 Добавить папку…").clicked() {
                    self.add_folder();
                }
            });
            return None;
        }

        if !self.search.trim().is_empty() {
            ui.label(RichText::new(format!("Найдено: {}", self.tracks.len())).weak());
            return self.track_list(ui, true);
        }

        egui::Panel::left("library_list")
            .resizable(true)
            .default_size(260.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| match self.mode {
                        Mode::Artists => self.artist_list(ui),
                        Mode::Albums => self.album_list(ui, true),
                    });
            });
        egui::CentralPanel::default_margins().show(ui, |ui| {
            if self.mode == Mode::Artists && self.selected_artist.is_some() {
                ui.horizontal_wrapped(|ui| {
                    let all = self.selected_album.is_none();
                    if ui.selectable_label(all, "Все треки").clicked() && !all {
                        self.selected_album = None;
                        self.dirty = true;
                    }
                    for album in self.albums.clone() {
                        let selected = self.selected_album.as_ref()
                            == Some(&(album.artist.clone(), album.name.clone()));
                        let label = match album.year {
                            Some(y) => format!("{} ({y})", album.name),
                            None => album.name.clone(),
                        };
                        if ui.selectable_label(selected, label).clicked() {
                            self.select_album(album.artist, album.name);
                        }
                    }
                });
                ui.separator();
            }
            if self.tracks.is_empty() {
                ui.label(RichText::new("Выберите исполнителя или альбом слева.").weak());
            } else {
                action = self.track_list(ui, false);
            }
        });
        action
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let mut mode = self.mode;
            ui.selectable_value(&mut mode, Mode::Artists, "Исполнители");
            ui.selectable_value(&mut mode, Mode::Albums, "Альбомы");
            if mode != self.mode {
                self.mode = mode;
                self.selected_album = None;
                self.search.clear();
                self.dirty = true;
            }
            ui.separator();
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("🔍 Поиск: название, исполнитель, альбом")
                    .desired_width(260.0),
            );
            if !self.search.is_empty() && ui.small_button("✖").clicked() {
                self.search.clear();
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("📁 Папки", |ui| {
                    for folder in self.folders.clone() {
                        ui.horizontal(|ui| {
                            if ui
                                .small_button("✖")
                                .on_hover_text("Убрать из медиатеки")
                                .clicked()
                            {
                                self.remove_folder(&folder);
                            }
                            ui.label(folder.display().to_string());
                        });
                    }
                    if !self.folders.is_empty() {
                        ui.separator();
                    }
                    if ui.button("Добавить папку…").clicked() {
                        ui.close();
                        self.add_folder();
                    }
                    if ui
                        .add_enabled(!self.scanning(), egui::Button::new("Пересканировать"))
                        .clicked()
                    {
                        ui.close();
                        self.rescan();
                    }
                });
                if self.scanning() {
                    ui.spinner();
                    ui.label(format!("Сканирование… {}", self.scan_progress));
                } else {
                    ui.label(RichText::new(format!("Треков: {}", self.track_count)).weak());
                }
            });
        });
    }

    fn artist_list(&mut self, ui: &mut egui::Ui) {
        let mut clicked = None;
        for artist in &self.artists {
            let selected = self.selected_artist.as_ref() == Some(&artist.name);
            let resp = ui
                .selectable_label(selected, &artist.name)
                .on_hover_text(format!(
                    "Альбомов: {}, треков: {}",
                    artist.albums, artist.tracks
                ));
            if resp.clicked() && !selected {
                clicked = Some(artist.name.clone());
            }
        }
        if clicked.is_some() {
            self.select_artist(clicked);
        }
    }

    fn album_list(&mut self, ui: &mut egui::Ui, show_artist: bool) {
        let mut clicked = None;
        for album in &self.albums {
            let selected =
                self.selected_album.as_ref() == Some(&(album.artist.clone(), album.name.clone()));
            let mut text = if show_artist {
                format!("{} — {}", album.artist, album.name)
            } else {
                album.name.clone()
            };
            if let Some(y) = album.year {
                text.push_str(&format!(" ({y})"));
            }
            if ui.selectable_label(selected, text).clicked() && !selected {
                clicked = Some((album.artist.clone(), album.name.clone()));
            }
        }
        if let Some((artist, album)) = clicked {
            self.select_album(artist, album);
        }
    }

    fn track_list(&mut self, ui: &mut egui::Ui, show_album: bool) -> Option<Action> {
        let paths: Vec<PathBuf> = self.tracks.iter().map(|t| t.path.clone()).collect();
        let mut action = None;
        let mut go_artist = None;
        let mut go_album = None;
        ui.horizontal(|ui| {
            if ui.button("▶ Играть все").clicked() {
                action = Some(Action::Play(paths.clone(), 0));
            }
            if ui.button("＋ В плейлист").clicked() {
                action = Some(Action::Enqueue(paths.clone()));
            }
        });
        ui.add_space(4.0);

        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            row_height,
            self.tracks.len(),
            |ui, range| {
                for i in range {
                    let track = &self.tracks[i];
                    let number = match (track.disc_no, track.track_no) {
                        (Some(d), Some(n)) if d > 1 => format!("{d}.{n:02}"),
                        (_, Some(n)) => format!("{n:02}"),
                        _ => "  ".into(),
                    };
                    let mut text = format!("{number}  {}", track.title);
                    if show_album || track.artist != track.album_artist {
                        text.push_str(&format!("  —  {}", track.artist));
                    }
                    if show_album {
                        text.push_str(&format!("  ·  {}", track.album));
                    }
                    ui.horizontal(|ui| {
                        let resp = ui
                            .add(egui::Button::selectable(false, text).truncate())
                            .on_hover_text(track.path.display().to_string());
                        if resp.double_clicked() {
                            action = Some(Action::Play(paths.clone(), i));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("▶ Играть отсюда").clicked() {
                                action = Some(Action::Play(paths.clone(), i));
                            }
                            if ui.button("＋ В плейлист").clicked() {
                                action = Some(Action::Enqueue(vec![track.path.clone()]));
                            }
                            ui.separator();
                            if ui.button("Перейти к альбому").clicked() {
                                go_album = Some((track.album_artist.clone(), track.album.clone()));
                            }
                            if ui.button("Перейти к исполнителю").clicked() {
                                go_artist = Some(track.album_artist.clone());
                            }
                        });
                        if let Some(ms) = track.duration_ms {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.monospace(super::fmt_time(Duration::from_millis(ms)));
                            });
                        }
                    });
                }
            },
        );
        if let Some(artist) = go_artist {
            self.select_artist(Some(artist));
        }
        if let Some((artist, album)) = go_album {
            self.mode = Mode::Artists;
            self.select_album(artist, album);
        }
        action
    }
}

impl App {
    pub(super) fn library_ui(&mut self, ui: &mut egui::Ui) {
        match self.library.ui(ui) {
            Some(Action::Play(paths, start)) => {
                let sources = paths.into_iter().map(MediaSource::File).collect();
                self.replace_playlist(sources, start);
            }
            Some(Action::Enqueue(paths)) => {
                self.add_sources(paths.into_iter().map(MediaSource::File).collect(), false);
            }
            None => {}
        }
    }
}
