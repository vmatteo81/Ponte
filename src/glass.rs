//! Palette, tipografia e controlli di vetro.

use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Frame, Margin, Painter, Pos2, Rect,
    Response, Sense, Shape, Stroke, StrokeKind, TextEdit, TextStyle, Ui,
};

use crate::liquid::{self, Backdrop, Flat, Surface};

pub mod palette {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::Color32;

    static LIGHT: AtomicBool = AtomicBool::new(false);

    /// Testo bianco sul vetro, scuro sul fondo bianco.
    pub fn is_light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    pub(super) fn set_light(light: bool) {
        LIGHT.store(light, Ordering::Relaxed);
    }

    macro_rules! colors {
        ($($name:ident: $dark:expr, $light:expr;)*) => {
            $(pub fn $name() -> Color32 {
                if is_light() { $light } else { $dark }
            })*
        };
    }

    // nome: sul vetro, sul bianco
    colors! {
        bg: Color32::from_gray(18), Color32::WHITE;
        well: Color32::from_gray(29), Color32::from_rgb(246, 248, 251);
        text: Color32::WHITE, Color32::from_rgb(20, 25, 36);
        muted: Color32::from_gray(235), Color32::from_rgb(78, 87, 104);
        cyan: Color32::from_rgb(116, 231, 248), Color32::from_rgb(0, 103, 143);
        green: Color32::from_rgb(107, 235, 184), Color32::from_rgb(10, 113, 76);
        amber: Color32::from_rgb(255, 215, 132), Color32::from_rgb(143, 80, 0);
        red: Color32::from_rgb(255, 176, 184), Color32::from_rgb(180, 28, 38);
        border: Color32::from_rgba_premultiplied(42, 42, 42, 42), Color32::from_rgb(218, 223, 231);
        accent: Color32::WHITE, Color32::from_rgb(38, 98, 235);
    }
}

use palette as pal;

const CARD_RADIUS: f32 = 18.0;
const CARD_ALPHA: f32 = 0.22;
const CARD_GLAZE: f32 = 0.05;
const PILL_ALPHA: f32 = 0.38;
const CONTROL_RADIUS: f32 = 11.0;

/// Velo per gli stati dei controlli: chiaro sul vetro, scuro sul bianco.
fn veil(alpha: u8) -> Color32 {
    if pal::is_light() {
        Color32::from_black_alpha(alpha)
    } else {
        Color32::from_white_alpha(alpha)
    }
}

/// Cambia fondo della finestra e, se serve, il tema.
pub fn set_backdrop(ctx: &egui::Context, backdrop: Backdrop) {
    backdrop.set(ctx);
    let light = matches!(backdrop, Backdrop::White);
    if light != pal::is_light() {
        pal::set_light(light);
        setup(ctx);
        ctx.request_repaint();
    }
}

pub fn setup(ctx: &egui::Context) {
    let mut v = if pal::is_light() {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = pal::well();
    v.extreme_bg_color = pal::well();
    v.faint_bg_color = veil(14);
    v.text_edit_bg_color = Some(pal::well());
    v.override_text_color = Some(pal::text());
    v.hyperlink_color = pal::cyan();
    v.selection.bg_fill = if pal::is_light() {
        Color32::from_rgb(196, 219, 255)
    } else {
        Color32::from_rgb(48, 77, 82)
    };
    v.selection.stroke = Stroke::new(1.0, pal::cyan());
    for (widget, alpha, border) in [
        (&mut v.widgets.noninteractive, 12, pal::border()),
        (&mut v.widgets.inactive, 20, pal::border()),
        (&mut v.widgets.hovered, 33, veil(82)),
        (&mut v.widgets.active, 25, pal::cyan()),
        (&mut v.widgets.open, 20, pal::border()),
    ] {
        widget.corner_radius = CornerRadius::same(CONTROL_RADIUS as u8);
        widget.bg_fill = veil(alpha);
        widget.weak_bg_fill = widget.bg_fill;
        widget.bg_stroke = Stroke::new(1.0, border);
        widget.fg_stroke = Stroke::new(1.0, pal::muted());
        widget.expansion = 0.0;
    }
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.12;
        s.spacing.item_spacing = vec2(10.0, 10.0);
        s.spacing.button_padding = vec2(14.0, 7.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.scroll.bar_width = 5.0;
        s.spacing.scroll.floating_width = 2.0;
        s.spacing.scroll.floating_allocated_width = 6.0;
        s.spacing.scroll.floating = true;
        s.spacing.scroll.foreground_color = true;
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(15.0));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(15.0));
        s.text_styles
            .insert(TextStyle::Heading, FontId::proportional(22.0));
        s.text_styles
            .insert(TextStyle::Small, FontId::proportional(12.5));
        s.text_styles
            .insert(TextStyle::Monospace, FontId::monospace(14.0));
    });
}

