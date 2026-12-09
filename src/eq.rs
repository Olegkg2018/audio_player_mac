//! Десятиполосный эквалайзер (пиковые фильтры RBJ «biquad») и предусилитель.
//!
//! Настройки живут в [`EqSettings`] и меняются из потока интерфейса;
//! каждый трек оборачивается в [`Equalizer`], который пересчитывает
//! коэффициенты, как только настройки поменялись.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

/// Центральные частоты полос, Гц.
pub const BANDS: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
/// Пределы усиления полосы, дБ.
pub const MAX_GAIN_DB: f32 = 12.0;
/// Добротность полос: при шаге в октаву соседние полосы плавно перекрываются.
const Q: f32 = 1.41;

/// Готовые настройки: название и усиление по полосам.
pub const PRESETS: &[(&str, [f32; 10])] = &[
    ("Ровно", [0.0; 10]),
    ("Бас", [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    (
        "Высокие",
        [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0],
    ),
    (
        "Голос",
        [-2.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0],
    ),
    ("Рок", [4.0, 3.0, 1.0, -1.0, -2.0, -1.0, 1.0, 3.0, 4.0, 4.0]),
    (
        "Электроника",
        [5.0, 4.0, 1.0, 0.0, -2.0, 1.0, 0.0, 1.0, 4.0, 5.0],
    ),
    (
        "Классика",
        [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, -1.0, -1.0, 1.0, 2.0],
    ),
    (
        "Тихо (ночь)",
        [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0],
    ),
];

/// Общие настройки эквалайзера (одни на все треки).
#[derive(Debug)]
pub struct EqSettings {
    enabled: AtomicBool,
    gains: [AtomicU32; 10],
    preamp: AtomicU32,
    version: AtomicU64,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            gains: std::array::from_fn(|_| AtomicU32::new(0f32.to_bits())),
            preamp: AtomicU32::new(0f32.to_bits()),
            version: AtomicU64::new(1),
        }
    }
}

