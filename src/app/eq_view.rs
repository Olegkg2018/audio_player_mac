//! Окно эквалайзера.

use eframe::egui::{self, RichText};

use super::App;
use crate::eq::{EqSettings, BANDS, MAX_GAIN_DB, PRESETS};

/// Настройки эквалайзера, которые сохраняются между запусками.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EqState {
    pub enabled: bool,
    pub gains: [f32; 10],
    pub preamp: f32,
}

impl Default for EqState {
    fn default() -> Self {
        Self {
            enabled: false,
            gains: [0.0; 10],
            preamp: 0.0,
        }
    }
}

impl EqState {
    pub fn apply(&self, settings: &EqSettings) {
        settings.set(self.enabled, &self.gains, self.preamp);
    }

    /// Название пресета, если ползунки стоят ровно как в нём.
    fn preset_name(&self) -> Option<&'static str> {
        PRESETS
            .iter()
            .find(|(_, gains)| gains == &self.gains)
            .map(|(name, _)| *name)
    }

    /// Предусилитель, при котором самая сильная полоса не даёт перегруза.
    fn safe_preamp(&self) -> f32 {
        let max = self.gains.iter().copied().fold(0.0f32, f32::max);
        -max
    }
}

fn band_label(freq: f32) -> String {
    if freq >= 1000.0 {
        format!("{}k", freq / 1000.0)
    } else {
        format!("{freq}")
    }
}

impl App {
    pub(super) fn eq_window(&mut self, ctx: &egui::Context) {
        if !self.show_eq {
            return;
        }
        let mut open = true;
        let before = self.eq.clone();
        egui::Window::new("🎚 Эквалайзер")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.eq.enabled, "Включён");
                    ui.separator();
                    let current = self.eq.preset_name().unwrap_or("Свой");
                    egui::ComboBox::from_id_salt("eq_preset")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (name, gains) in PRESETS {
                                if ui.selectable_label(current == *name, *name).clicked() {
                                    self.eq.gains = *gains;
                                    self.eq.preamp = self.eq.safe_preamp();
                                    self.eq.enabled = true;
                                }
                            }
                        });
                    if ui.button("Сбросить").clicked() {
                        self.eq = EqState {
                            enabled: self.eq.enabled,
                            ..Default::default()
                        };
                    }
                });
                ui.add_space(6.0);
                ui.add_enabled_ui(self.eq.enabled, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().slider_width = 140.0;
                        let range = -MAX_GAIN_DB..=MAX_GAIN_DB;
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Slider::new(&mut self.eq.preamp, range.clone())
                                    .vertical()
                                    .step_by(0.5)
                                    .show_value(false),
                            )
                            .on_hover_text(format!("Предусилитель: {:+.1} дБ", self.eq.preamp));
                            ui.label(RichText::new("Пред.").small());
                        });
                        ui.separator();
                        for (gain, freq) in self.eq.gains.iter_mut().zip(BANDS) {
                            ui.vertical(|ui| {
                                ui.add(
                                    egui::Slider::new(gain, range.clone())
                                        .vertical()
                                        .step_by(0.5)
                                        .show_value(false),
                                )
                                .on_hover_text(format!("{} Гц: {:+.1} дБ", freq, *gain));
                                ui.label(RichText::new(band_label(freq)).small());
                            });
                        }
                    });
                    ui.label(
                        RichText::new("Если звук хрипит, уменьшите предусилитель.")
                            .small()
                            .weak(),
                    );
                });
            });
        self.show_eq = open;
        if self.eq != before {
            self.eq.apply(&self.eq_settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_is_recognised() {
        let mut state = EqState {
            gains: PRESETS[1].1,
            ..Default::default()
        };
        assert_eq!(state.preset_name(), Some(PRESETS[1].0));
        assert_eq!(state.safe_preamp(), -6.0);
        state.gains[0] += 0.5;
        assert_eq!(state.preset_name(), None);
    }

    #[test]
    fn band_labels() {
        assert_eq!(band_label(31.0), "31");
        assert_eq!(band_label(16000.0), "16k");
    }
}
