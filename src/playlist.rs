//! Плейлисты M3U/M3U8 и PLS: чтение и запись.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::loader::MediaSource;

pub const PLAYLIST_EXTENSIONS: &[&str] = &["m3u", "m3u8", "pls"];

pub fn is_playlist(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PLAYLIST_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Читает плейлист с диска. Относительные пути считаются от папки плейлиста.
pub fn read(path: &Path) -> Result<Vec<MediaSource>> {
    let bytes = std::fs::read(path).with_context(|| format!("не прочитать {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let base = path.parent().unwrap_or(Path::new("."));
    let is_pls = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pls"));
    Ok(if is_pls {
        parse_pls(&text, base)
    } else {
        parse_m3u(&text, base)
    })
}

/// Разбирает M3U: строки с `#` — комментарии и расширения, остальное — пути и ссылки.
pub fn parse_m3u(text: &str, base: &Path) -> Vec<MediaSource> {
    text.lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}'))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| entry(l, base))
        .collect()
}

/// Разбирает PLS: нужны только строки `FileN=...`.
pub fn parse_pls(text: &str, base: &Path) -> Vec<MediaSource> {
    let mut entries: Vec<(u32, MediaSource)> = text
        .lines()
        .filter_map(|l| {
            let (key, value) = l.trim().split_once('=')?;
            let n = key.trim().strip_prefix("File")?.parse().ok()?;
            let value = value.trim();
            (!value.is_empty()).then(|| (n, entry(value, base)))
        })
        .collect();
    entries.sort_by_key(|(n, _)| *n);
    entries.into_iter().map(|(_, e)| e).collect()
}

fn entry(line: &str, base: &Path) -> MediaSource {
    if line.starts_with("http://") || line.starts_with("https://") {
        return MediaSource::Url(line.to_owned());
    }
    let path = match line.strip_prefix("file://") {
        Some(rest) => PathBuf::from(
            urlencoding::decode(rest)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| rest.to_owned()),
        ),
        None => PathBuf::from(line),
    };
    MediaSource::File(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

/// Записывает плейлист в формате M3U8 (UTF-8, абсолютные пути).
pub fn write_m3u(path: &Path, items: &[MediaSource]) -> Result<()> {
    std::fs::write(path, to_m3u(items)).with_context(|| format!("не записать {}", path.display()))
}

pub fn to_m3u(items: &[MediaSource]) -> String {
    let mut out = String::from("#EXTM3U\n");
    for item in items {
        match item {
            MediaSource::File(p) => out.push_str(&p.to_string_lossy()),
            MediaSource::Url(u) => out.push_str(u),
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_round_trip() {
        let items = vec![
            MediaSource::File("/Music/Air/01 La femme d'argent.flac".into()),
            MediaSource::Url("https://ice6.somafm.com/groovesalad-128-mp3".into()),
        ];
        let text = to_m3u(&items);
        assert_eq!(parse_m3u(&text, Path::new("/")), items);
    }

    #[test]
    fn m3u_relative_and_file_urls() {
        let text =
            "\u{feff}#EXTM3U\n#EXTINF:123,Air - Intro\nAir/01.mp3\n\nfile:///Music/a%20b.mp3\n";
        let items = parse_m3u(text, Path::new("/Lists"));
        assert_eq!(
            items,
            vec![
                MediaSource::File("/Lists/Air/01.mp3".into()),
                MediaSource::File("/Music/a b.mp3".into()),
            ]
        );
    }

    #[test]
    fn pls_in_order() {
        let text = "[playlist]\nNumberOfEntries=2\nFile2=http://b/stream\nTitle2=B\nFile1=http://a/stream\nVersion=2\n";
        assert_eq!(
            parse_pls(text, Path::new("/")),
            vec![
                MediaSource::Url("http://a/stream".into()),
                MediaSource::Url("http://b/stream".into()),
            ]
        );
    }
}
