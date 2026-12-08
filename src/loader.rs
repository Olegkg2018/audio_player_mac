//! Открытие трека (локальный файл, файл по HTTP или интернет-радио) и запуск воспроизведения.

use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use icy_metadata::{IcyHeaders, IcyMetadataReader, RequestIcyMetadata};
use rodio::{Decoder, Player, Source};
use stream_download::http::reqwest::Client;
use stream_download::http::HttpStream;
use stream_download::source::{ContentLength, SourceStream};
use stream_download::storage::bounded::BoundedStorageProvider;
use stream_download::storage::memory::MemoryStorageProvider;
use stream_download::storage::temp::TempStorageProvider;
use stream_download::{Settings, StreamDownload};

use crate::meta::{self, TrackInfo};

/// Что играть.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MediaSource {
    File(PathBuf),
    Url(String),
}

impl MediaSource {
    pub fn label(&self) -> String {
        match self {
            MediaSource::File(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            MediaSource::Url(u) => u.clone(),
        }
    }
}

/// События от фоновых задач к интерфейсу. `generation` отличает текущий трек от
/// уже переключённого, чтобы запоздавший результат не перезаписал новый.
pub enum Event {
    Started {
        generation: u64,
        duration: Option<Duration>,
        seekable: bool,
        live: bool,
    },
    Info {
        generation: u64,
        info: TrackInfo,
    },
    ArtistImage {
        generation: u64,
        artist: String,
        image: Option<Arc<[u8]>>,
    },
    AlbumCover {
        generation: u64,
        artist: String,
        title: String,
        image: Option<Arc<[u8]>>,
    },
    Error {
        generation: u64,
        message: String,
    },
}

/// То, что фоновой задаче нужно от приложения.
#[derive(Clone)]
pub struct Shared {
    pub player: Arc<Player>,
    pub generation: Arc<AtomicU64>,
    pub tx: Sender<Event>,
    pub ctx: eframe::egui::Context,
}

impl Shared {
    pub fn send(&self, event: Event) {
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == generation
    }

    /// Ставит готовый источник в плеер, если пользователь ещё не переключил трек.
    fn start<S>(&self, generation: u64, source: S, seekable: bool, live: bool) -> bool
    where
        S: Source + Send + 'static,
    {
        if !self.is_current(generation) {
            return false;
        }
        let duration = source.total_duration();
        self.player.clear();
        self.player.append(source);
        self.player.play();
        self.send(Event::Started {
            generation,
            duration,
            seekable,
            live,
        });
        true
    }
}

/// Загружает трек и запускает его. Ошибка отправляется в интерфейс.
pub async fn load(shared: Shared, generation: u64, source: MediaSource) {
    let result = match source {
        MediaSource::File(path) => {
            let shared = shared.clone();
            tokio::task::spawn_blocking(move || load_file(&shared, generation, path))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
        }
        MediaSource::Url(url) => load_url(&shared, generation, &url).await,
    };
    if let Err(err) = result {
        tracing::warn!("не удалось открыть трек: {err:#}");
        shared.send(Event::Error {
            generation,
            message: format!("{err:#}"),
        });
    }
}

fn load_file(shared: &Shared, generation: u64, path: PathBuf) -> Result<()> {
    let info = meta::read_path(&path).unwrap_or_default();
    shared.send(Event::Info { generation, info });

    let file = File::open(&path).with_context(|| format!("не открыть {}", path.display()))?;
    let len = file.metadata()?.len();
    let mut builder = Decoder::builder()
        .with_data(BufReader::new(file))
        .with_byte_len(len)
        .with_seekable(true);
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        builder = builder.with_hint(ext);
    }
    let decoder = builder.build().context("формат не поддерживается")?;
    shared.start(generation, decoder, true, false);
    Ok(())
}

