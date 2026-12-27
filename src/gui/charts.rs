//! Компактные интерактивные диаграммы VOID_CLEANER на `egui::Painter`.
//!
//! Панель раскрывается ease-out за 0.25 с, столбцы/сектора/шкалы растут от
//! нуля. Все элементы поддерживают наведение с точными цифрами и возвращают
//! индекс нажатого элемента, чтобы раздел выполнил действие в основном списке.

use super::*;
use egui::Pos2;

const CHART_ANIMATION_SECONDS: f64 = 0.25;
const CHART_PANEL_FILL: Color32 = Color32::from_rgb(16, 16, 20);
const CHART_CARD_FILL: Color32 = Color32::from_rgb(20, 20, 25);
const CHART_TRACK: Color32 = Color32::from_rgb(28, 28, 35);
const CHART_GRID: Color32 = Color32::from_rgb(48, 48, 58);
const CHART_BAR: Color32 = Color32::from_rgb(118, 28, 37);
const TOOLTIP_FILL: Color32 = Color32::from_rgb(20, 14, 18);

/// Состояние раскрытия панели для одного раздела.
#[derive(Debug, Clone)]
pub struct ChartsState {
    open: bool,
    from: f32,
    started_at: f64,
}

impl Default for ChartsState {
    fn default() -> Self {
        Self {
            open: false,
            from: 0.0,
            started_at: f64::NEG_INFINITY,
        }
    }
}

impl ChartsState {
    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toggle(&mut self, now: f64, animate: bool) {
        self.from = self.factor(now, animate);
        self.open = !self.open;
        self.started_at = now;
    }

    /// 0 — панель полностью скрыта, 1 — полностью раскрыта.
    pub fn factor(&self, now: f64, animate: bool) -> f32 {
        let target = if self.open { 1.0 } else { 0.0 };
        if !animate {
            return target;
        }
        let elapsed = (now - self.started_at).max(0.0);
        let t = (elapsed / CHART_ANIMATION_SECONDS).clamp(0.0, 1.0) as f32;
        let eased = 1.0 - (1.0 - t).powi(3);
        (self.from + (target - self.from) * eased).clamp(0.0, 1.0)
    }

    pub fn is_animating(&self, now: f64, animate: bool) -> bool {
        if !animate {
            return false;
        }
        let target = if self.open { 1.0 } else { 0.0 };
        (self.from - target).abs() > 0.001 && now - self.started_at < CHART_ANIMATION_SECONDS
    }
}

/// Компактная кнопка «📊 ДИАГРАММЫ» с индикатором открытого состояния.
pub fn toggle_button(
    ui: &mut Ui,
    state: &mut ChartsState,
    now: f64,
    animate: bool,
) -> egui::Response {
    toggle_button_enabled(ui, state, now, animate, true)
}

