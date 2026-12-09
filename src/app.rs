//! Окно плеера (egui) и связь с «Сейчас играет» macOS (souvlaki).

mod eq_view;
mod library_view;
mod mini;

use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align, Color32, Layout, RichText, Vec2};
use rodio::{MixerDeviceSink, Source};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

use crate::artwork;
use crate::deck::Decks;
use crate::eq::EqSettings;
use crate::library;
use crate::loader::{self, BoxedSource, Event, MediaSource, Shared};
use crate::meta::TrackInfo;
use crate::playlist;

use library_view::LibraryView;

const STORAGE_KEY: &str = "audio_player_mac_state";
/// Длительность плавного перехода по умолчанию.
const DEFAULT_CROSSFADE_SECS: f32 = 3.0;
/// За сколько секунд до конца трека заранее загружать следующий.
const PRELOAD_LEAD: Duration = Duration::from_secs(15);

/// Что показано в центре окна.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum View {
    #[default]
    NowPlaying,
    Library,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayState {
    Stopped,
    Loading,
    Playing,
    Paused,
}

/// То, что сохраняется между запусками.
#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    playlist: Vec<MediaSource>,
    volume: f32,
    #[serde(default = "default_crossfade")]
    crossfade_secs: f32,
    #[serde(default)]
    eq: eq_view::EqState,
    #[serde(default)]
    view: View,
}

fn default_crossfade() -> f32 {
    DEFAULT_CROSSFADE_SECS
}

/// Следующий трек, загружаемый заранее, чтобы переход начался вовремя.
/// Его события копятся здесь и применяются в момент перехода.
struct Preload {
    index: usize,
    generation: u64,
    events: Vec<Event>,
}

impl Preload {
    fn is_ready(&self) -> bool {
        self.events.iter().any(|e| matches!(e, Event::Ready { .. }))
    }

    fn failed(&self) -> bool {
        self.events.iter().any(|e| matches!(e, Event::Error { .. }))
    }
}

/// Картинка, загруженная в egui. URI уникален, чтобы egui не показывал старую из кэша.
struct Picture {
    uri: String,
    bytes: Arc<[u8]>,
}

pub struct App {
    rt: tokio::runtime::Runtime,
    _sink: MixerDeviceSink,
    decks: Decks,
    shared: Shared,
    rx: Receiver<Event>,
    http: reqwest::Client,

    playlist: Vec<MediaSource>,
    current: Option<usize>,
    generation: u64,
    next_generation: u64,
    preload: Option<Preload>,
    crossfade_secs: f32,
    state: PlayState,
    duration: Option<Duration>,
    seekable: bool,
    live: bool,
    volume: f32,
    seek_drag: Option<f32>,

    info: TrackInfo,
    cover: Option<Picture>,
    artist_image: Option<Picture>,
    artist_requested: Option<String>,
    cover_requested: Option<(String, String)>,
    picture_counter: u64,
    error: Option<String>,
    url_input: String,

    controls: Option<MediaControls>,
    media_rx: Receiver<MediaControlEvent>,
    now_playing_cover: Option<String>,