fn shadow(painter: &Painter, pos: Pos2, galley: &Arc<egui::Galley>) {
    if pal::is_light() {
        return;
    }
    for (offset, opacity) in [(vec2(-0.45, 0.5), 102), (vec2(0.55, 1.15), 142)] {
        painter.galley_with_override_text_color(
            pos + offset,
            galley.clone(),
            Color32::from_black_alpha(opacity),
        );
    }
}

pub fn galley(painter: &Painter, pos: Pos2, galley: Arc<egui::Galley>, color: Color32) {
    shadow(painter, pos, &galley);
    painter.galley(pos, galley, color);
}

pub fn text(
    painter: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: impl ToString,
    font: FontId,
    color: Color32,
) {
    let layout = painter.layout_no_wrap(text.to_string(), font, color);
    galley(
        painter,
        anchor.anchor_size(pos, layout.size()).min,
        layout,
        color,
    );
}

pub fn label(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    draw_label(ui, egui::Label::new(text))
}

pub fn draw_label(ui: &mut Ui, label: egui::Label) -> Response {
    let (pos, layout, mut response) = label.layout_in_ui(ui);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), layout.text())
    });
    if ui.is_rect_visible(response.rect) {
        if layout.elided {
            response = response.on_hover_text(layout.job.text.clone());
        }
        let color = ui.visuals().text_color();
        shadow(ui.painter(), pos, &layout);
        let underline = if response.has_focus() || response.highlighted() {
            Stroke::new(1.0, color)
        } else {
            Stroke::NONE
        };
        if ui.style().interaction.selectable_labels {
            egui::text_selection::LabelSelectionState::label_text_selection(
                ui, &response, pos, layout, color, underline,
            );
        } else {
            ui.painter()
                .add(egui::epaint::TextShape::new(pos, layout, color).with_underline(underline));
        }
    }
    response
}

pub fn hyperlink(ui: &mut Ui, title: &str, url: &str) {
    let (pos, layout, response) = egui::Label::new(title)
        .sense(Sense::click())
        .layout_in_ui(ui);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, ui.is_enabled(), title));
    if ui.is_rect_visible(response.rect) {
        let color = if response.has_focus() {
            pal::cyan()
        } else {
            pal::text()
        };
        shadow(ui.painter(), pos, &layout);
        let underline = if response.hovered() || response.has_focus() {
            Stroke::new(1.0, color)
        } else {
            Stroke::NONE
        };
        if ui.style().interaction.selectable_labels {
            egui::text_selection::LabelSelectionState::label_text_selection(
                ui, &response, pos, layout, color, underline,
            );
        } else {
            ui.painter()
                .add(egui::epaint::TextShape::new(pos, layout, color).with_underline(underline));
        }
    }

    let background = response.clicked_with_open_in_background();
    if background || response.clicked() {
        ui.open_url(egui::OpenUrl {
            url: url.to_owned(),
            new_tab: background,
        });
    }
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.style().url_in_tooltip {
        response.on_hover_text(url);
    }
}

pub fn progress(ui: &mut Ui, progress: f32) {
    let fraction = progress.clamp(0.0, 1.0);
    let response = ui.add(egui::ProgressBar::new(fraction));
    if ui.is_rect_visible(response.rect) {
        let painter = ui.painter_at(response.rect);
        text(
            &painter,
            response.rect.left_center() + vec2(ui.spacing().item_spacing.x, 0.0),
            Align2::LEFT_CENTER,
            format!("{}%", (fraction * 100.0) as usize),
            TextStyle::Button.resolve(ui.style()),
            pal::text(),
        );
    }
}

