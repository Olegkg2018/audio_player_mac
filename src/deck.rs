//! Две «деки» для кроссфейда: пока старый трек затухает на одной,
//! новый плавно появляется на другой.

use std::sync::Arc;
use std::time::Duration;

use rodio::mixer::Mixer;
use rodio::source::SeekError;
use rodio::{Player, Source};

use crate::eq::{EqSettings, Equalizer};
use crate::fader::{FadeControl, Fader};

pub struct Decks {
    players: [Player; 2],
    faders: [Option<Arc<FadeControl>>; 2],
    active: usize,
    eq: Arc<EqSettings>,
}

impl Decks {
    pub fn new(mixer: &Mixer, eq: Arc<EqSettings>) -> Self {
        Self::from_players([Player::connect_new(mixer), Player::connect_new(mixer)], eq)
    }

    fn from_players(players: [Player; 2], eq: Arc<EqSettings>) -> Self {
        Self {
            players,
            faders: [None, None],
            active: 0,
            eq,
        }
    }

    fn active(&self) -> &Player {
        &self.players[self.active]
    }

    /// Включает новый трек. Если сейчас что-то звучит и `crossfade` не нулевой,
    /// старый трек затухает, а новый нарастает за это время.
    pub fn start<S>(&mut self, source: S, crossfade: Duration)
    where
        S: Source + Send + 'static,
    {
        let overlap = !crossfade.is_zero() && !self.active().empty() && !self.active().is_paused();
        if overlap {
            if let Some(fader) = &self.faders[self.active] {
                fader.fade_out_and_stop(crossfade);
            }
            self.active = 1 - self.active;
        } else {
            self.stop();
        }

        let player = &self.players[self.active];
        player.clear();
        let source = Equalizer::new(source, self.eq.clone());
        let (fader, control) = Fader::new(source, if overlap { 0.0 } else { 1.0 });
        if overlap {
            control.fade_to(1.0, crossfade);
        }
        player.append(fader);
        player.play();
        self.faders[self.active] = Some(control);
    }

    pub fn stop(&mut self) {
        for (player, fader) in self.players.iter().zip(self.faders.iter_mut()) {
            player.clear();
            *fader = None;
        }
    }

    pub fn pause(&self) {
        self.players.iter().for_each(Player::pause);
    }

    pub fn play(&self) {
        for player in &self.players {
            if !player.empty() {
                player.play();
            }
        }
    }

    pub fn set_volume(&self, volume: f32) {
        for player in &self.players {
            player.set_volume(volume as _);
        }
    }

    /// Позиция текущего (нарастающего или единственного) трека.
    pub fn position(&self) -> Duration {
        self.active().get_pos()
    }

    pub fn try_seek(&self, pos: Duration) -> Result<(), SeekError> {
        self.active().try_seek(pos)
    }

    /// Текущий трек доиграл (или ничего не играет).
    pub fn finished(&self) -> bool {
        self.active().empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::source::SineWave;

    fn decks() -> Decks {
        // Плееры без звуковой карты: их выход крутим в фоновом потоке вместо звукового.
        let player = || {
            let (player, output) = Player::new();
            std::thread::spawn(move || output.for_each(drop));
            player
        };
        Decks::from_players([player(), player()], Default::default())
    }

    fn tone() -> impl Source + Send {
        SineWave::new(440.0).take_duration(Duration::from_secs(5))
    }

    #[test]
    fn first_track_starts_without_overlap() {
        let mut decks = decks();
        decks.start(tone(), Duration::from_secs(3));
        assert_eq!(decks.active, 0);
        assert!(!decks.players[0].empty());
        assert!(decks.players[1].empty());
    }

    #[test]
    fn next_track_crossfades_on_other_deck() {
        let mut decks = decks();
        decks.start(tone(), Duration::from_secs(3));
        decks.start(tone(), Duration::from_secs(3));
        assert_eq!(decks.active, 1);
        // Старый трек ещё звучит (затухает), новый уже в очереди.
        assert!(!decks.players[0].empty());
        assert!(!decks.players[1].empty());
    }

    #[test]
    fn zero_crossfade_replaces_immediately() {
        let mut decks = decks();
        decks.start(tone(), Duration::from_secs(3));
        decks.start(tone(), Duration::ZERO);
        assert_eq!(decks.active, 0);
        assert!(decks.players[1].empty());
    }
}
