//! Плавная громкость для кроссфейда: обёртка над источником звука, громкость
//! которой меняется по линейной кривой с точностью до сэмпла.
//!
//! Управление идёт из потока интерфейса через [`FadeControl`], а сама кривая
//! считается в звуковом потоке, поэтому переход не «ступенчатый».

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

/// Пульт управления громкостью одного источника.
#[derive(Debug)]
pub struct FadeControl {
    target: AtomicU32,
    duration_ms: AtomicU32,
    /// Меняется при каждой новой команде, чтобы источник пересчитал кривую.
    version: AtomicU64,
    /// Закончить источник, когда громкость дошла до нуля.
    stop_when_silent: AtomicBool,
}

impl FadeControl {
    fn new() -> Self {
        Self {
            target: AtomicU32::new(1.0f32.to_bits()),
            duration_ms: AtomicU32::new(0),
            version: AtomicU64::new(0),
            stop_when_silent: AtomicBool::new(false),
        }
    }

    /// Плавно довести громкость до `target` за `duration`.
    pub fn fade_to(&self, target: f32, duration: Duration) {
        self.target.store(target.to_bits(), Ordering::Relaxed);
        self.duration_ms.store(
            duration.as_millis().min(u32::MAX as u128) as u32,
            Ordering::Relaxed,
        );
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Затухание до тишины, после чего источник заканчивается и освобождает плеер.
    pub fn fade_out_and_stop(&self, duration: Duration) {
        self.stop_when_silent.store(true, Ordering::Relaxed);
        self.fade_to(0.0, duration);
    }
}

/// Источник с управляемой громкостью.
pub struct Fader<S> {
    input: S,
    control: Arc<FadeControl>,
    seen_version: u64,
    gain: f32,
    target: f32,
    step: f32,
    stopped: bool,
}

impl<S: Source> Fader<S> {
    /// Оборачивает источник. `start_gain` — громкость в первый момент
    /// (0 для плавного появления, 1 для обычного старта).
    pub fn new(input: S, start_gain: f32) -> (Self, Arc<FadeControl>) {
        let control = Arc::new(FadeControl::new());
        control
            .target
            .store(start_gain.to_bits(), Ordering::Relaxed);
        let fader = Self {
            input,
            control: control.clone(),
            seen_version: 0,
            gain: start_gain,
            target: start_gain,
            step: 0.0,
            stopped: false,
        };
        (fader, control)
    }

    fn refresh(&mut self) {
        let version = self.control.version.load(Ordering::Acquire);
        if version == self.seen_version {
            return;
        }
        self.seen_version = version;
        self.target = f32::from_bits(self.control.target.load(Ordering::Relaxed));
        let ms = self.control.duration_ms.load(Ordering::Relaxed) as f32;
        let samples = ms / 1000.0
            * self.input.sample_rate().get() as f32
            * self.input.channels().get() as f32;
        self.step = if samples < 1.0 {
            self.target - self.gain
        } else {
            (self.target - self.gain) / samples
        };
    }
}

impl<S: Source> Iterator for Fader<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.stopped {
            return None;
        }
        // Чтение атомика на каждом сэмпле дешёвое, зато команда срабатывает сразу.
        self.refresh();
        let sample = self.input.next()?;

        if self.step != 0.0 {
            self.gain += self.step;
            let reached = (self.step > 0.0 && self.gain >= self.target)
                || (self.step < 0.0 && self.gain <= self.target);
            if reached {
                self.gain = self.target;
                self.step = 0.0;
            }
        }
        if self.gain <= 0.0
            && self.step == 0.0
            && self.control.stop_when_silent.load(Ordering::Relaxed)
        {
            self.stopped = true;
            return None;
        }
        Some(sample * self.gain as Sample)
    }
}

impl<S: Source> Source for Fader<S> {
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
        self.input.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Бесконечный сигнал 1.0, 1000 Гц, моно: удобно считать сэмплы.
    struct Ones;
    impl Iterator for Ones {
        type Item = Sample;
        fn next(&mut self) -> Option<Sample> {
            Some(1.0)
        }
    }
    impl Source for Ones {
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> ChannelCount {
            ChannelCount::new(1).unwrap()
        }
        fn sample_rate(&self) -> SampleRate {
            SampleRate::new(1000).unwrap()
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn fades_in_linearly() {
        let (mut fader, control) = Fader::new(Ones, 0.0);
        control.fade_to(1.0, Duration::from_millis(100)); // 100 сэмплов
        let samples: Vec<Sample> = (&mut fader).take(200).collect();
        assert!(samples[0] < 0.02);
        assert!((samples[49] - 0.5).abs() < 0.02, "{}", samples[49]);
        assert!((samples[150] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn fade_out_and_stop_ends_source() {
        let (mut fader, control) = Fader::new(Ones, 1.0);
        assert_eq!(fader.next(), Some(1.0));
        control.fade_out_and_stop(Duration::from_millis(100));
        let rest: Vec<Sample> = (&mut fader).take(1000).collect();
        assert!(
            rest.len() <= 101,
            "источник должен закончиться, len={}",
            rest.len()
        );
        assert!(rest.windows(2).all(|w| w[1] <= w[0]));
    }
}