pub fn collapse(ui: &mut Ui, title: &str, size: f32, add: impl FnOnce(&mut Ui)) {
    use egui::collapsing_header::{paint_default_icon, CollapsingState};

    let id = ui.make_persistent_id(title);
    let mut state = CollapsingState::load_with_default_open(ui.ctx(), id, false);
    let layout = ui.painter().layout(
        title.to_owned(),
        FontId::proportional(size),
        pal::muted(),
        (ui.available_width() - ui.spacing().indent).max(1.0),
    );
    let indent = ui.spacing().indent;
    let (rect, response) = ui.allocate_exact_size(
        vec2(
            ui.available_width(),
            layout.size().y.max(ui.spacing().interact_size.y),
        ),
        Sense::click(),
    );
    if response.clicked() {
        state.toggle(ui);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::DisclosureTriangle,
            ui.is_enabled(),
            state.is_open(),
            title,
        )
    });
    let openness = state.openness(ui.ctx());
    if ui.is_rect_visible(rect) {
        let mut icon = response.clone();
        icon.rect = Rect::from_center_size(
            pos2(rect.left() + indent * 0.5, rect.center().y),
            vec2(13.0, 13.0),
        );
        paint_default_icon(ui, openness, &icon);
        if response.has_focus() {
            focus(ui.painter(), rect, 8.0);
        }
        galley(
            ui.painter(),
            pos2(
                rect.left() + indent,
                rect.center().y - layout.size().y * 0.5,
            ),
            layout,
            pal::muted(),
        );
    }
    state.show_body_indented(&response, ui, add);
}

pub fn window(ui: &Ui, rect: Rect, maximized: bool) {
    let surface = Backdrop::get(ui.ctx()).surface(maximized);
    ui.painter().add(liquid::shape(ui.painter(), rect, surface));
}

fn card_surface() -> Surface {
    let mut surface = Surface::new(CARD_RADIUS, CARD_ALPHA);
    surface.glaze = CARD_GLAZE;
    surface.flat = Flat::Card;
    surface
}

/// Superficie opaca per mantenere leggibile il testo sopra il resto della finestra.
pub fn modal_frame() -> Frame {
    Frame::new()
        .inner_margin(Margin::same(20))
        .corner_radius(CARD_RADIUS as u8)
        .fill(pal::well().lerp_to_gamma(pal::cyan(), 0.035))
        .stroke(Stroke::new(
            1.0,
            if pal::is_light() {
                pal::border()
            } else {
                veil(82)
            },
        ))
        .shadow(egui::epaint::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(90),
        })
}

pub fn panel<R>(ui: &mut Ui, tint: Option<Color32>, add: impl FnOnce(&mut Ui) -> R) -> R {
    let painter = ui.painter().clone();
    let background = painter.add(Shape::Noop);
    let content = Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui)
    });
    let mut surface = card_surface();
    if let Some(tint) = tint {
        const TINT_GLAZE: f32 = 0.012;
        surface.tint = Color32::WHITE.lerp_to_gamma(tint, TINT_GLAZE / CARD_GLAZE);
    }
    painter.set(
        background,
        liquid::shape(&painter, content.response.rect, surface),
    );
    content.inner
}

fn hover(ui: &Ui, response: &Response) -> f32 {
    ui.ctx()
        .animate_bool(response.id.with("riflesso"), response.hovered())
}

fn interaction(ui: &Ui, response: &Response, surface: &mut Surface) {
    surface.hover = hover(ui, response);
    surface.pressed = f32::from(response.is_pointer_button_down_on());
}

fn focus(painter: &Painter, rect: Rect, radius: f32) {
    painter.rect_stroke(
        rect,
        radius.round() as u8,
        Stroke::new(1.5, pal::cyan()),
        StrokeKind::Inside,
    );
}

fn interactive_surface(ui: &Ui, response: &Response, mut surface: Surface) {
    if ui.is_rect_visible(response.rect) {
        interaction(ui, response, &mut surface);
        let painter = ui.painter();
        painter.add(liquid::shape(painter, response.rect, surface));
        if response.has_focus() {
            focus(painter, response.rect, surface.radius);
        }
    }
}

pub fn choice(ui: &Ui, response: &Response, selected: bool) {
    let mut surface = card_surface();
    if selected {
        surface.glaze = 0.08;
    }
    surface.shine = if selected { 1.43 } else { 0.83 };
    interactive_surface(ui, response, surface);
    if selected && !response.has_focus() && ui.is_rect_visible(response.rect) {
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            CARD_RADIUS as u8 - 1,
            if pal::is_light() {
                Stroke::new(2.0, pal::accent())
            } else {
                Stroke::new(1.0, Color32::from_white_alpha(98))
            },
            StrokeKind::Inside,
        );
    }
}