/// Кнопка «📊 ДИАГРАММЫ» с приглушённым неактивным состоянием, когда
/// результатов для диаграмм ещё нет.
pub fn toggle_button_enabled(
    ui: &mut Ui,
    state: &mut ChartsState,
    now: f64,
    animate: bool,
    enabled: bool,
) -> egui::Response {
    let label = "📊 ДИАГРАММЫ";
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(10.5), TEXT)
        .size()
        .x;
    let width = (text_width + 52.0).max(134.0);
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, 28.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let open = state.open && enabled;
    let hovered = enabled && response.hovered();
    let fill = if open {
        Color32::from_rgb(55, 17, 23)
    } else if hovered {
        Color32::from_rgb(40, 22, 27)
    } else {
        Color32::from_rgb(21, 21, 26)
    };
    let stroke = if open {
        ACCENT_BRIGHT
    } else if hovered {
        Color32::from_rgb(184, 47, 55)
    } else {
        BORDER
    };
    let text_color = if !enabled {
        Color32::from_rgb(78, 78, 88)
    } else if open || hovered {
        WHITE
    } else {
        TEXT
    };
    {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(2), fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, stroke),
            egui::StrokeKind::Inside,
        );
        if open {
            painter.rect_filled(
                Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
        }
        painter.text(
            pos2(rect.left() + 12.0, rect.center().y - 0.5),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(10.5),
            text_color,
        );
        painter.text(
            pos2(rect.right() - 15.0, rect.center().y - 0.5),
            Align2::CENTER_CENTER,
            if open { "▴" } else { "▾" },
            FontId::proportional(12.0),
            if !enabled {
                Color32::from_rgb(62, 62, 72)
            } else if open {
                ACCENT_BRIGHT
            } else {
                MUTED
            },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if enabled && response.clicked() {
        state.toggle(now, animate);
        ui.ctx().request_repaint();
    }
    response.on_hover_text(if !enabled {
        "Диаграммы появятся после получения результатов"
    } else if state.open {
        "Скрыть интерактивные диаграммы"
    } else {
        "Показать интерактивные диаграммы"
    })
}

/// Рисует раскрывающуюся сверху вниз панель. Высота анимируется кривой
/// ease-out, содержимое получает тот же коэффициент роста.
pub fn panel<R>(
    ui: &mut Ui,
    state: &ChartsState,
    now: f64,
    animate: bool,
    full_height: f32,
    add_contents: impl FnOnce(&mut Ui, f32) -> R,
) -> Option<R> {
    let factor = state.factor(now, animate);
    if factor <= 0.002 || ui.available_width() < 120.0 {
        return None;
    }
    if state.is_animating(now, animate) {
        ui.ctx().request_repaint();
    }
    let width = ui.available_width();
    let height = (full_height * factor).max(1.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(3), CHART_PANEL_FILL);
        painter.rect_stroke(
            rect,
            CornerRadius::same(3),
            Stroke::new(1.0_f32, Color32::from_rgb(54, 28, 34)),
            egui::StrokeKind::Inside,
        );
        painter.line_segment(
            [rect.left_top(), rect.right_top()],
            Stroke::new(1.0_f32, ACCENT_BRIGHT),
        );
    }
    let pad_y = (10.0 * factor).min(height * 0.2);
    let inner = rect.shrink2(vec2(12.0, pad_y));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::LEFT)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing = vec2(8.0, 5.0);
    Some(add_contents(&mut child, factor))
}

/// Карточка внутри панели диаграмм.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(CHART_CARD_FILL)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, add_contents)
        .inner
}

pub fn caption(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(8.8).color(MUTED).strong());
}

pub fn empty_message(ui: &mut Ui, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(16.0);
        ui.label(RichText::new(text).size(10.5).color(MUTED));
        ui.add_space(16.0);
    });
}

/// Один столбец диаграммы. `value` задаёт высоту, `value_text` и `details`
/// попадают во всплывающую карточку с точными цифрами.
#[derive(Debug, Clone)]
pub struct BarDatum {
    pub label: String,
    pub value: f64,
    pub value_text: String,
    pub details: Vec<String>,
    pub active: bool,
}

#[cfg(test)]
pub fn top_indices(values: &[f64], limit: usize) -> Vec<usize> {
    let mut indices: Vec<usize> = values
        .iter()
        .enumerate()
        .filter(|(_, value)| value.is_finite() && **value > 0.0)
        .map(|(index, _)| index)
        .collect();
    indices.sort_by(|left, right| {
        values[*right]
            .total_cmp(&values[*left])
            .then_with(|| left.cmp(right))
    });
    indices.truncate(limit);
    indices
}

pub fn share_percent(value: f64, total: f64) -> f64 {
    if total > 0.0 && value.is_finite() && total.is_finite() {
        value / total * 100.0
    } else {
        0.0
    }
}