impl EqSettings {
    pub fn set(&self, enabled: bool, gains_db: &[f32; 10], preamp_db: f32) {
        self.enabled.store(enabled, Ordering::Relaxed);
        for (slot, gain) in self.gains.iter().zip(gains_db) {
            let gain = gain.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
            slot.store(gain.to_bits(), Ordering::Relaxed);
        }
        let preamp = preamp_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
        self.preamp.store(preamp.to_bits(), Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    fn snapshot(&self) -> (bool, [f32; 10], f32) {
        let gains = std::array::from_fn(|i| f32::from_bits(self.gains[i].load(Ordering::Relaxed)));
        (
            self.enabled.load(Ordering::Relaxed),
            gains,
            f32::from_bits(self.preamp.load(Ordering::Relaxed)),
        )
    }
}

/// Коэффициенты одного фильтра (уже поделённые на a0).
#[derive(Clone, Copy, Debug, Default)]
struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    /// Пиковый фильтр из «Audio EQ Cookbook» (R. Bristow-Johnson).
    fn peaking(freq: f32, gain_db: f32, sample_rate: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let alpha = w0.sin() / (2.0 * Q);
        let cos = w0.cos();
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

/// Состояние фильтра для одного канала (Direct Form I).
#[derive(Clone, Copy, Debug, Default)]
struct State {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl State {
    #[inline]
    fn process(&mut self, c: &Coeffs, x: f32) -> f32 {
        let y = c.b0 * x + c.b1 * self.x1 + c.b2 * self.x2 - c.a1 * self.y1 - c.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Источник, пропущенный через эквалайзер.
pub struct Equalizer<S> {
    input: S,
    settings: Arc<EqSettings>,
    seen_version: u64,
    enabled: bool,
    preamp: f32,
    /// Активные полосы (с ненулевым усилением и ниже частоты Найквиста).
    coeffs: Vec<Coeffs>,
    /// `states[канал * число_полос + полоса]`.
    states: Vec<State>,
    sample_rate: u32,
    channels: u16,
    channel: usize,
}

impl<S: Source> Equalizer<S> {
    pub fn new(input: S, settings: Arc<EqSettings>) -> Self {
        let mut eq = Self {
            sample_rate: input.sample_rate().get(),
            channels: input.channels().get(),
            input,
            settings,
            seen_version: 0,
            enabled: false,
            preamp: 1.0,
            coeffs: Vec::new(),
            states: Vec::new(),
            channel: 0,
        };
        eq.refresh(true);
        eq
    }

    /// Пересчитывает коэффициенты, если поменялись настройки или формат потока.
    fn refresh(&mut self, force: bool) {
        let version = self.settings.version.load(Ordering::Acquire);
        if version == self.seen_version && !force {
            return;
        }
        self.seen_version = version;
        let (enabled, gains, preamp_db) = self.settings.snapshot();
        let nyquist = self.sample_rate as f32 / 2.0;
        let coeffs: Vec<Coeffs> = BANDS
            .iter()
            .zip(gains)
            .filter(|(freq, gain)| gain.abs() > 0.05 && **freq < nyquist * 0.9)
            .map(|(freq, gain)| Coeffs::peaking(*freq, gain, self.sample_rate as f32))
            .collect();
        // Состояние сбрасываем, только если поменялся набор полос: так ползунок
        // можно двигать во время игры без щелчков.
        if coeffs.len() != self.coeffs.len() || force {
            self.states = vec![State::default(); coeffs.len() * self.channels as usize];
        }
        self.coeffs = coeffs;
        self.enabled = enabled;
        self.preamp = 10f32.powf(preamp_db / 20.0);
    }
}

impl<S: Source> Iterator for Equalizer<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.channel == 0 {
            // Начало кадра: самое дешёвое место проверить настройки и формат.
            let (rate, channels) = (self.input.sample_rate().get(), self.input.channels().get());
            let format_changed = rate != self.sample_rate || channels != self.channels;
            if format_changed {
                self.sample_rate = rate;
                self.channels = channels;
            }
            self.refresh(format_changed);
        }
        let sample = self.input.next()?;
        let channel = self.channel;
        self.channel = (self.channel + 1) % self.channels as usize;
        if !self.enabled {
            return Some(sample);
        }
        let bands = self.coeffs.len();
        let mut y = sample * self.preamp;
        let states = &mut self.states[channel * bands..(channel + 1) * bands];
        for (state, c) in states.iter_mut().zip(&self.coeffs) {
            y = state.process(c, y);
        }
        Some(y)
    }
}

impl<S: Source> Source for Equalizer<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.input.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.input.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.input.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        // После перемотки старое состояние фильтров только даст щелчок.
        self.states.iter_mut().for_each(|s| *s = State::default());
        self.channel = 0;
        self.input.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::source::SineWave;

    const RATE: u32 = 48_000;

    /// Амплитуда синуса `freq` Гц после эквалайзера (по установившемуся участку).
    fn peak_after(settings: &Arc<EqSettings>, freq: f32) -> f32 {
        let tone = SineWave::new(freq).take_duration(Duration::from_millis(500));
        let eq = Equalizer::new(tone, settings.clone());
        eq.skip(RATE as usize / 4)
            .fold(0.0f32, |peak, s| peak.max(s.abs()))
    }

    #[test]
    fn disabled_is_transparent() {
        let settings = Arc::new(EqSettings::default());
        settings.set(false, &[12.0; 10], 6.0);
        let peak = peak_after(&settings, 1000.0);
        assert!((peak - 1.0).abs() < 0.01, "{peak}");
    }

    #[test]
    fn flat_is_transparent() {
        let settings = Arc::new(EqSettings::default());
        settings.set(true, &[0.0; 10], 0.0);
        let peak = peak_after(&settings, 440.0);
        assert!((peak - 1.0).abs() < 0.01, "{peak}");
    }

    #[test]
    fn boosts_only_its_band() {
        let settings = Arc::new(EqSettings::default());
        let mut gains = [0.0; 10];
        gains[5] = 6.0; // 1 кГц
        settings.set(true, &gains, 0.0);
        let boosted = peak_after(&settings, 1000.0);
        let far = peak_after(&settings, 60.0);
        // +6 дБ ≈ ×2.
        assert!((boosted - 2.0).abs() < 0.1, "1 кГц: {boosted}");
        assert!((far - 1.0).abs() < 0.05, "60 Гц: {far}");
    }

    #[test]
    fn preamp_scales_signal() {
        let settings = Arc::new(EqSettings::default());
        settings.set(true, &[0.0; 10], -6.0);
        let peak = peak_after(&settings, 1000.0);
        assert!((peak - 0.5).abs() < 0.02, "{peak}");
    }

    #[test]
    fn settings_apply_while_playing() {
        let settings = Arc::new(EqSettings::default());
        let tone = SineWave::new(1000.0).take_duration(Duration::from_secs(1));
        let mut eq = Equalizer::new(tone, settings.clone());
        let before = (&mut eq)
            .take(RATE as usize / 4)
            .fold(0.0f32, |p, s| p.max(s.abs()));
        settings.set(true, &[0.0; 10], -6.0);
        let after = (&mut eq)
            .take(RATE as usize / 4)
            .fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((before - 1.0).abs() < 0.01);
        assert!((after - 0.5).abs() < 0.02, "{after}");
    }
}
