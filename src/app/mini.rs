//! Мини-плеер: маленькое окно поверх остальных с обложкой и кнопками.

use std::time::Duration;

use eframe::egui::{self, Align, Layout, RichText, Vec2, ViewportCommand, WindowLevel};

use super::{fmt_time, App, PlayState};

const MINI_SIZE: Vec2 = Vec2::new(440.0, 112.0);
const MINI_MIN_SIZE: Vec2 = Vec2::new(340.0, 104.0);
const FULL_MIN_SIZE: Vec2 = Vec2::new(640.0, 420.0);
const FULL_DEFAULT_SIZE: Vec2 = Vec2::new(960.0, 640.0);

#[derive(Default)]
pub struct MiniState {
    pub active: bool,
    /// Размер большого окна, чтобы вернуть его при выходе из мини-режима.
    restore_size: Option<Vec2>,
}

impl App {
    pub(super) fn enter_mini(&mut self, ctx: &egui::Context) {
        if self.mini.active {
            return;
        }
        self.mini.restore_size = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size()));
        self.mini.active = true;
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(MINI_MIN_SIZE));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(MINI_SIZE));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
    }

    pub(super) fn exit_mini(&mut self, ctx: &egui::Context) {
        if !self.mini.active {
            return;
        }
        self.mini.active = false;
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(FULL_MIN_SIZE));
        let size = self
            .mini
            .restore_size
            .take()
            .unwrap_or(FULL_DEFAULT_SIZE)
            .max(FULL_MIN_SIZE);
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
    }

    pub(super) fn mini_ui(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default_margins().show(ui, |ui| {
            ui.horizontal(|ui| {
                let side = (ui.available_height()).clamp(56.0, 96.0);
                match self.cover.as_ref().or(self.artist_image.as_ref()) {
                    Some(p) => {
                        ui.add(
                            egui::Image::from_bytes(p.uri.clone(), p.bytes.clone())
                                .fit_to_exact_size(Vec2::splat(side))
                                .corner_radius(6.0),
                        );
                    }
                    None => {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::splat(side), egui::Sense::hover());
                        ui.painter()
                            .rect_filled(rect, 6.0, ui.visuals().faint_bg_color);
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "♪",
                            egui::FontId::proportional(side / 2.5),
                            ui.visuals().weak_text_color(),
                        );
                    }
                }

                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let title = self.info.title.as_deref().unwrap_or("Ничего не играет");
                        ui.add(egui::Label::new(RichText::new(title).strong()).truncate());
                        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                            if ui.small_button("⤢").on_hover_text("Обычное окно").clicked()
                            {
                                self.exit_mini(ui.ctx());
                            }
                        });
                    });
                    if let Some(artist) = &self.info.artist {
                        ui.add(egui::Label::new(RichText::new(artist).weak()).truncate());
                    }

                    ui.horizontal(|ui| {
                        if ui.button("⏮").clicked() {
                            self.previous();
                        }
                        let icon = if self.state == PlayState::Playing {
                            "⏸"
                        } else {
                            "▶"
                        };
                        if ui.button(icon).clicked() {
                            self.toggle();
                        }
                        if ui.button("⏭").clicked() {
                            self.next();
                        }
                        let pos = self.decks.position();
                        match (self.duration, self.live) {
                            (Some(total), false) => {
                                let fraction = (pos.as_secs_f32() / total.as_secs_f32().max(0.1))
                                    .clamp(0.0, 1.0);
                                ui.add(
                                    egui::ProgressBar::new(fraction)
                                        .desired_height(4.0)
                                        .desired_width(ui.available_width() - 48.0),
                                );
                                ui.monospace(fmt_time(pos));
                            }
                            (_, true) => {
                                ui.label(format!("● {}", fmt_time(pos)));
                            }
                            _ => {
                                if self.state == PlayState::Loading {
                                    ui.spinner();
                                }
                            }
                        }
                    });
                });
            });
        });
        if self.state == PlayState::Playing {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }
}