async fn load_url(shared: &Shared, generation: u64, url: &str) -> Result<()> {
    let url: reqwest::Url = url.parse().context("неверный адрес")?;
    // Просим сервер Icecast/Shoutcast вкладывать в поток название текущей песни.
    let client = Client::builder().request_icy_metadata().build()?;
    let stream = HttpStream::new(client, url.clone())
        .await
        .map_err(|e| anyhow!("{e}"))
        .context("сервер не ответил")?;

    let icy = IcyHeaders::parse_from_headers(stream.headers());
    let mime = stream
        .content_type()
        .as_ref()
        .map(|ct| format!("{}/{}", ct.r#type, ct.subtype));
    let hint = url
        .path()
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());

    // Радио: есть ICY-метки или у потока нет длины. Иначе это обычный файл.
    let interval = icy.metadata_interval();
    let has_length = matches!(stream.content_length(), ContentLength::Static(_));
    if interval.is_some() || !has_length {
        load_radio(shared, generation, stream, icy, interval, mime).await
    } else {
        load_remote_file(shared, generation, stream, mime, hint).await
    }
}

/// Интернет-радио. Названия песен приходят внутри потока (ICY), если сервер их отдаёт.
async fn load_radio(
    shared: &Shared,
    generation: u64,
    stream: HttpStream<Client>,
    icy: IcyHeaders,
    interval: Option<NonZeroUsize>,
    mime: Option<String>,
) -> Result<()> {
    let station = icy.name().map(str::to_owned);
    shared.send(Event::Info {
        generation,
        info: TrackInfo {
            title: station.clone(),
            album: station.clone(),
            ..Default::default()
        },
    });

    // Буфер примерно на 5 секунд звука.
    let bitrate_kbit = icy.bitrate().unwrap_or(128).max(32) as u64;
    let prefetch = bitrate_kbit / 8 * 1024 * 5;
    let reader = StreamDownload::from_stream(
        stream,
        // Ограниченный буфер: радио играет бесконечно, память не должна расти.
        BoundedStorageProvider::new(
            MemoryStorageProvider,
            NonZeroUsize::new(1024 * 1024).unwrap(),
        ),
        Settings::default().prefetch_bytes(prefetch),
    )
    .await
    .map_err(|e| anyhow!("{e}"))
    .context("не удалось начать загрузку потока")?;

    let shared2 = shared.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let meta_shared = shared2.clone();
        let reader = IcyMetadataReader::new(reader, interval, move |metadata| {
            let Ok(metadata) = metadata else { return };
            if let Some(title) = metadata.stream_title() {
                let mut info = TrackInfo::from_stream_title(title);
                info.album = station.clone();
                meta_shared.send(Event::Info { generation, info });
            }
        });
        let mut builder = Decoder::builder().with_data(reader).with_seekable(false);
        if let Some(mime) = &mime {
            builder = builder.with_mime_type(mime);
        }
        let decoder = builder.build().context("формат потока не поддерживается")?;
        shared2.start(generation, decoder, false, true);
        Ok(())
    })
    .await??;
    Ok(())
}

/// Обычный файл на сервере (mp3/flac/m4a по прямой ссылке): можно перематывать.
async fn load_remote_file(
    shared: &Shared,
    generation: u64,
    stream: HttpStream<Client>,
    mime: Option<String>,
    hint: Option<String>,
) -> Result<()> {
    let len = match stream.content_length() {
        ContentLength::Static(len) => Some(len),
        _ => None,
    };
    let reader =
        StreamDownload::from_stream(stream, TempStorageProvider::new(), Settings::default())
            .await
            .map_err(|e| anyhow!("{e}"))
            .context("не удалось начать загрузку файла")?;

    let shared2 = shared.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut reader = reader;
        let info = meta::read_reader(&mut reader).unwrap_or_default();
        shared2.send(Event::Info { generation, info });
        reader.seek(SeekFrom::Start(0))?;

        let mut builder = Decoder::builder().with_data(reader).with_seekable(true);
        if let Some(len) = len {
            builder = builder.with_byte_len(len);
        }
        if let Some(mime) = &mime {
            builder = builder.with_mime_type(mime);
        }
        if let Some(hint) = &hint {
            builder = builder.with_hint(hint);
        }
        let decoder = builder.build().context("формат файла не поддерживается")?;
        shared2.start(generation, decoder, true, false);
        Ok(())
    })
    .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Простой WAV: 1 секунда тишины, 8 кГц, моно, 16 бит.
    fn write_wav(path: &std::path::Path) {
        let rate: u32 = 8000;
        let data_len: u32 = rate * 2;
        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&1u16.to_le_bytes()).unwrap(); // моно
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 2).to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_len as usize]).unwrap();
    }

    fn shared() -> (Shared, std::sync::mpsc::Receiver<Event>) {
        // Плеер без звуковой карты: для теста достаточно очереди.
        let (player, _output) = Player::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Shared {
            player: Arc::new(player),
            generation: Arc::new(AtomicU64::new(1)),
            tx,
            ctx: Default::default(),
        };
        (shared, rx)
    }

    #[test]
    fn local_file_starts_with_duration() {
        let dir = std::env::temp_dir().join(format!("apm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("silence.wav");
        write_wav(&path);

        let (shared, rx) = shared();
        load_file(&shared, 1, path).unwrap();

        let mut started = None;
        while let Ok(event) = rx.try_recv() {
            if let Event::Started {
                duration, seekable, ..
            } = event
            {
                started = Some((duration, seekable));
            }
        }
        let (duration, seekable) = started.expect("трек должен запуститься");
        assert!(seekable);
        let secs = duration.expect("длительность известна").as_secs_f32();
        assert!((secs - 1.0).abs() < 0.05, "длительность {secs}");
        assert!(!shared.player.empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn stale_generation_is_ignored() {
        let dir = std::env::temp_dir().join(format!("apm-test2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("silence.wav");
        write_wav(&path);

        let (shared, rx) = shared();
        shared.generation.store(2, Ordering::SeqCst);
        load_file(&shared, 1, path).unwrap();

        assert!(rx.try_iter().all(|e| !matches!(e, Event::Started { .. })));
        assert!(shared.player.empty());
        std::fs::remove_dir_all(dir).ok();
    }
}
