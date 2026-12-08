//! Поиск картинок в интернете, если их нет в файле.
//!
//! Используется открытое API Deezer: ключ не нужен.
//! Фото исполнителя: `GET https://api.deezer.com/search/artist?q=<имя>`
//! Обложка альбома:  `GET https://api.deezer.com/search?q=artist:"…" track:"…"`

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

const API: &str = "https://api.deezer.com";

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("audio_player_mac/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
        .expect("reqwest client")
}

/// Фото исполнителя по имени.
pub async fn artist_image(client: &reqwest::Client, artist: &str) -> Result<Option<Arc<[u8]>>> {
    let url = format!(
        "{API}/search/artist?limit=1&q={}",
        urlencoding::encode(artist)
    );
    let json: Value = get_json(client, &url).await?;
    let picture = json["data"][0]["picture_xl"]
        .as_str()
        .or_else(|| json["data"][0]["picture_big"].as_str());
    match picture {
        Some(pic) if !pic.is_empty() => Ok(Some(download(client, pic).await?)),
        _ => Ok(None),
    }
}

/// Обложка альбома по исполнителю и названию трека.
pub async fn album_cover(
    client: &reqwest::Client,
    artist: &str,
    title: &str,
) -> Result<Option<Arc<[u8]>>> {
    let query = format!(
        "artist:\"{}\" track:\"{}\"",
        artist.replace('"', ""),
        title.replace('"', "")
    );
    let url = format!("{API}/search?limit=1&q={}", urlencoding::encode(&query));
    let json: Value = get_json(client, &url).await?;
    match json["data"][0]["album"]["cover_xl"].as_str() {
        Some(pic) if !pic.is_empty() => Ok(Some(download(client, pic).await?)),
        _ => Ok(None),
    }
}

async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value> {
    let text = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    serde_json::from_str(&text).context("Deezer вернул не JSON")
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Arc<[u8]>> {
    let bytes = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(Arc::from(bytes.as_ref()))
}
