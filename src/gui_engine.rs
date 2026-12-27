//! How a download is split over connections, and the Turbo and Hyper buttons
//! that choose it. Also their look, which the Update button shares.

use eframe::egui;
use std::time::Duration;

/// Height of the buttons next to the link: Turbo, Hyper and Download.
pub const BUTTON_HEIGHT: f32 = 30.0;

const YELLOW: egui::Color32 = egui::Color32::from_rgb(255, 204, 0);
const VIOLET: egui::Color32 = egui::Color32::from_rgb(168, 85, 247);

/// The light crosses a button once per `PERIOD`, in `SWEEP` seconds.
const PERIOD: f64 = 3.2;
const SWEEP: f64 = 1.1;

/// The engine of the next download. At most one button is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Engine {
    /// One connection
    Single,
    #[default]
    Turbo,
    Hyper,
}

impl Engine {
    pub fn of(advanced: bool, hyper: bool) -> Self {
        match (advanced, hyper) {
            (false, _) => Self::Single,
            (true, false) => Self::Turbo,
            (true, true) => Self::Hyper,
        }
    }

    pub fn is_advanced(self) -> bool {
        self != Self::Single
    }

    /// The badge of a download made with it, and its color.
    pub fn badge(self) -> Option<(&'static str, egui::Color32)> {
        match self {
            Self::Single => None,
            Self::Turbo => Some(("TURBO", egui::Color32::from_rgb(214, 160, 0))),
            Self::Hyper => Some(("HYPER", VIOLET)),
        }
    }
}

/// The Turbo and Hyper buttons. A click turns one on and the other off; a
/// click on the one that is on turns it off.
pub fn buttons(ui: &mut egui::Ui, engine: &mut Engine, idle_text: egui::Color32) {
    let black = egui::Color32::BLACK;
    let all = [
        (
            Engine::Turbo,
            "Turbo",
            YELLOW,
            black,
            "Several connections at once (Settings, Connections)",
        ),
        (
            Engine::Hyper,
            "Hyper",
            VIOLET,
            egui::Color32::WHITE,
            "At least 16 connections, kept busy until the end of the file",
        ),
    ];
    for (i, (this, name, color, on_text, help)) in all.into_iter().enumerate() {
        let on = *engine == this;
        let text = if on { on_text } else { idle_text };
        // The second light follows the first one.
        let delay = i as f64 * 0.35;
        let look = Look {
            size: egui::vec2(72.0, BUTTON_HEIGHT),
            color,
            text,
            on,
            delay,
        };
        if light_button(ui, name, look).on_hover_text(help).clicked() {
            *engine = if on { Engine::Single } else { this };
        }
    }
}

/// Where the light is at `time`: 0 enters on the left, 1 leaves on the right.
/// `Err` is the seconds until it comes back.
fn light_at(time: f64) -> Result<f32, f64> {
    let t = time.rem_euclid(PERIOD);
    if t < SWEEP {
        Ok((t / SWEEP) as f32)
    } else {
        Err(PERIOD - t)
    }
}

/// The small glowing button next to the version.
pub fn update_button(ui: &mut egui::Ui, color: egui::Color32) -> egui::Response {
    let look = Look {
        size: egui::vec2(48.0, 18.0),
        color,
        text: egui::Color32::WHITE,
        on: true,
        delay: 0.0,
    };
    light_button(ui, "Update", look)
}

struct Look {
    size: egui::Vec2,
    color: egui::Color32,
    text: egui::Color32,
    /// Filled and glowing
    on: bool,
    /// Seconds the light waits, so that two buttons do not flash together
    delay: f64,
}

/// A button that a light crosses now and then.
fn light_button(ui: &mut egui::Ui, name: &str, look: Look) -> egui::Response {
    let Look {
        size,
        color,
        text,
        on,
        delay,
    } = look;
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), on, name)
    });
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter();
    let radius = (size.y * 0.27).round();
    if on {
        // The glow around the lit button.
        for (grow, alpha) in [(4.0, 0.10), (2.5, 0.18), (1.0, 0.30)] {
            painter.rect_filled(
                rect.expand(grow),
                radius + grow,
                color.gamma_multiply(alpha),
            );
        }
        painter.rect_filled(rect, radius, color);
    } else {
        // No color of its own: only the light that passes has it.
        let widgets = &ui.visuals().widgets;
        let plain = if response.hovered() {
            widgets.hovered.weak_bg_fill
        } else {
            widgets.inactive.weak_bg_fill
        };
        painter.rect_filled(rect, radius, plain);
    }

    // No light in a window behind others: it would only use the battery.
    let (time, behind) = ui.input(|i| (i.time, i.viewport().focused == Some(false)));
    match light_at(time - delay) {
        _ if behind => {}
        Ok(at) => {
            let light = if on { egui::Color32::WHITE } else { color };
            sweep(painter, rect, at, light, if on { 0.65 } else { 0.55 });
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
        // Nothing moves until then: no need to draw.
        Err(wait) => ui
            .ctx()
            .request_repaint_after(Duration::from_secs_f64(wait.max(0.016))),
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        name,
        egui::FontId::proportional((size.y * 0.55).min(13.0)),
        text,
    );
    response
}

/// A slanted band of light, brightest in its middle and faint near both ends
/// of the button, so it never shows outside the round corners.
fn sweep(painter: &egui::Painter, rect: egui::Rect, at: f32, light: egui::Color32, alpha: f32) {
    let inner = rect.shrink(1.0);
    let half = 16.0;
    let slant = 7.0;
    let x = egui::lerp(inner.left() - half..=inner.right() + half, at);
    let peak = light.gamma_multiply(alpha * (at * std::f32::consts::PI).sin().max(0.0));
    let clear = egui::Color32::TRANSPARENT;
    let mut mesh = egui::Mesh::default();
    for (dx, color) in [(-half, clear), (0.0, peak), (half, clear)] {
        mesh.colored_vertex(egui::pos2(x + dx + slant, inner.top()), color);
        mesh.colored_vertex(egui::pos2(x + dx - slant, inner.bottom()), color);
    }
    for i in [0, 2] {
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i + 1, i + 2, i + 3);
    }
    painter.with_clip_rect(inner).add(egui::Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_light_crosses_and_then_rests() {
        assert_eq!(light_at(0.0), Ok(0.0));
        assert!((light_at(SWEEP / 2.0).unwrap() - 0.5).abs() < 0.01);
        let wait = light_at(PERIOD - 1.0).unwrap_err();
        assert!((wait - 1.0).abs() < 0.01);
        assert!(light_at(-0.1).is_err(), "the delay of the second button");
    }

    #[test]
    fn hyper_needs_parallel_downloads() {
        assert_eq!(Engine::of(false, true), Engine::Single);
        assert_eq!(Engine::of(true, false), Engine::Turbo);
        assert_eq!(Engine::of(true, true), Engine::Hyper);
        assert!(Engine::Hyper.is_advanced() && !Engine::Single.is_advanced());
    }
}
