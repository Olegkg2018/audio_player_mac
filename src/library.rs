//! Медиатека: папки с музыкой сканируются в базу SQLite, по ней строятся списки
//! исполнителей и альбомов и работает быстрый поиск (FTS5).
//!
//! Файлы музыки никогда не изменяются. Повторное сканирование читает теги
//! только у новых и изменённых файлов (сравнивая время изменения и размер).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use lofty::config::ParseOptions;
use lofty::prelude::*;
use lofty::probe::Probe;
use rusqlite::{params, Connection};

/// Расширения файлов, которые попадают в медиатеку.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "mp4", "aac", "alac", "ogg", "oga", "opus", "wav", "aif", "aiff", "caf",
    "mka", "webm",
];

pub const UNKNOWN_ARTIST: &str = "Неизвестный исполнитель";
pub const UNKNOWN_ALBUM: &str = "Без альбома";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folders (
    path TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS tracks (
    id          INTEGER PRIMARY KEY,
    path        TEXT NOT NULL UNIQUE,
    folder      TEXT NOT NULL,
    title       TEXT NOT NULL,
    artist      TEXT NOT NULL,
    album       TEXT NOT NULL,
    album_artist TEXT NOT NULL,
    track_no    INTEGER,
    disc_no     INTEGER,
    year        INTEGER,
    genre       TEXT,
    duration_ms INTEGER,
    mtime       INTEGER NOT NULL,
    size        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS tracks_album ON tracks (album_artist, album);
CREATE INDEX IF NOT EXISTS tracks_folder ON tracks (folder);
CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5 (
    title, artist, album, album_artist,
    content = 'tracks', content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
    INSERT INTO tracks_fts (rowid, title, artist, album, album_artist)
    VALUES (new.id, new.title, new.artist, new.album, new.album_artist);
END;
CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
    INSERT INTO tracks_fts (tracks_fts, rowid, title, artist, album, album_artist)
    VALUES ('delete', old.id, old.title, old.artist, old.album, old.album_artist);
END;
CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks BEGIN
    INSERT INTO tracks_fts (tracks_fts, rowid, title, artist, album, album_artist)
    VALUES ('delete', old.id, old.title, old.artist, old.album, old.album_artist);
    INSERT INTO tracks_fts (rowid, title, artist, album, album_artist)
    VALUES (new.id, new.title, new.artist, new.album, new.album_artist);
END;
";

/// Трек из медиатеки.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Artist {
    pub name: String,
    pub albums: u32,
    pub tracks: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Album {
    pub artist: String,
    pub name: String,
    pub year: Option<u32>,
    pub tracks: u32,
}

/// Итог сканирования.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub seen: usize,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

/// Путь к базе по умолчанию: ~/Library/Application Support/audio_player_mac/library.db.
pub fn default_db_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("audio_player_mac")
        .join("library.db")
}

pub struct Library {
    conn: Connection,
}

impl Library {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("не создать папку {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("не открыть базу {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // WAL: сканер пишет в своём соединении, а интерфейс в это время читает.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    // ---------- папки ----------

    pub fn folders(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM folders ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(PathBuf::from)
            .collect())
    }

    pub fn add_folder(&self, folder: &Path) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO folders (path) VALUES (?1)",
            [path_str(folder)],
        )?;
        Ok(())
    }

    /// Убирает папку из медиатеки вместе с её треками (сами файлы не трогает).
    pub fn remove_folder(&self, folder: &Path) -> Result<()> {
        let folder = path_str(folder);
        self.conn
            .execute("DELETE FROM tracks WHERE folder = ?1", [&folder])?;
        self.conn
            .execute("DELETE FROM folders WHERE path = ?1", [&folder])?;
        Ok(())
    }

    // ---------- сканирование ----------

    /// Сканирует все папки медиатеки. `progress` получает число просмотренных файлов.
    pub fn scan_all(&mut self, mut progress: impl FnMut(usize)) -> Result<ScanStats> {
        let mut total = ScanStats::default();
        for folder in self.folders()? {
            let base = total.seen;
            let stats = self.scan_folder(&folder, |n| progress(base + n))?;
            total.seen += stats.seen;
            total.added += stats.added;
            total.updated += stats.updated;
            total.removed += stats.removed;
        }
        Ok(total)
    }

    pub fn scan_folder(
        &mut self,
        folder: &Path,
        mut progress: impl FnMut(usize),
    ) -> Result<ScanStats> {
        let folder_key = path_str(folder);
        let mut stats = ScanStats::default();

        // Что уже есть в базе: путь → (время изменения, размер).
        let mut known: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT path, mtime, size FROM tracks WHERE folder = ?1")?;
            let rows = stmt.query_map([&folder_key], |r| {
                Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?)))
            })?;
            for row in rows {
                let (path, stamp) = row?;
                known.insert(path, stamp);
            }
        }

        let files = if folder.is_dir() {
            audio_files(folder)
        } else {
            // Папка пропала (например, отключён внешний диск): треки не удаляем.
            tracing::warn!("папка медиатеки недоступна: {}", folder.display());
            return Ok(stats);
        };

        let tx = self.conn.transaction()?;
        let mut seen = HashSet::new();
        for path in files {
            stats.seen += 1;
            if stats.seen % 50 == 0 {
                progress(stats.seen);
            }
            let key = path_str(&path);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let stamp = (mtime(&meta), meta.len() as i64);
            seen.insert(key.clone());
            match known.get(&key) {
                Some(old) if *old == stamp => continue,
                Some(_) => stats.updated += 1,
                None => stats.added += 1,
            }
            let tags = read_tags(&path);
            tx.execute(
                "INSERT INTO tracks (path, folder, title, artist, album, album_artist,
                    track_no, disc_no, year, genre, duration_ms, mtime, size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT (path) DO UPDATE SET
                    folder = excluded.folder, title = excluded.title, artist = excluded.artist,
                    album = excluded.album, album_artist = excluded.album_artist,
                    track_no = excluded.track_no, disc_no = excluded.disc_no,
                    year = excluded.year, genre = excluded.genre,
                    duration_ms = excluded.duration_ms, mtime = excluded.mtime,
                    size = excluded.size",
                params![
                    key,
                    folder_key,
                    tags.title,
                    tags.artist,
                    tags.album,
                    tags.album_artist,
                    tags.track_no,
                    tags.disc_no,
                    tags.year,
                    tags.genre,
                    tags.duration_ms.map(|d| d as i64),
                    stamp.0,
                    stamp.1,
                ],
            )?;
        }
        for gone in known.keys().filter(|k| !seen.contains(*k)) {
            tx.execute("DELETE FROM tracks WHERE path = ?1", [gone])?;
            stats.removed += 1;
        }
        tx.commit()?;
        progress(stats.seen);
        Ok(stats)
    }

    // ---------- запросы ----------

    pub fn track_count(&self) -> Result<u32> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))?)
    }

    pub fn artists(&self) -> Result<Vec<Artist>> {
        let mut stmt = self.conn.prepare(
            "SELECT album_artist, COUNT(DISTINCT album), COUNT(*) FROM tracks
             GROUP BY album_artist ORDER BY album_artist = ?1, album_artist COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([UNKNOWN_ARTIST], |r| {
            Ok(Artist {
                name: r.get(0)?,
                albums: r.get(1)?,
                tracks: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Альбомы исполнителя или все альбомы (`None`).
    pub fn albums(&self, artist: Option<&str>) -> Result<Vec<Album>> {
        let mut stmt = self.conn.prepare(
            "SELECT album_artist, album, MAX(year), COUNT(*) FROM tracks
             WHERE ?1 IS NULL OR album_artist = ?1
             GROUP BY album_artist, album
             ORDER BY CASE WHEN ?1 IS NULL THEN album_artist END COLLATE NOCASE,
                      MAX(year), album COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([artist], |r| {
            Ok(Album {
                artist: r.get(0)?,
                name: r.get(1)?,
                year: r.get(2)?,
                tracks: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn album_tracks(&self, artist: &str, album: &str) -> Result<Vec<Track>> {
        self.tracks_where(
            "WHERE album_artist = ?1 AND album = ?2
             ORDER BY disc_no, track_no, path",
            params![artist, album],
        )
    }

    pub fn artist_tracks(&self, artist: &str) -> Result<Vec<Track>> {
        self.tracks_where(
            "WHERE album_artist = ?1
             ORDER BY year, album COLLATE NOCASE, disc_no, track_no, path",
            params![artist],
        )
    }

    /// Поиск по названию, исполнителю и альбому. Каждое слово ищется как начало слова.
    pub fn search(&self, query: &str, limit: u32) -> Result<Vec<Track>> {
        let Some(fts) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TRACK_COLUMNS} FROM tracks_fts
             JOIN tracks ON tracks.id = tracks_fts.rowid
             WHERE tracks_fts MATCH ?1
             ORDER BY rank LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![fts, limit], track_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn tracks_where(&self, clause: &str, params: impl rusqlite::Params) -> Result<Vec<Track>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {TRACK_COLUMNS} FROM tracks {clause}"))?;
        let rows = stmt.query_map(params, track_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

const TRACK_COLUMNS: &str = "tracks.id, tracks.path, tracks.title, tracks.artist, tracks.album,
    tracks.album_artist, tracks.track_no, tracks.disc_no, tracks.year, tracks.duration_ms";

fn track_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Track> {
    Ok(Track {
        id: r.get(0)?,
        path: PathBuf::from(r.get::<_, String>(1)?),
        title: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        album_artist: r.get(5)?,
        track_no: r.get(6)?,
        disc_no: r.get(7)?,
        year: r.get(8)?,
        duration_ms: r.get::<_, Option<i64>>(9)?.map(|d| d.max(0) as u64),
    })
}

/// Превращает ввод пользователя в запрос FTS5: `бит лет` → `"бит"* "лет"*`.
fn fts_query(query: &str) -> Option<String> {
    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Все аудиофайлы в папке и подпапках (скрытые файлы и папки пропускаются).
pub fn audio_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && is_audio_file(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Теги одного файла для медиатеки, с запасными значениями для пустых полей.
#[derive(Debug, Default)]
struct Tags {
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    track_no: Option<u32>,
    disc_no: Option<u32>,
    year: Option<u32>,
    genre: Option<String>,
    duration_ms: Option<u64>,
}

fn read_tags(path: &Path) -> Tags {
    let tagged = Probe::open(path)
        .ok()
        .map(|p| p.options(ParseOptions::new()))
        .and_then(|p| p.guess_file_type().ok())
        .and_then(|p| p.read().ok());
    let mut tags = Tags::default();
    if let Some(tagged) = &tagged {
        let duration = tagged.properties().duration();
        tags.duration_ms = (!duration.is_zero()).then_some(duration.as_millis() as u64);
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            let text = |s: Option<std::borrow::Cow<'_, str>>| {
                s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
            };
            tags.title = text(tag.title()).unwrap_or_default();
            tags.artist = text(tag.artist()).unwrap_or_default();
            tags.album = text(tag.album()).unwrap_or_default();
            tags.album_artist = tag
                .get_string(ItemKey::AlbumArtist)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            tags.genre = text(tag.genre());
            tags.track_no = tag.track();
            tags.disc_no = tag.disk();
            tags.year = tag.date().map(|d| d.year as u32);
        }
    }
    if tags.title.is_empty() {
        tags.title = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    if tags.artist.is_empty() {
        tags.artist = UNKNOWN_ARTIST.to_owned();
    }
    if tags.album_artist.is_empty() {
        tags.album_artist = tags.artist.clone();
    }
    if tags.album.is_empty() {
        tags.album = UNKNOWN_ALBUM.to_owned();
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("apm-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Пустой, но корректный WAV (без тегов).
    fn write_wav(path: &Path) {
        let rate: u32 = 8000;
        let data_len: u32 = rate * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        std::fs::write(path, bytes).unwrap();
    }

    /// Вставляет трек напрямую, как это сделал бы сканер.
    fn insert(lib: &Library, path: &str, title: &str, artist: &str, album: &str, n: u32) {
        lib.conn
            .execute(
                "INSERT INTO tracks (path, folder, title, artist, album, album_artist,
                    track_no, year, mtime, size)
                 VALUES (?1, '/m', ?2, ?3, ?4, ?3, ?5, 2001, 0, 0)",
                params![path, title, artist, album, n],
            )
            .unwrap();
    }

    #[test]
    fn scan_adds_updates_and_removes() {
        let dir = temp_dir("scan");
        std::fs::create_dir_all(dir.join("Album")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        write_wav(&dir.join("Album/01 First.wav"));
        write_wav(&dir.join("Album/02 Second.wav"));
        write_wav(&dir.join(".hidden/skip.wav"));
        std::fs::write(dir.join("Album/cover.jpg"), b"not audio").unwrap();

        let mut lib = Library::open_in_memory().unwrap();
        lib.add_folder(&dir).unwrap();
        let stats = lib.scan_all(|_| {}).unwrap();
        assert_eq!((stats.seen, stats.added), (2, 2));
        assert_eq!(lib.track_count().unwrap(), 2);

        // Повторное сканирование ничего не перечитывает.
        let stats = lib.scan_all(|_| {}).unwrap();
        assert_eq!((stats.added, stats.updated, stats.removed), (0, 0, 0));

        std::fs::remove_file(dir.join("Album/02 Second.wav")).unwrap();
        let stats = lib.scan_all(|_| {}).unwrap();
        assert_eq!(stats.removed, 1);

        let tracks = lib.artist_tracks(UNKNOWN_ARTIST).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "01 First");
        assert_eq!(tracks[0].album, UNKNOWN_ALBUM);
        assert!(tracks[0]
            .duration_ms
            .is_some_and(|d| (900..1100).contains(&d)));

        lib.remove_folder(&dir).unwrap();
        assert_eq!(lib.track_count().unwrap(), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn artists_albums_and_tracks() {
        let lib = Library::open_in_memory().unwrap();
        insert(&lib, "/m/b2.flac", "Two", "Björk", "Debut", 2);
        insert(&lib, "/m/b1.flac", "One", "Björk", "Debut", 1);
        insert(&lib, "/m/a1.flac", "Intro", "Air", "Moon Safari", 1);
        insert(&lib, "/m/u.mp3", "x", UNKNOWN_ARTIST, UNKNOWN_ALBUM, 1);

        let artists: Vec<String> = lib.artists().unwrap().into_iter().map(|a| a.name).collect();
        // Неизвестный исполнитель всегда в конце.
        assert_eq!(artists, ["Air", "Björk", UNKNOWN_ARTIST]);

        let albums = lib.albums(Some("Björk")).unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].tracks, 2);
        assert_eq!(lib.albums(None).unwrap().len(), 3);

        let titles: Vec<String> = lib
            .album_tracks("Björk", "Debut")
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, ["One", "Two"]);
    }

    #[test]
    fn search_matches_prefixes_and_diacritics() {
        let lib = Library::open_in_memory().unwrap();
        insert(&lib, "/m/1.flac", "Человек и кошка", "Ноль", "Песня", 1);
        insert(&lib, "/m/2.flac", "Hyperballad", "Björk", "Post", 1);

        assert_eq!(lib.search("кош", 10).unwrap().len(), 1);
        assert_eq!(lib.search("bjork hyper", 10).unwrap().len(), 1);
        assert_eq!(lib.search("Post", 10).unwrap()[0].title, "Hyperballad");
        assert!(lib.search("  ", 10).unwrap().is_empty());
        // Кавычки и спецсимволы FTS не ломают запрос.
        assert!(lib.search("\"*)(", 10).unwrap().is_empty());
    }

    #[test]
    fn fts_query_quotes_words() {
        assert_eq!(fts_query("a b").as_deref(), Some("\"a\"* \"b\"*"));
        assert_eq!(fts_query("--"), None);
    }
}