fn shorten_chars(text: &str, max_chars: usize) -> String {
    if max_chars < 2 {
        return text.chars().take(max_chars.max(1)).collect();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

fn tooltip_body(ui: &mut Ui, title: &str, value_text: &str, details: &[String]) {
    Frame::new()
        .fill(TOOLTIP_FILL)
        .stroke(Stroke::new(1.0_f32, ACCENT_BRIGHT))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_max_width(330.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            ui.label(RichText::new(title).size(11.0).color(WHITE).strong());
            if !value_text.is_empty() {
                ui.label(
                    RichText::new(value_text)
                        .size(15.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
            }
            for line in details {
                ui.label(RichText::new(line).size(9.8).color(TEXT));
            }
        });
}

/// Интерактивная столбчатая диаграмма. Возвращает индекс кликнутого столбца.
pub fn bars(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    data: &[BarDatum],
    height: f32,
    grow: f32,
) -> Option<usize> {
    if data.is_empty() {
        ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
            empty_message(ui, "Нет данных для диаграммы");
        });
        return None;
    }
    let mut clicked = None;
    ui.push_id(id_salt, |ui| {
        let width = ui.available_width().max(80.0);
        let (rect, response) =
            ui.allocate_exact_size(vec2(width, height.max(72.0)), Sense::click());
        let painter = ui.painter().clone();
        painter.rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(15, 15, 19));
        let plot = Rect::from_min_max(
            pos2(rect.left() + 3.0, rect.top() + 15.0),
            pos2(rect.right() - 3.0, rect.bottom() - 23.0),
        );
        for line_index in 0..=2 {
            let y = plot.top() + plot.height() * line_index as f32 / 2.0;
            painter.line_segment(
                [pos2(plot.left(), y), pos2(plot.right(), y)],
                Stroke::new(1.0_f32, CHART_GRID.gamma_multiply(0.55)),
            );
        }
        let slot_width = plot.width() / data.len() as f32;
        let pointer = ui.ctx().pointer_hover_pos();
        let hovered = pointer.and_then(|position| {
            if !rect.contains(position)
                || position.x < plot.left()
                || position.x > plot.right()
                || position.y < plot.top()
            {
                return None;
            }
            let index = ((position.x - plot.left()) / slot_width).floor() as usize;
            (index < data.len()).then_some(index)
        });
        let max_value = data
            .iter()
            .map(|datum| datum.value)
            .filter(|value| value.is_finite())
            .fold(0.0_f64, f64::max);
        let denominator = if max_value > 0.0 { max_value } else { 1.0 };
        let grow = grow.clamp(0.0, 1.0);
        for (index, datum) in data.iter().enumerate() {
            let center_x = plot.left() + slot_width * (index as f32 + 0.5);
            let bar_width = (slot_width * 0.58).clamp(5.0_f32, 58.0_f32);
            let fraction = (datum.value.max(0.0) / denominator).clamp(0.0, 1.0) as f32;
            let bar_height =
                (plot.height() * fraction * grow).max(if datum.value > 0.0 { 2.0 } else { 1.5 });
            let top = plot.bottom() - bar_height;
            let bar_rect = Rect::from_min_max(
                pos2(center_x - bar_width / 2.0, top),
                pos2(center_x + bar_width / 2.0, plot.bottom()),
            );
            let is_hovered = hovered == Some(index);
            if is_hovered {
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(plot.left() + slot_width * index as f32, plot.top()),
                        pos2(plot.left() + slot_width * (index + 1) as f32, plot.bottom()),
                    ),
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(229, 9, 20, 18),
                );
            }
            let bar_color = if is_hovered {
                ACCENT_BRIGHT
            } else if datum.active {
                Color32::from_rgb(205, 25, 35)
            } else {
                CHART_BAR
            };
            painter.rect_filled(bar_rect, CornerRadius::same(1), bar_color);
            painter.line_segment(
                [
                    pos2(bar_rect.left(), bar_rect.top()),
                    pos2(bar_rect.right(), bar_rect.top()),
                ],
                Stroke::new(
                    1.5_f32,
                    if is_hovered || datum.active {
                        Color32::from_rgb(255, 128, 134)
                    } else {
                        Color32::from_rgb(202, 52, 62)
                    },
                ),
            );
            if datum.active || is_hovered {
                painter.rect_stroke(
                    bar_rect,
                    CornerRadius::same(1),
                    Stroke::new(1.0_f32, if is_hovered { WHITE } else { ACCENT_BRIGHT }),
                    egui::StrokeKind::Inside,
                );
            }
            if grow > 0.55 && datum.value > 0.0 && top > plot.top() + 8.0 {
                painter.text(
                    pos2(center_x, top - 5.0),
                    Align2::CENTER_BOTTOM,
                    &datum.value_text,
                    FontId::proportional(8.3),
                    if datum.active || is_hovered {
                        WHITE
                    } else {
                        MUTED
                    },
                );
            }
            let max_chars = ((slot_width - 3.0) / 6.0).floor().max(2.0) as usize;
            painter.text(
                pos2(center_x, rect.bottom() - 7.0),
                Align2::CENTER_CENTER,
                shorten_chars(&datum.label, max_chars),
                FontId::proportional(8.7),
                if datum.active || is_hovered {
                    WHITE
                } else {
                    TEXT
                },
            );
        }
        if hovered.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let response = response.on_hover_ui_at_pointer(|ui| {
            if let Some(index) = hovered {
                let datum = &data[index];
                tooltip_body(ui, &datum.label, &datum.value_text, &datum.details);
            }
        });
        if response.clicked() {
            clicked = hovered;
        }
    });
    clicked
}

