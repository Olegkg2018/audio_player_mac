//! Аудиоплеер для macOS: локальные файлы, файлы по ссылке и интернет-радио.
//! Показывает название, исполнителя, обложку и фото исполнителя,
//! работает с «Сейчас играет» в Пункте управления и медиаклавишами.

mod app;
mod artwork;
mod deck;
mod eq;
mod fader;
mod library;
mod loader;
mod meta;
mod playlist;

use loader::MediaSource;

fn main() -> eframe::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "audio_player_mac=info".into()),
        )
        .init();

    // Файлы и ссылки из командной строки сразу попадают в плейлист.
    let start_with: Vec<MediaSource> = std::env::args()
        .skip(1)
        .map(|arg| {
            if arg.starts_with("http://") || arg.starts_with("https://") {
                MediaSource::Url(arg)
            } else {
                MediaSource::File(arg.into())
            }
        })
        .collect();

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Audio Player")
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([640.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "audio_player_mac",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc, start_with)?))),
    )
}
