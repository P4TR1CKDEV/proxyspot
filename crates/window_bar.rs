//! Shared borderless Windows chrome for the dashboard and setup.
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Rect, ResizeDirection, Sense, Stroke,
    ViewportCommand,
};

const INK: Color32 = Color32::from_rgb(206, 220, 239);
const ACCENT: Color32 = Color32::from_rgb(52, 211, 153);
const BG: Color32 = Color32::from_rgb(13, 20, 36);
const HEIGHT: f32 = 44.0;
const BUTTON: f32 = 40.0;

pub fn show(ctx: &egui::Context, title: &str, resizable: bool, tray: bool) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let edge = resizable && !maximized && resize_edge(ctx);
    egui::TopBottomPanel::top("window-bar")
        .exact_height(HEIGHT)
        .frame(egui::Frame::none().fill(BG))
        .show(ctx, |ui| {
            let bar = ui.max_rect();
            let painter = ui.painter();
            painter.hline(
                bar.x_range(),
                bar.bottom() - 0.5,
                Stroke::new(1.0_f32, Color32::from_rgb(38, 52, 79)),
            );
            let center = pos2(bar.left() + 25.0, bar.center().y);
            painter.rect_filled(
                Rect::from_center_size(center, vec2(26., 26.)),
                8.,
                Color32::from_rgb(19, 54, 57),
            );
            for (i, h) in [5., 10., 15.].into_iter().enumerate() {
                painter.rect_filled(
                    Rect::from_min_size(center + vec2(i as f32 * 5. - 6.5, 7.5 - h), vec2(3., h)),
                    1.5,
                    ACCENT,
                );
            }
            painter.text(
                center + vec2(23., 0.),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(14.),
                INK,
            );
            let mut right = bar.right() - 6.;
            for (label, cmd) in [
                ("Close", ViewportCommand::Close),
                (
                    if maximized { "Restore" } else { "Maximize" },
                    ViewportCommand::Maximized(!maximized),
                ),
                ("Minimize", ViewportCommand::Minimized(true)),
                ("Hide to tray", ViewportCommand::Visible(false)),
            ] {
                if (!resizable && matches!(cmd, ViewportCommand::Maximized(_)))
                    || (!tray && matches!(cmd, ViewportCommand::Visible(_)))
                {
                    continue;
                }
                let c = pos2(right - BUTTON / 2., bar.center().y);
                right -= BUTTON;
                let rect = Rect::from_center_size(c, vec2(BUTTON - 4., 32.));
                let response = ui
                    .interact(rect, ui.id().with(label), Sense::click())
                    .on_hover_text(label);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label)
                });
                let hovered = response.hovered() || response.has_focus();
                if hovered {
                    painter.rect_filled(
                        rect,
                        7.,
                        if label == "Close" {
                            Color32::from_rgb(207, 53, 78)
                        } else {
                            Color32::from_rgb(40, 56, 82)
                        },
                    );
                }
                let stroke = Stroke::new(1.45_f32, if hovered { Color32::WHITE } else { INK });
                let line = |x1, y1, x2, y2| {
                    painter.line_segment([c + vec2(x1, y1), c + vec2(x2, y2)], stroke)
                };
                match cmd {
                    ViewportCommand::Close => {
                        line(-5., -5., 5., 5.);
                        line(5., -5., -5., 5.);
                    }
                    ViewportCommand::Minimized(_) => {
                        line(-5.5, 1., 5.5, 1.);
                    }
                    ViewportCommand::Maximized(true) => {
                        painter.rect_stroke(Rect::from_center_size(c, vec2(11., 11.)), 1.5, stroke);
                    }
                    ViewportCommand::Maximized(false) => {
                        line(-3., -4., -3., -6.);
                        line(-3., -6., 6., -6.);
                        line(6., -6., 6., 3.);
                        line(6., 3., 4., 3.);
                        painter.rect_stroke(
                            Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(9., 9.)),
                            1.,
                            stroke,
                        );
                    }
                    _ => {
                        line(0., -6., 0., 2.);
                        line(-4., -2., 0., 2.);
                        line(4., -2., 0., 2.);
                        line(-6., 6., 6., 6.);
                    }
                }
                if !edge && response.clicked() {
                    ctx.send_viewport_cmd(cmd);
                }
            }
            let drag = ui.interact(
                Rect::from_min_max(bar.min, pos2(right, bar.bottom())),
                ui.id().with("drag"),
                Sense::click_and_drag(),
            );
            if resizable && drag.double_clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            } else if !edge && drag.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }
        });
}

fn resize_edge(ctx: &egui::Context) -> bool {
    use ResizeDirection::*;
    let Some(p) = ctx.pointer_hover_pos() else {
        return false;
    };
    let r = ctx.screen_rect();
    let (direction, cursor) = match (
        p.x < r.left() + 5.,
        p.x > r.right() - 5.,
        p.y < r.top() + 5.,
        p.y > r.bottom() - 5.,
    ) {
        (true, _, true, _) => (NorthWest, CursorIcon::ResizeNwSe),
        (true, _, _, true) => (SouthWest, CursorIcon::ResizeNeSw),
        (_, true, true, _) => (NorthEast, CursorIcon::ResizeNeSw),
        (_, true, _, true) => (SouthEast, CursorIcon::ResizeNwSe),
        (true, _, _, _) => (West, CursorIcon::ResizeHorizontal),
        (_, true, _, _) => (East, CursorIcon::ResizeHorizontal),
        (_, _, true, _) => (North, CursorIcon::ResizeVertical),
        (_, _, _, true) => (South, CursorIcon::ResizeVertical),
        _ => return false,
    };
    ctx.set_cursor_icon(cursor);
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput, ViewportId};
    fn click(x: f32, maximized: bool) -> Vec<ViewportCommand> {
        let ctx = egui::Context::default();
        let pos = pos2(x, 22.);
        let mut commands = Vec::new();
        for pressed in [None, Some(true), Some(false)] {
            let mut input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(900., 620.))),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&ViewportId::ROOT)
                .unwrap()
                .maximized = Some(maximized);
            input.events.push(Event::PointerMoved(pos));
            if let Some(pressed) = pressed {
                input.events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
            }
            let mut output = ctx.run(input, |ctx| {
                show(ctx, "ProxySpot", true, true);
                assert!(ctx.available_rect().top() >= HEIGHT);
            });
            commands.append(
                &mut output
                    .viewport_output
                    .get_mut(&ViewportId::ROOT)
                    .unwrap()
                    .commands,
            );
        }
        commands
    }
    #[test]
    fn caption_controls_send_native_commands() {
        assert!(click(874., false)
            .iter()
            .any(|c| matches!(c, ViewportCommand::Close)));
        assert!(click(834., false)
            .iter()
            .any(|c| matches!(c, ViewportCommand::Maximized(true))));
        assert!(click(834., true)
            .iter()
            .any(|c| matches!(c, ViewportCommand::Maximized(false))));
        assert!(click(794., false)
            .iter()
            .any(|c| matches!(c, ViewportCommand::Minimized(true))));
        assert!(click(754., false)
            .iter()
            .any(|c| matches!(c, ViewportCommand::Visible(false))));
    }
}