/// Часть кольцевой диаграммы.
#[derive(Debug, Clone)]
pub struct DonutPart {
    pub label: String,
    pub value: f64,
    pub value_text: String,
    pub details: Vec<String>,
}

fn paint_arc(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    start: f32,
    sweep: f32,
    thickness: f32,
    color: Color32,
) {
    if sweep <= 0.0001 {
        return;
    }
    let segments = ((sweep / std::f32::consts::TAU) * 96.0).ceil().max(1.0) as usize;
    let stroke = Stroke::new(thickness, color);
    let mut previous = pos2(
        center.x + radius * start.cos(),
        center.y + radius * start.sin(),
    );
    for segment in 1..=segments {
        let angle = start + sweep * segment as f32 / segments as f32;
        let next = pos2(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        );
        painter.line_segment([previous, next], stroke);
        previous = next;
    }
}

/// Кликабельная кольцевая диаграмма «Оригиналы / Дубликаты». Возвращает
/// `Some(false)` для первой части и `Some(true)` для второй.
pub fn donut(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    first: &DonutPart,
    second: &DonutPart,
    side: f32,
    grow: f32,
) -> Option<bool> {
    let mut clicked = None;
    ui.push_id(id_salt, |ui| {
        let side = side.max(88.0);
        let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
        let painter = ui.painter().clone();
        let center = rect.center();
        let outer = side * 0.43;
        let thickness = (side * 0.145).max(9.0);
        let radius = outer - thickness * 0.5;
        painter.circle_filled(center, outer, CHART_TRACK);
        let total = (first.value.max(0.0) + second.value.max(0.0)).max(f64::MIN_POSITIVE);
        let first_ratio = (first.value.max(0.0) / total) as f32;
        let sweep = std::f32::consts::TAU * grow.clamp(0.0, 1.0);
        let first_sweep = sweep * first_ratio;
        let second_sweep = sweep - first_sweep;
        let pointer = ui.ctx().pointer_hover_pos();
        let hovered = pointer.and_then(|position| {
            if !rect.contains(position) {
                return None;
            }
            let delta = position - center;
            let distance = delta.length();
            if distance < radius - thickness * 0.5 - 4.0
                || distance > radius + thickness * 0.5 + 4.0
            {
                return None;
            }
            let relative = (delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2)
                .rem_euclid(std::f32::consts::TAU);
            Some(relative > first_ratio * std::f32::consts::TAU)
        });
        let start = -std::f32::consts::FRAC_PI_2;
        let gap = if grow > 0.2 { 0.025 } else { 0.0 };
        let hover_first = hovered == Some(false);
        let hover_second = hovered == Some(true);
        let first_color = if hover_first {
            WHITE
        } else {
            Color32::from_rgb(122, 122, 138)
        };
        let second_color = if hover_second {
            Color32::from_rgb(255, 62, 72)
        } else {
            ACCENT_BRIGHT
        };
        let first_thickness = thickness + if hover_first { 3.0 } else { 0.0 };
        let second_thickness = thickness + if hover_second { 3.0 } else { 0.0 };
        paint_arc(
            &painter,
            center,
            radius,
            start + gap * 0.5,
            (first_sweep - gap).max(0.0),
            first_thickness,
            first_color,
        );
        paint_arc(
            &painter,
            center,
            radius,
            start + first_sweep + gap * 0.5,
            (second_sweep - gap).max(0.0),
            second_thickness,
            second_color,
        );
        let value_width = ui
            .painter()
            .layout_no_wrap(first.value_text.clone(), FontId::proportional(15.0), WHITE)
            .size()
            .x;
        let value_font = if value_width > side * 0.46 {
            11.5_f32
        } else {
            15.0_f32
        };
        painter.text(
            pos2(center.x, center.y - 17.0),
            Align2::CENTER_CENTER,
            "ОСТАЁТСЯ",
            FontId::proportional(7.3),
            MUTED,
        );
        painter.text(
            pos2(center.x, center.y),
            Align2::CENTER_CENTER,
            &first.value_text,
            FontId::proportional(value_font),
            WHITE,
        );
        let below = format!("освободить {}", second.value_text);
        let below_width = ui
            .painter()
            .layout_no_wrap(below.clone(), FontId::proportional(7.2), ACCENT_BRIGHT)
            .size()
            .x;
        painter.text(
            pos2(center.x, center.y + 17.0),
            Align2::CENTER_CENTER,
            below,
            FontId::proportional(if below_width > side * 0.5 { 6.0 } else { 7.2 }),
            ACCENT_BRIGHT,
        );
        if hovered.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let response = response.on_hover_ui_at_pointer(|ui| {
            let part = if hovered == Some(true) { second } else { first };
            tooltip_body(ui, &part.label, &part.value_text, &part.details);
        });
        if response.clicked() {
            clicked = hovered;
        }
    });
    clicked
}

