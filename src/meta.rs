//! Чтение тегов (название, исполнитель, альбом, встроенная обложка) через lofty.

use std::io::{Read, Seek};
use std::path::Path;
use std::sync::Arc;

use lofty::config::ParseOptions;
use lofty::picture::PictureType;
use lofty::prelude::*;
use lofty::probe::Probe;

/// Что известно о текущем треке.
#[derive(Clone, Debug, Default)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// Встроенная обложка (байты JPEG/PNG).
    pub cover: Option<Arc<[u8]>>,
}

impl TrackInfo {
    /// Разбирает строку вида «Исполнитель - Название» (так её отдают Icecast/Shoutcast).
    pub fn from_stream_title(stream_title: &str) -> Self {
        let stream_title = stream_title.trim();
        match stream_title.split_once(" - ") {
            Some((artist, title)) => Self {
                artist: non_empty(artist),
                title: non_empty(title),
                ..Default::default()
            },
            None => Self {
                title: non_empty(stream_title),
                ..Default::default()
            },
        }
    }
}

fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

fn parse_options() -> ParseOptions {
    // Свойства (длительность и т.п.) берём у декодера: так lofty не читает весь файл.
    ParseOptions::new().read_properties(false)
}

/// Читает теги из локального файла.
pub fn read_path(path: &Path) -> Option<TrackInfo> {
    let tagged = Probe::open(path)
        .ok()?
        .options(parse_options())
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    Some(from_tagged(&tagged))
}

/// Читает теги из любого источника с произвольным доступом (например, файла по HTTP).
/// Позиция чтения после вызова не определена: вызывающий должен сам вернуться в начало.
pub fn read_reader<R: Read + Seek>(reader: R) -> Option<TrackInfo> {
    let tagged = Probe::new(reader)
        .options(parse_options())
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    Some(from_tagged(&tagged))
}

fn from_tagged(tagged: &lofty::file::TaggedFile) -> TrackInfo {
    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return TrackInfo::default();
    };
    let pictures = tag.pictures();
    let cover = pictures
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures.first())
        .map(|p| Arc::<[u8]>::from(p.data()));
    TrackInfo {
        title: tag.title().map(|s| s.into_owned()),
        artist: tag.artist().map(|s| s.into_owned()),
        album: tag.album().map(|s| s.into_owned()),
        cover,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_icy_title() {
        let info = TrackInfo::from_stream_title("Slowdive - Souvlaki Space Station");
        assert_eq!(info.artist.as_deref(), Some("Slowdive"));
        assert_eq!(info.title.as_deref(), Some("Souvlaki Space Station"));
    }

    #[test]
    fn icy_title_without_artist() {
        let info = TrackInfo::from_stream_title("  Station jingle ");
        assert_eq!(info.artist, None);
        assert_eq!(info.title.as_deref(), Some("Station jingle"));
    }
}