pub fn checkmark(p: &Painter, center: Pos2) {
    let stroke = Stroke::new(1.8, pal::text());
    p.line(
        vec![
            center + vec2(-4.3, 0.0),
            center + vec2(-1.3, 3.2),
            center + vec2(4.5, -3.4),
        ],
        stroke,
    );
}

pub fn inset(painter: &Painter, rect: Rect, focused: bool, hover: f32) -> Shape {
    let pixel = 1.0 / painter.ctx().pixels_per_point();
    let radius = CornerRadius::same(CONTROL_RADIUS as u8);
    if pal::is_light() {
        let border = if focused {
            Stroke::new(1.5, pal::accent())
        } else {
            Stroke::new(1.0, Color32::from_black_alpha((42.0 + 34.0 * hover) as u8))
        };
        return Shape::Rect(egui::epaint::RectShape::new(
            rect,
            radius,
            Color32::WHITE,
            border,
            StrokeKind::Inside,
        ));
    }
    Shape::Vec(vec![
        Shape::rect_filled(rect, radius, Color32::from_black_alpha(155)),
        Shape::rect_stroke(
            rect,
            radius,
            Stroke::new(2.0 * pixel, Color32::from_black_alpha(92)),
            StrokeKind::Inside,
        ),
        Shape::rect_stroke(
            rect.shrink(pixel),
            radius,
            if focused {
                Stroke::new(1.5, pal::cyan())
            } else {
                Stroke::new(
                    pixel,
                    Color32::from_white_alpha((37.0 + 34.0 * hover) as u8),
                )
            },
            StrokeKind::Inside,
        ),
    ])
}

pub fn field(ui: &mut Ui, edit: TextEdit<'_>) -> Response {
    let background = ui.painter().add(Shape::Noop);
    let response = ui.add(edit.frame(Frame::NONE.inner_margin(Margin::symmetric(11, 6))));
    if ui.is_rect_visible(response.rect) {
        ui.painter().set(
            background,
            inset(
                ui.painter(),
                response.rect,
                response.has_focus(),
                hover(ui, &response),
            ),
        );
    }
    response
}

pub fn button(ui: &mut Ui, label: &str) -> Response {
    action(ui, label, true, false, false)
}

pub fn small_button(ui: &mut Ui, label: &str) -> Response {
    action(ui, label, true, false, true)
}

pub fn action(ui: &mut Ui, label: &str, enabled: bool, primary: bool, small: bool) -> Response {
    let enabled = enabled && ui.is_enabled();
    let color = match enabled {
        true if primary && pal::is_light() => Color32::WHITE,
        true => pal::text(),
        false => pal::muted(),
    };
    let layout = ui.painter().layout(
        label.into(),
        FontId::proportional(if small { 12.5 } else { 15.0 }),
        color,
        (ui.available_width() - 24.0).max(1.0),
    );
    let padding = if small {
        vec2(10.0, 5.0)
    } else {
        vec2(14.0, 7.0)
    };
    let size = layout.size() + 2.0 * padding;
    let size = if primary {
        vec2(ui.available_width(), size.y.max(44.0))
    } else {
        size
    };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let prominent = primary && enabled;
        let mut surface = Surface::new(rect.height() * 0.5, if prominent { 0.46 } else { 0.47 });
        surface.glaze = if prominent { 0.22 } else { 0.025 };
        surface.shine = if prominent { 1.35 } else { 0.93 };
        if prominent {
            surface.flat = Flat::Primary;
        }
        interactive_surface(ui, &response, surface);
        galley(
            ui.painter(),
            Align2::CENTER_CENTER
                .anchor_size(rect.center(), layout.size())
                .min,
            layout,
            color,
        );
    }
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