/// Строка легенды с цветным маркером.
pub fn legend(ui: &mut Ui, color: Color32, label: &str, value_text: &str) {
    ui.horizontal(|ui| {
        let (marker, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
        ui.painter()
            .rect_filled(marker, CornerRadius::same(1), color);
        ui.label(RichText::new(label).size(8.9).color(MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(value_text).size(9.2).color(TEXT).strong());
        });
    });
}

/// Сегмент линейной шкалы (например, состояния диска).
#[derive(Debug, Clone)]
pub struct GaugeSegment {
    pub label: String,
    pub value: f64,
    pub value_text: String,
    pub details: Vec<String>,
    pub color: Color32,
}

/// Интерактивная горизонтальная шкала. Возвращает индекс сегмента под
/// курсором, по которому был выполнен клик.
pub fn gauge(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    segments: &[GaugeSegment],
    height: f32,
    grow: f32,
) -> Option<usize> {
    let mut clicked = None;
    ui.push_id(id_salt, |ui| {
        let width = ui.available_width().max(80.0);
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
        let painter = ui.painter().clone();
        painter.rect_filled(rect, CornerRadius::same(2), CHART_TRACK);
        let total = segments
            .iter()
            .map(|segment| segment.value.max(0.0))
            .sum::<f64>();
        let pointer = ui.ctx().pointer_hover_pos();
        let hovered = pointer.and_then(|position| {
            if !rect.contains(position) || total <= 0.0 {
                return None;
            }
            let fraction = ((position.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let target = f64::from(fraction) * total;
            let mut accumulated = 0.0_f64;
            for (index, segment) in segments.iter().enumerate() {
                accumulated += segment.value.max(0.0);
                if target <= accumulated {
                    return Some(index);
                }
            }
            Some(segments.len().saturating_sub(1))
        });
        if total > 0.0 {
            let grow = grow.clamp(0.0, 1.0);
            let mut x = rect.left() + 1.0;
            let usable_width = (rect.width() - 2.0).max(1.0);
            for (index, segment) in segments.iter().enumerate() {
                let fraction = segment.value.max(0.0) / total;
                let segment_width = usable_width * fraction as f32 * grow;
                if segment_width <= 0.2 {
                    continue;
                }
                let segment_rect = Rect::from_min_max(
                    pos2(x, rect.top() + 1.0),
                    pos2((x + segment_width - 2.0).max(x + 1.0), rect.bottom() - 1.0),
                );
                let hovered_here = hovered == Some(index);
                let color = if hovered_here {
                    blend_color(segment.color, WHITE, 0.28)
                } else {
                    segment.color
                };
                painter.rect_filled(segment_rect, CornerRadius::same(2), color);
                if hovered_here {
                    painter.rect_stroke(
                        segment_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, WHITE),
                        egui::StrokeKind::Inside,
                    );
                }
                x += segment_width;
            }
        }
        let response = response.on_hover_ui_at_pointer(|ui| {
            if let Some(index) = hovered {
                let segment = &segments[index];
                tooltip_body(ui, &segment.label, &segment.value_text, &segment.details);
            }
        });
        if response.clicked() {
            clicked = hovered;
        }
    });
    clicked
}

/// Возрастная корзина для графика «Анализ места».
pub fn age_bucket(days: u64) -> usize {
    if days < 30 {
        0
    } else if days < 365 {
        1
    } else {
        2
    }
}

pub const AGE_BUCKET_LABELS: [&str; 3] = ["< 30 дней", "1–12 мес.", "> 1 года"];

/// Данные диаграмм раздела «Дубликаты» (общие для видео, фото, музыки и
/// документов).
#[derive(Debug, Clone, Default)]
pub struct DuplicateChartData {
    pub total_bytes: u64,
    pub originals_bytes: u64,
    pub reclaimable_bytes: u64,
    pub original_files: usize,
    pub duplicate_files: usize,
    pub top_groups: Vec<DuplicateGroupBar>,
    pub extensions: Vec<ExtensionStat>,
}

#[derive(Debug, Clone)]
pub struct DuplicateGroupBar {
    pub original_index: usize,
    pub number: usize,
    pub total_bytes: u64,
    pub reclaim_bytes: u64,
    pub files: usize,
}

#[derive(Debug, Clone)]
pub struct ExtensionStat {
    pub extension: String,
    pub bytes: u64,
    pub files: usize,
}

pub fn extension_totals<'a>(files: impl Iterator<Item = (&'a str, u64)>) -> Vec<ExtensionStat> {
    let mut map: std::collections::BTreeMap<String, (u64, usize)> =
        std::collections::BTreeMap::new();
    for (extension, bytes) in files {
        let key = if extension.trim().is_empty() {
            "БЕЗ РАСШ.".to_string()
        } else {
            extension
                .trim()
                .trim_start_matches('.')
                .to_ascii_uppercase()
        };
        let entry = map.entry(key).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(bytes);
        entry.1 = entry.1.saturating_add(1);
    }
    let mut stats: Vec<ExtensionStat> = map
        .into_iter()
        .map(|(extension, (bytes, files))| ExtensionStat {
            extension,
            bytes,
            files,
        })
        .collect();
    stats.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.extension.cmp(&right.extension))
    });
    stats.truncate(6);
    stats
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateChartAction {
    SelectHeaviestGroup,
    ClearFilters,
    ToggleGroup(usize),
    ToggleExtension(String),
}