    view: View,
    library: LibraryView,
    eq_settings: Arc<EqSettings>,
    eq: eq_view::EqState,
    show_eq: bool,
    mini: mini::MiniState,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        start_with: Vec<MediaSource>,
    ) -> anyhow::Result<Self> {
        egui_extras::install_image_loaders(&cc.egui_ctx);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()?;

        let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
        sink.log_on_drop(false);
        let eq_settings = Arc::new(EqSettings::default());
        let decks = Decks::new(sink.mixer(), eq_settings.clone());

        let (tx, rx) = mpsc::channel();
        let shared = Shared {
            tx,
            ctx: cc.egui_ctx.clone(),
        };

        let saved: Option<Saved> = cc
            .storage
            .and_then(|s| s.get_string(STORAGE_KEY))
            .and_then(|s| serde_json::from_str(&s).ok());
        let (mut playlist, volume, crossfade_secs, eq, view) = match saved {
            Some(s) => (
                s.playlist,
                s.volume.clamp(0.0, 1.5),
                s.crossfade_secs.clamp(0.0, 10.0),
                s.eq,
                s.view,
            ),
            None => (
                Vec::new(),
                0.8,
                DEFAULT_CROSSFADE_SECS,
                eq_view::EqState::default(),
                View::default(),
            ),
        };
        decks.set_volume(volume);
        eq.apply(&eq_settings);

        let library = LibraryView::open(library::default_db_path(), cc.egui_ctx.clone());

        // «Сейчас играет» и медиаклавиши. Создаётся в главном потоке, когда окно уже есть.
        let (media_tx, media_rx) = mpsc::channel();
        let controls = match MediaControls::new(PlatformConfig {
            display_name: "Audio Player",
            dbus_name: "audio_player_mac",
            hwnd: None,
        }) {
            Ok(mut controls) => {
                let ctx = cc.egui_ctx.clone();
                let attached = controls.attach(move |event| {
                    let _ = media_tx.send(event);
                    ctx.request_repaint();
                });
                match attached {
                    Ok(()) => Some(controls),
                    Err(e) => {
                        tracing::warn!("медиаклавиши недоступны: {e:?}");
                        None
                    }
                }
            }
            Err(e) => {
                tracing::warn!("«Сейчас играет» недоступно: {e:?}");
                None
            }
        };

        let first_new = playlist.len();
        for item in start_with {
            if !playlist.contains(&item) {
                playlist.push(item);
            }
        }

        let mut app = Self {
            rt,
            _sink: sink,
            decks,
            shared,
            rx,
            http: artwork::client(),
            playlist,
            current: None,
            generation: 0,
            next_generation: 0,
            preload: None,
            crossfade_secs,
            state: PlayState::Stopped,
            duration: None,
            seekable: false,
            live: false,
            volume,
            seek_drag: None,
            info: TrackInfo::default(),
            cover: None,
            artist_image: None,
            artist_requested: None,
            cover_requested: None,
            picture_counter: 0,
            error: None,
            url_input: String::new(),
            controls,
            media_rx,
            now_playing_cover: None,
            view,
            library,
            eq_settings,
            eq,
            show_eq: false,
            mini: Default::default(),
        };
        // Новые и изменённые файлы в папках медиатеки подхватываются при запуске.
        app.library.rescan();
        if first_new < app.playlist.len() {
            app.play_index(first_new);
        }
        Ok(app)
    }

    // ---------- управление воспроизведением ----------

    fn new_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn crossfade(&self) -> Duration {
        Duration::from_secs_f32(self.crossfade_secs)
    }

    /// Переключает интерфейс на трек `index` (старый трек пока продолжает звучать:
    /// он затухнет, когда новый будет готов).
    fn switch_to(&mut self, index: usize, generation: u64) {
        self.generation = generation;
        self.current = Some(index);
        self.state = PlayState::Loading;
        self.duration = None;
        self.seekable = false;
        self.live = false;
        self.error = None;
        self.info = TrackInfo {
            title: self.playlist.get(index).map(MediaSource::label),
            ..Default::default()
        };
        self.forget_picture(true);
        self.forget_picture(false);
        self.artist_requested = None;
        self.cover_requested = None;
    }

    fn play_index(&mut self, index: usize) {
        let Some(source) = self.playlist.get(index).cloned() else {
            return;
        };
        self.preload = None;
        let generation = self.new_generation();
        self.switch_to(index, generation);
        self.rt
            .spawn(loader::load(self.shared.clone(), generation, source));
        self.update_now_playing();
    }

    /// Заранее загружает следующий трек, чтобы кроссфейд начался точно вовремя.
    fn preload_next(&mut self) {
        let Some(index) = self.current.map(|i| i + 1) else {
            return;
        };
        let Some(source) = self.playlist.get(index).cloned() else {
            return;
        };
        let generation = self.new_generation();
        self.preload = Some(Preload {
            index,
            generation,
            events: Vec::new(),
        });
        self.rt
            .spawn(loader::load(self.shared.clone(), generation, source));
    }

    /// Делает заранее загруженный трек текущим: начинается кроссфейд.
    fn promote_preload(&mut self) {
        let Some(preload) = self.preload.take() else {
            return;
        };
        self.switch_to(preload.index, preload.generation);
        for event in preload.events {
            self.handle_event(event);
        }
        self.update_now_playing();
    }

    /// Следит за концом трека: заранее грузит следующий и вовремя запускает переход.
    fn auto_advance(&mut self) {
        if self.state != PlayState::Playing || self.live {
            return;
        }
        if let Some(duration) = self.duration {
            let remaining = duration.saturating_sub(self.decks.position());
            let has_next = self.current.is_some_and(|i| i + 1 < self.playlist.len());
            if has_next && self.preload.is_none() && remaining <= PRELOAD_LEAD {
                self.preload_next();
            }
            let ready = self.preload.as_ref().is_some_and(Preload::is_ready);
            if ready && remaining <= self.crossfade() {
                self.promote_preload();
                return;
            }
        }
        if self.decks.finished() {
            match self.preload.as_ref() {
                // Следующий трек ещё грузится: подождём его, а не начнём загрузку заново.
                Some(p) if !p.failed() => {
                    if p.is_ready() {
                        self.promote_preload();
                    }
                }
                _ => self.next(),
            }
        }
    }

    fn start_source(&mut self, source: BoxedSource, seekable: bool, live: bool) {
        self.duration = source.total_duration();
        self.seekable = seekable && self.duration.is_some();
        self.live = live;
        let crossfade = if self.state == PlayState::Paused {
            Duration::ZERO
        } else {
            self.crossfade()
        };
        self.decks.start(source, crossfade);
        self.state = PlayState::Playing;
        self.update_now_playing();
    }

    fn toggle(&mut self) {
        match self.state {
            PlayState::Playing => self.pause(),
            PlayState::Paused => self.resume(),
            PlayState::Stopped => {
                let index = self.current.unwrap_or(0);
                self.play_index(index);
            }
            PlayState::Loading => {}
        }
    }

    fn pause(&mut self) {
        if self.state == PlayState::Playing {
            self.decks.pause();
            self.state = PlayState::Paused;
            self.update_playback();
        }
    }

    fn resume(&mut self) {
        if self.state == PlayState::Paused {
            self.decks.play();
            self.state = PlayState::Playing;
            self.update_playback();
        }
    }

    fn stop(&mut self) {
        // Новое поколение: запоздавшие результаты загрузки будут отброшены.
        self.generation = self.new_generation();
        self.preload = None;
        self.decks.stop();
        self.state = PlayState::Stopped;
        self.update_playback();
    }

    fn next(&mut self) {
        match self.current {
            Some(i) if i + 1 < self.playlist.len() => self.play_index(i + 1),
            None if !self.playlist.is_empty() => self.play_index(0),
            _ => self.stop(),
        }
    }

    fn previous(&mut self) {
        // Как в обычных плеерах: если трек играет дольше 3 секунд, начинаем его сначала.
        if self.seekable && self.decks.position() > Duration::from_secs(3) {
            self.seek(Duration::ZERO);
            return;
        }
        match self.current {
            Some(i) if i > 0 => self.play_index(i - 1),
            Some(i) => self.play_index(i),
            None => {}
        }
    }

    fn seek(&mut self, pos: Duration) {
        if !self.seekable {
            return;
        }
        let pos = match self.duration {
            Some(d) => pos.min(d.saturating_sub(Duration::from_millis(500))),
            None => pos,
        };
        if let Err(e) = self.decks.try_seek(pos) {
            tracing::warn!("перемотка не удалась: {e}");
        }
        self.update_playback();
    }

    fn seek_by(&mut self, direction: SeekDirection, amount: Duration) {
        let pos = self.decks.position();
        let target = match direction {
            SeekDirection::Forward => pos + amount,
            SeekDirection::Backward => pos.saturating_sub(amount),
        };
        self.seek(target);
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        self.decks.set_volume(volume);
    }

    // ---------- плейлист ----------

    /// Раскрывает плейлисты (.m3u/.pls) и папки в список треков.
    fn expand(sources: Vec<MediaSource>) -> Vec<MediaSource> {
        let mut out = Vec::new();
        for source in sources {
            match &source {
                MediaSource::File(p) if p.is_dir() => {
                    out.extend(library::audio_files(p).into_iter().map(MediaSource::File))
                }
                MediaSource::File(p) if playlist::is_playlist(p) => match playlist::read(p) {
                    Ok(items) => out.extend(items),
                    Err(e) => tracing::warn!("плейлист: {e:#}"),
                },
                _ => out.push(source),
            }
        }
        out
    }

    fn add_sources(&mut self, sources: Vec<MediaSource>, play_first: bool) {
        let mut first = None;
        for source in Self::expand(sources) {
            let index = match self.playlist.iter().position(|s| *s == source) {
                Some(i) => i,
                None => {
                    self.playlist.push(source);
                    self.playlist.len() - 1
                }
            };
            first.get_or_insert(index);
        }
        if let Some(first) = first {
            if play_first || self.state == PlayState::Stopped && self.current.is_none() {
                self.play_index(first);
            }
        }
    }

    /// Заменяет плейлист и начинает играть с `start`.
    fn replace_playlist(&mut self, sources: Vec<MediaSource>, start: usize) {
        self.stop();
        self.current = None;
        self.playlist = Self::expand(sources);
        if start < self.playlist.len() {
            self.play_index(start);
        }
    }

    fn clear_playlist(&mut self) {
        self.stop();
        self.current = None;
        self.playlist.clear();
    }

    fn import_playlist(&mut self) {
        let file = rfd::FileDialog::new()
            .set_title("Открыть плейлист")
            .add_filter("Плейлист", playlist::PLAYLIST_EXTENSIONS)
            .pick_file();
        if let Some(file) = file {
            self.add_sources(vec![MediaSource::File(file)], false);
        }
    }

    fn export_playlist(&mut self) {
        let file = rfd::FileDialog::new()
            .set_title("Сохранить плейлист")
            .set_file_name("Плейлист.m3u8")
            .add_filter("M3U8", &["m3u8", "m3u"])
            .save_file();
        if let Some(file) = file {
            if let Err(e) = playlist::write_m3u(&file, &self.playlist) {
                self.error = Some(format!("{e:#}"));
            }
        }
    }

    fn remove(&mut self, index: usize) {
        if index >= self.playlist.len() {
            return;
        }
        self.playlist.remove(index);
        match self.current {
            Some(c) if c == index => {
                self.stop();
                self.current = None;
            }
            Some(c) if c > index => self.current = Some(c - 1),
            _ => {}
        }
    }

    fn pick_files(&mut self) {
        let files = rfd::FileDialog::new()
            .set_title("Выберите аудиофайлы")
            .add_filter("Аудио", library::AUDIO_EXTENSIONS)
            .add_filter("Плейлист", playlist::PLAYLIST_EXTENSIONS)
            .pick_files();
        if let Some(files) = files {
            self.add_sources(files.into_iter().map(MediaSource::File).collect(), false);
        }
    }

    fn add_url(&mut self, play: bool) {
        let url = self.url_input.trim().to_owned();
        if url.starts_with("http://") || url.starts_with("https://") {
            self.add_sources(vec![MediaSource::Url(url)], play);
            self.url_input.clear();
        } else {
            self.error = Some("Ссылка должна начинаться с http:// или https://".into());
        }
    }

    // ---------- события от фоновых задач ----------

    fn handle_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match &mut self.preload {
                // События заранее загружаемого трека ждут момента перехода.
                Some(p) if p.generation == event.generation() => p.events.push(event),
                _ => self.handle_event(event),
            }
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Ready {
                generation,
                source,
                seekable,
                live,
            } if generation == self.generation => {
                self.start_source(source, seekable, live);
            }
            Event::Info { generation, info } if generation == self.generation => {
                self.apply_info(info);
            }
            Event::ArtistImage {
                generation,
                artist,
                image,
            } if generation == self.generation => {
                if self.info.artist.as_deref() == Some(artist.as_str()) {
                    self.forget_picture(false);
                    self.artist_image = image.map(|b| self.new_picture("artist", b));
                    self.update_now_playing();
                }
            }
            Event::AlbumCover {
                generation,
                artist,
                title,
                image: Some(image),
            } if generation == self.generation
                && self.cover.is_none()
                && self.info.artist.as_deref() == Some(artist.as_str())
                && self.info.title.as_deref() == Some(title.as_str()) =>
            {
                self.cover = Some(self.new_picture("cover", image));
                self.update_now_playing();
            }
            Event::Error {
                generation,
                message,
            } if generation == self.generation => {
                self.decks.stop();
                self.state = PlayState::Stopped;
                self.error = Some(message);
                self.update_playback();
            }
            _ => {} // устаревшее событие от предыдущего трека
        }
    }

    fn apply_info(&mut self, info: TrackInfo) {
        let artist_changed = info.artist.is_some() && info.artist != self.info.artist;
        let title_changed = info.title != self.info.title;
        // Для радио новая песня приходит без обложки: старую убираем.
        if info.cover.is_some() || artist_changed || (self.live && title_changed) {
            self.forget_picture(true);
        }
        if artist_changed {
            self.forget_picture(false);
        }
        if let Some(cover) = &info.cover {
            self.cover = Some(self.new_picture("cover", cover.clone()));
        }
        // Пустые поля из новых тегов не затирают уже известные (например, имя файла).
        let keep_title = info.title.is_none();
        let old_title = self.info.title.take();
        self.info = info;
        if keep_title {
            self.info.title = old_title;
        }
        self.request_artwork();
        self.update_now_playing();
    }

    /// Ищет в интернете фото исполнителя и обложку, если их нет в файле.
    fn request_artwork(&mut self) {
        let generation = self.generation;
        if let Some(artist) = self.info.artist.clone() {
            if self.artist_requested.as_ref() != Some(&artist) {
                self.artist_requested = Some(artist.clone());
                let (http, shared, artist) =
                    (self.http.clone(), self.shared.clone(), artist.clone());
                self.rt.spawn(async move {
                    let image = artwork::artist_image(&http, &artist)
                        .await
                        .inspect_err(|e| tracing::info!("фото исполнителя: {e:#}"))
                        .ok()
                        .flatten();
                    shared.send(Event::ArtistImage {
                        generation,
                        artist,
                        image,
                    });
                });
            }
            if let (None, Some(title)) = (&self.cover, self.info.title.clone()) {
                let key = (artist.clone(), title.clone());
                if self.cover_requested.as_ref() != Some(&key) {
                    self.cover_requested = Some(key);
                    let (http, shared) = (self.http.clone(), self.shared.clone());
                    self.rt.spawn(async move {
                        let image = artwork::album_cover(&http, &artist, &title)
                            .await
                            .inspect_err(|e| tracing::info!("обложка: {e:#}"))
                            .ok()
                            .flatten();
                        shared.send(Event::AlbumCover {
                            generation,
                            artist,
                            title,
                            image,
                        });
                    });
                }
            }
        }
    }

    fn new_picture(&mut self, kind: &str, bytes: Arc<[u8]>) -> Picture {
        self.picture_counter += 1;
        Picture {
            uri: format!("bytes://{kind}-{}", self.picture_counter),
            bytes,
        }
    }

    fn forget_picture(&mut self, cover: bool) {
        let slot = if cover {
            &mut self.cover
        } else {
            &mut self.artist_image
        };
        if let Some(p) = slot.take() {
            self.shared.ctx.forget_image(&p.uri);
        }
    }

    // ---------- «Сейчас играет» macOS ----------

    fn handle_media_keys(&mut self) {
        while let Ok(event) = self.media_rx.try_recv() {
            match event {
                MediaControlEvent::Play => {
                    if self.state == PlayState::Stopped {
                        self.toggle()
                    } else {
                        self.resume()
                    }
                }
                MediaControlEvent::Pause => self.pause(),
                MediaControlEvent::Toggle => self.toggle(),
                MediaControlEvent::Next => self.next(),
                MediaControlEvent::Previous => self.previous(),
                MediaControlEvent::Stop => self.stop(),
                MediaControlEvent::Seek(dir) => self.seek_by(dir, Duration::from_secs(10)),
                MediaControlEvent::SeekBy(dir, amount) => self.seek_by(dir, amount),
                MediaControlEvent::SetPosition(MediaPosition(pos)) => self.seek(pos),
                MediaControlEvent::SetVolume(v) => self.set_volume(v as f32),
                MediaControlEvent::OpenUri(uri) => {
                    self.url_input = uri;
                    self.add_url(true);
                }
                _ => {}
            }
        }
    }

    fn update_now_playing(&mut self) {
        // macOS берёт обложку по адресу, поэтому сохраняем картинку во временный файл.
        let picture = self.cover.as_ref().or(self.artist_image.as_ref());
        let cover_url = picture.and_then(|p| {
            if self
                .now_playing_cover
                .as_deref()
                .is_some_and(|u| u.ends_with(&p.uri[8..]))
            {
                return self.now_playing_cover.clone();
            }
            let path = std::env::temp_dir().join(format!("audio_player_mac-{}", &p.uri[8..]));
            std::fs::write(&path, &p.bytes).ok()?;
            Some(format!("file://{}", path.display()))
        });
        if cover_url != self.now_playing_cover {
            if let Some(old) = self.now_playing_cover.take() {
                let _ = std::fs::remove_file(old.trim_start_matches("file://"));
            }
            self.now_playing_cover = cover_url;
        }

        if let Some(controls) = &mut self.controls {
            let _ = controls.set_metadata(MediaMetadata {
                title: self.info.title.as_deref(),
                artist: self.info.artist.as_deref(),
                album: self.info.album.as_deref(),
                cover_url: self.now_playing_cover.as_deref(),
                duration: self.duration,
            });
        }
        self.update_playback();
    }

    fn update_playback(&mut self) {
        let progress = (!self.live).then(|| MediaPosition(self.decks.position()));
        let playback = match self.state {
            PlayState::Playing | PlayState::Loading => MediaPlayback::Playing { progress },
            PlayState::Paused => MediaPlayback::Paused { progress },
            PlayState::Stopped => MediaPlayback::Stopped,
        };
        if let Some(controls) = &mut self.controls {
            let _ = controls.set_playback(playback);
        }
    }

    // ---------- интерфейс ----------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.view, View::NowPlaying, "🎧 Сейчас играет");
            ui.selectable_value(&mut self.view, View::Library, "📚 Медиатека");
            ui.separator();
            if ui.selectable_label(self.show_eq, "🎚 Эквалайзер").clicked() {
                self.show_eq = !self.show_eq;
            }
            if ui
                .button("🗗 Мини")
                .on_hover_text("Маленькое окно поверх остальных")
                .clicked()
            {
                self.enter_mini(ui.ctx());
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            if ui.button("📂 Добавить файлы…").clicked() {
                self.pick_files();
            }
            ui.separator();
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.url_input)
                    .hint_text("https://… ссылка на файл или радио")
                    .desired_width(ui.available_width() - 190.0),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("▶ Играть").clicked() || enter {
                self.add_url(true);
            }
            if ui.button("＋ В список").clicked() {
                self.add_url(false);
            }
        });
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let big = |s: &str| {
                egui::Button::new(RichText::new(s).size(20.0)).min_size(Vec2::splat(36.0))
            };
            if ui.add(big("⏮")).on_hover_text("Предыдущий").clicked() {
                self.previous();
            }
            let play_icon = if self.state == PlayState::Playing {
                "⏸"
            } else {
                "▶"
            };
            if ui
                .add(big(play_icon))
                .on_hover_text("Пауза / играть")
                .clicked()
            {
                self.toggle();
            }
            if ui.add(big("⏹")).on_hover_text("Стоп").clicked() {
                self.stop();
            }
            if ui.add(big("⏭")).on_hover_text("Следующий").clicked() {
                self.next();
            }
            ui.separator();

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut volume = self.volume;
                if ui
                    .add(egui::Slider::new(&mut volume, 0.0..=1.5).show_value(false))
                    .changed()
                {
                    self.set_volume(volume);
                }
                ui.label("🔊");
                ui.separator();

                ui.add(
                    egui::DragValue::new(&mut self.crossfade_secs)
                        .range(0.0..=10.0)
                        .speed(0.1)
                        .fixed_decimals(1)
                        .suffix(" с"),
                )
                .on_hover_text("Плавный переход между треками (0 — выключен)");
                ui.label("⇄");
                ui.separator();

                let pos = self.decks.position();
                if self.live {
                    ui.label(
                        RichText::new(format!("● В эфире  {}", fmt_time(pos)))
                            .color(Color32::LIGHT_RED),
                    );
                } else {
                    let total = self
                        .duration
                        .map(fmt_time)
                        .unwrap_or_else(|| "--:--".into());
                    ui.monospace(format!("{} / {}", fmt_time(pos), total));
                }

                if let (Some(total), false) = (self.duration, self.live) {
                    let total_s = total.as_secs_f32().max(0.1);
                    let mut value = self.seek_drag.unwrap_or(pos.as_secs_f32().min(total_s));
                    ui.spacing_mut().slider_width = ui.available_width() - 8.0;
                    let response = ui.add_enabled(
                        self.seekable,
                        egui::Slider::new(&mut value, 0.0..=total_s).show_value(false),
                    );
                    if response.dragged() || response.changed() {
                        self.seek_drag = Some(value);
                    }
                    if response.drag_stopped() || (response.changed() && !response.dragged()) {
                        self.seek_drag = None;
                        self.seek(Duration::from_secs_f32(value));
                    }
                }
            });
        });
        ui.add_space(6.0);
    }

    fn playlist_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Плейлист");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("…", |ui| {
                    if ui.button("Открыть .m3u / .pls…").clicked() {
                        self.import_playlist();
                    }
                    if ui
                        .add_enabled(
                            !self.playlist.is_empty(),
                            egui::Button::new("Сохранить как .m3u8…"),
                        )
                        .clicked()
                    {
                        self.export_playlist();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(!self.playlist.is_empty(), egui::Button::new("Очистить"))
                        .clicked()
                    {
                        self.clear_playlist();
                    }
                });
            });
        });
        ui.separator();
        if self.playlist.is_empty() {
            ui.label("Пусто. Добавьте файлы, перетащите их в окно или вставьте ссылку.");
            return;
        }
        let mut play = None;
        let mut remove = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, item) in self.playlist.iter().enumerate() {
                ui.horizontal(|ui| {
                    let icon = match item {
                        MediaSource::File(_) => "🎵",
                        MediaSource::Url(_) => "🌐",
                    };
                    let selected = self.current == Some(i);
                    let label = format!("{icon} {}", item.label());
                    let resp = ui
                        .selectable_label(selected, label)
                        .on_hover_text(match item {
                            MediaSource::File(p) => p.display().to_string(),
                            MediaSource::Url(u) => u.clone(),
                        });
                    if resp.double_clicked() || (resp.clicked() && !selected) {
                        play = Some(i);
                    }
                    if ui.small_button("✖").on_hover_text("Убрать").clicked() {
                        remove = Some(i);
                    }
                });
            }
        });
        if let Some(i) = play {
            self.play_index(i);
        }
        if let Some(i) = remove {
            self.remove(i);
        }
    }

    fn now_playing(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(12.0);
            let side =
                (ui.available_width().min(ui.available_height() - 160.0)).clamp(120.0, 420.0);
            match self.cover.as_ref().or(self.artist_image.as_ref()) {
                Some(p) => {
                    ui.add(
                        egui::Image::from_bytes(p.uri.clone(), p.bytes.clone())
                            .fit_to_exact_size(Vec2::splat(side))
                            .maintain_aspect_ratio(true)
                            .corner_radius(8.0),
                    );
                }
                None => {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 8.0, ui.visuals().faint_bg_color);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "♪",
                        egui::FontId::proportional(side / 3.0),
                        ui.visuals().weak_text_color(),
                    );
                }
            }
            ui.add_space(12.0);

            let title = self.info.title.as_deref().unwrap_or("Ничего не играет");
            ui.label(RichText::new(title).size(22.0).strong());

            if let Some(artist) = &self.info.artist {
                ui.horizontal(|ui| {
                    // Центрируем строку «фото + имя исполнителя».
                    let width = 40.0
                        + ui.fonts_mut(|f| {
                            f.layout_no_wrap(
                                artist.clone(),
                                egui::FontId::proportional(17.0),
                                Color32::WHITE,
                            )
                            .size()
                            .x
                        });
                    ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
                    if let Some(p) = &self.artist_image {
                        ui.add(
                            egui::Image::from_bytes(p.uri.clone(), p.bytes.clone())
                                .fit_to_exact_size(Vec2::splat(32.0))
                                .corner_radius(16.0),
                        );
                    }
                    ui.label(RichText::new(artist).size(17.0));
                });
            }
            if let Some(album) = &self.info.album {
                ui.label(RichText::new(album).italics().weak());
            }
            if self.state == PlayState::Loading {
                ui.add_space(6.0);
                ui.spinner();
            }
            if let Some(err) = &self.error {
                ui.add_space(6.0);
                ui.colored_label(Color32::LIGHT_RED, err);
            }
        });
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<MediaSource> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| MediaSource::File(f.path().to_path_buf()))
                .collect()
        });
        if !dropped.is_empty() {
            self.add_sources(dropped, false);
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
        self.handle_media_keys();
        self.handle_dropped_files(ctx);
        self.library.poll();

        // Конец трека: заранее грузим следующий и делаем плавный переход.
        self.auto_advance();
        if matches!(self.state, PlayState::Playing | PlayState::Loading) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Пробел: пауза / играть (если не печатаем в поле ввода).
        if ui.ctx().memory(|m| m.focused().is_none())
            && ui.input(|i| i.key_pressed(egui::Key::Space))
        {
            self.toggle();
        }

        if self.mini.active {
            self.mini_ui(ui);
            return;
        }

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("transport").show(ui, |ui| self.transport(ui));
        egui::Panel::right("playlist")
            .resizable(true)
            .default_size(300.0)
            .show(ui, |ui| self.playlist_panel(ui));
        egui::CentralPanel::default_margins().show(ui, |ui| match self.view {
            View::NowPlaying => self.now_playing(ui),
            View::Library => self.library_ui(ui),
        });
        self.eq_window(ui.ctx());
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let saved = Saved {
            playlist: self.playlist.clone(),
            volume: self.volume,
            crossfade_secs: self.crossfade_secs,
            eq: self.eq.clone(),
            view: self.view,
        };
        if let Ok(json) = serde_json::to_string(&saved) {
            storage.set_string(STORAGE_KEY, json);
        }
    }

    fn on_exit(&mut self) {
        if let Some(path) = self.now_playing_cover.take() {
            let _ = std::fs::remove_file(path.trim_start_matches("file://"));
        }
    }
}

fn fmt_time(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::fmt_time;
    use std::time::Duration;

    #[test]
    fn formats_time() {
        assert_eq!(fmt_time(Duration::from_secs(5)), "0:05");
        assert_eq!(fmt_time(Duration::from_secs(185)), "3:05");
        assert_eq!(fmt_time(Duration::from_secs(3725)), "1:02:05");
    }
}