pub fn window_button(ui: &mut Ui, label: &str, close: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    let mut surface = Surface::new(16.0, 0.39);
    surface.glaze = 0.045;
    interactive_surface(ui, &response, surface);
    let center = rect.center();
    let stroke = Stroke::new(1.65, pal::text());
    if close {
        ui.painter()
            .line_segment([center + vec2(-4.0, -4.0), center + vec2(4.0, 4.0)], stroke);
        ui.painter()
            .line_segment([center + vec2(-4.0, 4.0), center + vec2(4.0, -4.0)], stroke);
    } else {
        ui.painter()
            .line_segment([center + vec2(-5.0, 2.0), center + vec2(5.0, 2.0)], stroke);
    }
    response
        .on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn toggle(ui: &mut Ui, value: &mut bool, label: impl Into<String>) -> Response {
    let label = label.into();
    let layout = ui.painter().layout(
        label.clone(),
        FontId::proportional(15.0),
        pal::text(),
        (ui.available_width() - 53.0).max(1.0),
    );
    let (rect, mut response) = ui.allocate_exact_size(
        vec2(layout.size().x + 53.0, layout.size().y.max(26.0)),
        Sense::click(),
    );
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *value, &label)
    });
    if ui.is_rect_visible(rect) {
        let t = ui
            .ctx()
            .animate_bool(response.id.with("interruttore"), *value);
        let track =
            Rect::from_center_size(pos2(rect.left() + 21.0, rect.center().y), vec2(42.0, 23.0));
        let p = ui.painter();
        let mut surface = Surface::new(11.5, 0.54);
        surface.bevel = 6.0;
        let off = if pal::is_light() {
            Color32::from_gray(200)
        } else {
            Color32::WHITE
        };
        surface.flat = Flat::Track;
        surface.tint = off.lerp_to_gamma(pal::green(), t);
        surface.glaze = egui::lerp(0.025..=0.28, t);
        interaction(ui, &response, &mut surface);
        p.add(liquid::shape(p, track, surface));
        let knob = Rect::from_center_size(
            pos2(
                egui::lerp(track.left() + 12.0..=track.right() - 12.0, t),
                track.center().y,
            ),
            vec2(18.0 + 20.0 * t * (1.0 - t), 17.0),
        );
        let mut knob_glass = Surface::new(8.5, 0.23);
        knob_glass.flat = Flat::Knob;
        knob_glass.bevel = 6.0;
        knob_glass.glaze = 0.57;
        knob_glass.shine = 1.3;
        p.add(liquid::shape(p, knob, knob_glass));
        if response.has_focus() {
            focus(p, track, 11.5);
        }
        galley(
            p,
            pos2(rect.left() + 53.0, rect.center().y - layout.size().y * 0.5),
            layout,
            pal::text(),
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn pill(painter: &Painter, rect: Rect) {
    let mut surface = Surface::new(rect.height() * 0.5, PILL_ALPHA);
    surface.glaze = 0.035;
    painter.add(liquid::shape(painter, rect, surface));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_glass_contrast_over_white_desktop() {
        fn luminance(srgb: f32) -> f32 {
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        }

        fn contrast(lighter: f32, darker: f32) -> f32 {
            (luminance(lighter) + 0.05) / (luminance(darker) + 0.05)
        }

        // Al centro delle superfici, il blend sRGB applica prima il fumé e poi la velatura.
        let composite = |background: f32, surface: Surface| {
            background * (1.0 - surface.smoke) * (1.0 - surface.glaze)
                + f32::from(surface.tint.r()) / 255.0 * surface.glaze
        };
        let window = Backdrop::Plain.surface(false);
        let white = composite(1.0, window);
        let black = composite(0.0, window);
        for (surface, background) in [
            ("lastra", white),
            ("scheda", composite(white, card_surface())),
        ] {
            for (name, text) in [("TEXT", pal::text()), ("MUTED", pal::muted())] {
                let ratio = contrast(f32::from(text.r()) / 255.0, background);
                assert!(
                    ratio >= 4.5,
                    "{name} su {surface}: {ratio:.2}:1, minimo 4,5:1"
                );
            }
        }
        let ratio = contrast(white, black);
        assert!(
            ratio <= 2.2,
            "testo del desktop attraverso la lastra: {ratio:.2}:1, massimo 2,2:1"
        );

        // Tema chiaro: testi e stati sul bianco, sulle schede e sul primario.
        let rgb = |c: Color32| {
            0.2126 * luminance(f32::from(c.r()) / 255.0)
                + 0.7152 * luminance(f32::from(c.g()) / 255.0)
                + 0.0722 * luminance(f32::from(c.b()) / 255.0)
        };
        pal::set_light(true);
        let texts = [
            pal::text(),
            pal::muted(),
            pal::cyan(),
            pal::green(),
            pal::amber(),
            pal::red(),
            pal::accent(),
        ];
        let backgrounds = [pal::bg(), pal::well()];
        pal::set_light(false);
        for background in backgrounds {
            for text in texts {
                let ratio = (rgb(background) + 0.05) / (rgb(text) + 0.05);
                assert!(ratio >= 4.5, "{text:?} su {background:?}: {ratio:.2}:1");
            }
        }
    }
}