/// Рисует общую панель «Дубликаты»: donut, топ-6 групп, расширения.
/// Высота подобрана под три компактных блока и анимируется целиком.
pub fn duplicate_panel(
    ui: &mut Ui,
    state: &ChartsState,
    now: f64,
    animate: bool,
    data: &DuplicateChartData,
    selected_group: Option<usize>,
    selected_extension: Option<&str>,
) -> Option<DuplicateChartAction> {
    let mut action = None;
    let shown = panel(ui, state, now, animate, 316.0, |ui, grow| {
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            caption(ui, "ДУБЛИКАТЫ // СТРУКТУРА ОБЪЁМА И ГРУППЫ");
            let total_width = ui.available_width();
            let left_width = (total_width * 0.30).clamp(154.0, 204.0);
            let right_width = (total_width - left_width - 8.0).max(120.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
                ui.allocate_ui_with_layout(
                    vec2(left_width, 146.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(left_width);
                        let first = DonutPart {
                            label: "ОРИГИНАЛЫ (ОСТАЁТСЯ)".into(),
                            value: data.originals_bytes as f64,
                            value_text: format_size(data.originals_bytes),
                            details: vec![
                                format!("Файлов: {}", data.original_files),
                                format!(
                                    "Доля: {:.1}%",
                                    share_percent(
                                        data.originals_bytes as f64,
                                        data.total_bytes as f64
                                    )
                                ),
                                "Клик — сбросить фильтры списка".into(),
                            ],
                        };
                        let second = DonutPart {
                            label: "ДУБЛИКАТЫ (МОЖНО ОСВОБОДИТЬ)".into(),
                            value: data.reclaimable_bytes as f64,
                            value_text: format_size(data.reclaimable_bytes),
                            details: vec![
                                format!("Файлов: {}", data.duplicate_files),
                                format!(
                                    "Доля: {:.1}%",
                                    share_percent(
                                        data.reclaimable_bytes as f64,
                                        data.total_bytes as f64
                                    )
                                ),
                                "Клик — выделить самую тяжёлую группу".into(),
                            ],
                        };
                        let donut_side = left_width.clamp(88.0, 112.0);
                        ui.horizontal(|ui| {
                            let click =
                                donut(ui, "duplicate_donut", &first, &second, donut_side, grow);
                            if let Some(second_clicked) = click {
                                action = Some(if second_clicked {
                                    DuplicateChartAction::SelectHeaviestGroup
                                } else {
                                    DuplicateChartAction::ClearFilters
                                });
                            }
                        });
                        legend(
                            ui,
                            Color32::from_rgb(122, 122, 138),
                            "Оригиналы",
                            &format_size(data.originals_bytes),
                        );
                        legend(
                            ui,
                            ACCENT_BRIGHT,
                            "Дубликаты",
                            &format_size(data.reclaimable_bytes),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(right_width, 146.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(right_width);
                        caption(ui, "ТОП-6 САМЫХ ТЯЖЁЛЫХ ГРУПП // КЛИК — К ГРУППЕ В СПИСКЕ");
                        let bars_data: Vec<BarDatum> = data
                            .top_groups
                            .iter()
                            .map(|group| BarDatum {
                                label: format!("ГР.{:02}", group.number),
                                value: group.total_bytes as f64,
                                value_text: format_size(group.total_bytes),
                                details: vec![
                                    format!("Файлов: {}", group.files),
                                    format!(
                                        "Можно освободить: {}",
                                        format_size(group.reclaim_bytes)
                                    ),
                                    format!(
                                        "Доля всех групп: {:.1}%",
                                        share_percent(
                                            group.total_bytes as f64,
                                            data.total_bytes as f64
                                        )
                                    ),
                                    "Клик — выделить группу и прокрутить к ней список".into(),
                                ],
                                active: selected_group == Some(group.original_index),
                            })
                            .collect();
                        if let Some(index) =
                            bars(ui, "duplicate_top_groups", &bars_data, 126.0, grow)
                        {
                            action = Some(DuplicateChartAction::ToggleGroup(
                                data.top_groups[index].original_index,
                            ));
                        }
                    },
                );
            });
            ui.add_space(2.0);
            caption(
                ui,
                "РАЗБИВКА ПО РАСШИРЕНИЯМ // КЛИК — ФИЛЬТР СПИСКА ПО ФОРМАТУ",
            );
            let extension_data: Vec<BarDatum> = data
                .extensions
                .iter()
                .map(|extension| {
                    let active = selected_extension.is_some_and(|selected| {
                        selected.eq_ignore_ascii_case(&extension.extension)
                    });
                    BarDatum {
                        label: format!(".{}", extension.extension),
                        value: extension.bytes as f64,
                        value_text: format_size(extension.bytes),
                        details: vec![
                            format!("Файлов: {}", extension.files),
                            format!(
                                "Доля объёма групп: {:.1}%",
                                share_percent(extension.bytes as f64, data.total_bytes as f64)
                            ),
                            if active {
                                "Фильтр включён — клик снимет его".into()
                            } else {
                                "Клик — оставить в списке группы этого формата".into()
                            },
                        ],
                        active,
                    }
                })
                .collect();
            if let Some(index) = bars(ui, "duplicate_extensions", &extension_data, 98.0, grow) {
                action = Some(DuplicateChartAction::ToggleExtension(
                    data.extensions[index].extension.clone(),
                ));
            }
        });
    });
    shown.and(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charts_state_eases_out_in_and_out_quarter_second() {
        let mut state = ChartsState::default();
        assert_eq!(state.factor(0.0, true), 0.0);
        assert!(!state.is_open());
        state.toggle(10.0, true);
        assert!(state.is_open());
        assert_eq!(state.factor(10.0, true), 0.0);
        let early = state.factor(10.0625, true);
        assert!(early > 0.3 && early < 0.8);
        assert!(state.factor(10.125, true) > 0.8);
        assert_eq!(state.factor(10.25, true), 1.0);
        assert!(!state.is_animating(10.25, true));
        state.toggle(20.0, true);
        assert!(!state.is_open());
        assert_eq!(state.factor(20.0, true), 1.0);
        assert!(state.factor(20.125, true) < 0.5);
        assert_eq!(state.factor(20.25, true), 0.0);
        assert!(!state.is_animating(20.25, true));
    }

    #[test]
    fn top_indices_orders_heavy_values_and_breaks_ties_by_position() {
        assert_eq!(top_indices(&[5.0, 9.0, 9.0, 0.0, 2.0], 3), vec![1, 2, 0]);
        assert_eq!(top_indices(&[0.0, f64::NAN], 6), Vec::<usize>::new());
    }

    #[test]
    fn age_buckets_match_under_month_one_year_and_older() {
        assert_eq!(age_bucket(0), 0);
        assert_eq!(age_bucket(29), 0);
        assert_eq!(age_bucket(30), 1);
        assert_eq!(age_bucket(364), 1);
        assert_eq!(age_bucket(365), 2);
        assert_eq!(age_bucket(5000), 2);
        assert!((share_percent(25.0, 100.0) - 25.0).abs() < f64::EPSILON);
    }

    #[test]
    fn bars_donut_and_gauge_render_and_hit_test_headlessly() {
        let ctx = egui::Context::default();
        let data = vec![
            BarDatum {
                label: "Первый".into(),
                value: 10.0,
                value_text: "10 МБ".into(),
                details: vec!["файлов: 2".into()],
                active: true,
            },
            BarDatum {
                label: "Второй".into(),
                value: 5.0,
                value_text: "5 МБ".into(),
                details: vec![],
                active: false,
            },
        ];
        let first = DonutPart {
            label: "Оригиналы".into(),
            value: 50.0,
            value_text: "50 МБ".into(),
            details: vec!["файлов: 2".into()],
        };
        let second = DonutPart {
            label: "Дубликаты".into(),
            value: 25.0,
            value_text: "25 МБ".into(),
            details: vec!["файлов: 1".into()],
        };
        let segments = vec![
            GaugeSegment {
                label: "Занято".into(),
                value: 80.0,
                value_text: "80 ГБ".into(),
                details: vec!["60%".into()],
                color: ACCENT,
            },
            GaugeSegment {
                label: "Свободно".into(),
                value: 20.0,
                value_text: "20 ГБ".into(),
                details: vec!["20%".into()],
                color: CHART_BAR,
            },
        ];
        let mut state = ChartsState::default();
        state.toggle(0.0, false);
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(600.0);
                let mut bar_calls = 0;
                let mut donut_calls = 0;
                let mut gauge_calls = 0;
                let _ = panel(ui, &state, 0.3, true, 320.0, |ui, grow| {
                    let _ = bars(ui, "bars", &data, 100.0, grow);
                    bar_calls += 1;
                    let _ = donut(ui, "donut", &first, &second, 110.0, grow);
                    donut_calls += 1;
                    let _ = gauge(ui, "gauge", &segments, 16.0, grow);
                    gauge_calls += 1;
                });
                assert_eq!((bar_calls, donut_calls, gauge_calls), (1, 1, 1));
            });
        });
        assert!(!output.shapes.is_empty());
    }

    #[test]
    fn bars_click_returns_the_slot_under_the_pointer() {
        let ctx = egui::Context::default();
        let data = vec![
            BarDatum {
                label: "A".into(),
                value: 10.0,
                value_text: "10".into(),
                details: Vec::new(),
                active: false,
            },
            BarDatum {
                label: "B".into(),
                value: 4.0,
                value_text: "4".into(),
                details: Vec::new(),
                active: false,
            },
        ];
        let pointer = pos2(300.0, 45.0);
        let mut clicked = None;
        let run = |events: Vec<egui::Event>, clicked: &mut Option<usize>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 120.0))),
                time: Some(1.0),
                events,
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ctx, |ui| {
                        ui.set_width(400.0);
                        *clicked = bars(ui, "click_bars", &data, 100.0, 1.0);
                    });
            });
        };
        run(vec![egui::Event::PointerMoved(pointer)], &mut clicked);
        assert_eq!(clicked, None);
        run(
            vec![egui::Event::PointerButton {
                pos: pointer,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }],
            &mut clicked,
        );
        run(
            vec![egui::Event::PointerButton {
                pos: pointer,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            &mut clicked,
        );
        assert_eq!(clicked, Some(1));
    }
}
