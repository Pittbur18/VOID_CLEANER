//! Эффекты интерфейса: сигил сканирования, кинематографичный разрез клинка
//! с процедурными мягкими RGBA-текстурами, органическими брызгами и тайминги.

use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use egui::emath::TSTransform;
use egui::epaint::Vertex;
use egui::{
    Align2, Color32, ColorImage, CornerRadius, FontId, LayerId, Mesh, Painter, Pos2, Rect, Shape,
    Stroke, StrokeKind, TextureHandle, TextureId, TextureOptions, Ui, Vec2, pos2, vec2,
};

use crate::config::AnimationMode;

/// Поворот вектора на угол в радианах.
trait Vec2Rotate {
    fn rotated(self, angle: f32) -> Self;
}

impl Vec2Rotate for Vec2 {
    fn rotated(self, angle: f32) -> Self {
        let (sin, cos) = angle.sin_cos();
        vec2(self.x * cos - self.y * sin, self.x * sin + self.y * cos)
    }
}

/// Фирменный кроваво-красный цвет анимаций: `#E50914`.
pub const BLOOD: Color32 = Color32::from_rgb(229, 9, 20);

/// Длительность прежнего «Тройного шквала» (оставлен для эффектов карточек).
pub const TAB_CUT_SECONDS: f32 = 0.38;
/// Длительность чистого Cyber-Scanner перехода при смене вкладки.
pub const SCANNER_SWEEP_SECONDS: f32 = 0.18;
/// Длительность мягкого проявления контента новой вкладки.
pub const TAB_CONTENT_FADE_SECONDS: f32 = 0.12;

/// Длительность перехода «рассечение экрана» при старте сканирования
/// (за это время проявляется панель прогресса).
pub const SCAN_INTRO_SECONDS: f32 = 0.32;
/// Полная длительность эффекта разреза при сканировании: удар клинка,
/// разлёт капель и их плавное затухание.
pub const SCAN_CUT_SECONDS: f32 = 1.10;
/// Длительность оверлея «ВЫБРАНА ПАПКА ДЛЯ СКАНИРОВАНИЯ» (секунды).
pub const FOLDER_PICK_SECONDS: f32 = 0.85;
/// Фаза 1 — пролёт клинка по дуге (секунды от начала эффекта).
pub const BLADE_STRIKE_SECONDS: f32 = 0.16;
/// Сколько живёт тлеющий след разреза после пролёта клинка, секунд.
pub const SCAR_SECONDS: f32 = 0.45;
/// Разброс задержек между карточками при удалении.
pub const REVIEW_STAGGER_SECONDS: f32 = 0.08;
/// Как долго живёт одна разрезаемая карточка (удар + брызги + растворение).
pub const REVIEW_CARD_SECONDS: f32 = 0.85;
/// Полная длительность церемонии удаления в окне ревью.
pub const REVIEW_FINISH_SECONDS: f32 = REVIEW_STAGGER_SECONDS + REVIEW_CARD_SECONDS;
/// Доля времени карточки, за которую клинок успевает пройти её насквозь.
const CARD_STRIKE_FRACTION: f32 = BLADE_STRIKE_SECONDS / REVIEW_CARD_SECONDS;
/// Набор итогового счётчика освобождённого места.
pub const FREED_COUNT_SECONDS: f32 = 1.15;
/// Сколько держится баннер с итогом после удаления.
pub const FREED_BANNER_SECONDS: f32 = 3.4;

/// Цвет `color` с умноженной непрозрачностью.
pub fn fade(color: Color32, alpha: f32) -> Color32 {
    let alpha = (color.a() as f32 * alpha.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Кроваво-красный цвет с заданной непрозрачностью.
pub fn blood(alpha: f32) -> Color32 {
    fade(BLOOD, alpha)
}

#[derive(Clone, Copy)]
enum AmbientIcon {
    Folder,
    File,
}

#[derive(Clone, Copy)]
struct AmbientNode {
    pair: u8,
    icon: AmbientIcon,
    x: f32,
    y: f32,
    phase_offset: f32,
    drift: f32,
}

#[derive(Clone, Copy)]
struct AmbientPair {
    period: f32,
    phase: f32,
    red: bool,
}

const AMBIENT_PAIRS: [AmbientPair; 8] = [
    AmbientPair {
        period: 15.0,
        phase: 0.06,
        red: false,
    },
    AmbientPair {
        period: 13.5,
        phase: 0.29,
        red: true,
    },
    AmbientPair {
        period: 16.0,
        phase: 0.52,
        red: false,
    },
    AmbientPair {
        period: 14.2,
        phase: 0.74,
        red: false,
    },
    AmbientPair {
        period: 15.6,
        phase: 0.20,
        red: true,
    },
    AmbientPair {
        period: 13.8,
        phase: 0.43,
        red: false,
    },
    AmbientPair {
        period: 14.8,
        phase: 0.63,
        red: false,
    },
    AmbientPair {
        period: 16.5,
        phase: 0.84,
        red: true,
    },
];

const AMBIENT_NODES: [AmbientNode; 16] = [
    AmbientNode {
        pair: 0,
        icon: AmbientIcon::Folder,
        x: 0.07,
        y: 0.18,
        phase_offset: 0.0,
        drift: 0.25,
    },
    AmbientNode {
        pair: 0,
        icon: AmbientIcon::Folder,
        x: 0.19,
        y: 0.36,
        phase_offset: 0.035,
        drift: 0.70,
    },
    AmbientNode {
        pair: 1,
        icon: AmbientIcon::File,
        x: 0.83,
        y: 0.17,
        phase_offset: 0.0,
        drift: 0.82,
    },
    AmbientNode {
        pair: 1,
        icon: AmbientIcon::File,
        x: 0.93,
        y: 0.35,
        phase_offset: 0.04,
        drift: 0.35,
    },
    AmbientNode {
        pair: 2,
        icon: AmbientIcon::Folder,
        x: 0.06,
        y: 0.58,
        phase_offset: 0.0,
        drift: 0.55,
    },
    AmbientNode {
        pair: 2,
        icon: AmbientIcon::Folder,
        x: 0.17,
        y: 0.80,
        phase_offset: 0.03,
        drift: 0.90,
    },
    AmbientNode {
        pair: 3,
        icon: AmbientIcon::File,
        x: 0.85,
        y: 0.63,
        phase_offset: 0.0,
        drift: 0.18,
    },
    AmbientNode {
        pair: 3,
        icon: AmbientIcon::File,
        x: 0.94,
        y: 0.83,
        phase_offset: 0.05,
        drift: 0.64,
    },
    AmbientNode {
        pair: 4,
        icon: AmbientIcon::Folder,
        x: 0.31,
        y: 0.13,
        phase_offset: 0.0,
        drift: 0.42,
    },
    AmbientNode {
        pair: 4,
        icon: AmbientIcon::Folder,
        x: 0.52,
        y: 0.10,
        phase_offset: 0.045,
        drift: 0.86,
    },
    AmbientNode {
        pair: 5,
        icon: AmbientIcon::File,
        x: 0.36,
        y: 0.92,
        phase_offset: 0.0,
        drift: 0.78,
    },
    AmbientNode {
        pair: 5,
        icon: AmbientIcon::File,
        x: 0.57,
        y: 0.88,
        phase_offset: 0.035,
        drift: 0.28,
    },
    AmbientNode {
        pair: 6,
        icon: AmbientIcon::Folder,
        x: 0.68,
        y: 0.11,
        phase_offset: 0.0,
        drift: 0.60,
    },
    AmbientNode {
        pair: 6,
        icon: AmbientIcon::Folder,
        x: 0.78,
        y: 0.25,
        phase_offset: 0.04,
        drift: 0.12,
    },
    AmbientNode {
        pair: 7,
        icon: AmbientIcon::File,
        x: 0.08,
        y: 0.44,
        phase_offset: 0.0,
        drift: 0.50,
    },
    AmbientNode {
        pair: 7,
        icon: AmbientIcon::File,
        x: 0.20,
        y: 0.50,
        phase_offset: 0.03,
        drift: 0.0,
    },
];

fn ambient_envelope(phase: f32) -> f32 {
    (PI * phase.rem_euclid(1.0)).sin().max(0.0).powf(1.35)
}

fn ambient_pose(rect: Rect, node: AmbientNode, time: f32) -> (Pos2, f32) {
    let pair = AMBIENT_PAIRS[usize::from(node.pair)];
    let area = rect.shrink2(vec2(16.0, 16.0));
    let phase = (time / pair.period + pair.phase + node.phase_offset).rem_euclid(1.0);
    let envelope = ambient_envelope(phase);
    let center = pos2(
        area.left() + area.width() * node.x + (phase * TAU + node.pair as f32).sin() * 2.0,
        area.top() + area.height() * node.y - (10.0 + 15.0 * node.drift) * phase,
    );
    (center, envelope)
}

fn paint_ambient_folder(painter: &Painter, center: Pos2, color: Color32) {
    let w = 30.0;
    let h = 22.0;
    let left = center.x - w * 0.5;
    let top = center.y - h * 0.5;
    let points = vec![
        pos2(left, top + h),
        pos2(left, top + 4.0),
        pos2(left + 3.0, top),
        pos2(left + 12.0, top),
        pos2(left + 15.0, top + 4.0),
        pos2(left + w - 4.0, top + 4.0),
        pos2(left + w, top + 8.0),
        pos2(left + w, top + h),
        pos2(left, top + h),
    ];
    painter.add(Shape::line(points, Stroke::new(1.15_f32, color)));
}

fn paint_ambient_file(painter: &Painter, center: Pos2, color: Color32) {
    let w = 20.0;
    let h = 27.0;
    let cut = 7.0;
    let left = center.x - w * 0.5;
    let top = center.y - h * 0.5;
    let outline = vec![
        pos2(left, top),
        pos2(left + w - cut, top),
        pos2(left + w, top + cut),
        pos2(left + w, top + h),
        pos2(left, top + h),
        pos2(left, top),
    ];
    let fold = vec![
        pos2(left + w - cut, top),
        pos2(left + w - cut, top + cut),
        pos2(left + w, top + cut),
    ];
    let stroke = Stroke::new(1.15_f32, color);
    painter.add(Shape::line(outline, stroke));
    painter.add(Shape::line(fold, stroke));
    let note = fade(color, 0.48);
    painter.line_segment(
        [
            pos2(left + 4.0, top + 14.0),
            pos2(left + w - 4.0, top + 14.0),
        ],
        Stroke::new(1.0_f32, note),
    );
    painter.line_segment(
        [
            pos2(left + 4.0, top + 18.0),
            pos2(left + w - 7.0, top + 18.0),
        ],
        Stroke::new(1.0_f32, note),
    );
}

fn paint_ambient_dotted(painter: &Painter, from: Pos2, to: Pos2, stroke: Stroke) {
    let delta = to - from;
    let length = delta.length();
    if length < 1.0 {
        return;
    }
    let direction = delta / length;
    let mut offset = 3.0;
    while offset < length {
        let end = (offset + 3.0).min(length);
        painter.line_segment([from + direction * offset, from + direction * end], stroke);
        offset += 7.0;
    }
}

/// Лёгкий ambient-фон экрана ожидания: 16 контурных папок и файлов,
/// попарно связанных пунктиром. Цикл каждого узла плавно проявляет его,
/// поднимает на 10–25 px и растворяет; прозрачность не превышает 28/255.
pub fn paint_ambient_workspace(painter: &Painter, rect: Rect, time: f32) {
    let graphite = Color32::from_rgb(0x26, 0x26, 0x2E);
    let dark_red = Color32::from_rgb(0x7A, 0x0B, 0x12);
    let mut poses = [(Pos2::ZERO, 0.0_f32); AMBIENT_NODES.len()];
    for (index, node) in AMBIENT_NODES.iter().copied().enumerate() {
        poses[index] = ambient_pose(rect, node, time);
    }

    for (pair_index, pair) in AMBIENT_PAIRS.iter().enumerate() {
        let first = pair_index * 2;
        let second = first + 1;
        let envelope = poses[first].1.min(poses[second].1);
        if envelope <= 0.005 {
            continue;
        }
        let max_alpha = if pair.red { 21.0 } else { 16.0 };
        let alpha = (envelope * max_alpha).round() as u8;
        let color = if pair.red { dark_red } else { graphite };
        let stroke = Stroke::new(1.0_f32, fade(color, f32::from(alpha) / 255.0));
        paint_ambient_dotted(painter, poses[first].0, poses[second].0, stroke);
    }

    for (index, node) in AMBIENT_NODES.iter().copied().enumerate() {
        let (center, envelope) = poses[index];
        let max_alpha = if AMBIENT_PAIRS[usize::from(node.pair)].red {
            18.0 + (index % 4) as f32 * 2.0
        } else {
            22.0 + (index % 4) as f32 * 2.0
        };
        let alpha = (envelope * max_alpha).round() as u8;
        if alpha == 0 {
            continue;
        }
        let color = if AMBIENT_PAIRS[usize::from(node.pair)].red {
            dark_red
        } else {
            graphite
        };
        let icon_color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
        match node.icon {
            AmbientIcon::Folder => paint_ambient_folder(painter, center, icon_color),
            AmbientIcon::File => paint_ambient_file(painter, center, icon_color),
        }
    }
}

/// Раздел приложения для тематического фонового водяного знака.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabKind {
    Video,
    Photo,
    Music,
    Documents,
    System,
    BrokenFiles,
    Space,
    Tails,
    SortTargets,
    SortSmart,
}

/// Количество силуэтов в фоновом водяном знаке (12–16 по требованиям стиля).
const WATERMARK_COUNT: u32 = 14;

fn watermark_alpha(time: f32, index: u32, animated: bool) -> f32 {
    if !animated {
        return 0.03;
    }
    let phase = time * (0.16 + (index % 5) as f32 * 0.025) + index as f32 * 0.61;
    (0.04 + 0.015 * phase.sin()).clamp(0.025, 0.055)
}

fn watermark_quad(center: Pos2, half: Vec2, rotation: f32) -> Vec<Pos2> {
    let corner = |x: f32, y: f32| center + vec2(x, y).rotated(rotation);
    vec![
        corner(-half.x, -half.y),
        corner(half.x, -half.y),
        corner(half.x, half.y),
        corner(-half.x, half.y),
    ]
}

fn paint_watermark_film(painter: &Painter, center: Pos2, size: f32, rotation: f32, color: Color32) {
    let half = vec2(size * 0.78, size * 0.46);
    let corner = |x: f32, y: f32| center + vec2(x, y).rotated(rotation);
    painter.add(Shape::closed_line(
        watermark_quad(center, half, rotation),
        Stroke::new(2.0_f32, color),
    ));
    for index in 0..6 {
        let x = -half.x + half.x * 0.28 + index as f32 * half.x * 0.29;
        for y in [-half.y * 0.78, half.y * 0.78] {
            let hole = watermark_quad(corner(x, y), vec2(size * 0.045, size * 0.032), rotation);
            painter.add(Shape::closed_line(
                hole,
                Stroke::new(1.1_f32, fade(color, 0.8)),
            ));
        }
    }
    let triangle = vec![
        corner(-size * 0.14, -size * 0.24),
        corner(size * 0.24, 0.0),
        corner(-size * 0.14, size * 0.24),
    ];
    painter.add(Shape::convex_polygon(
        triangle.clone(),
        fade(color, 0.55),
        Stroke::NONE,
    ));
    painter.add(Shape::closed_line(triangle, Stroke::new(1.8_f32, color)));
}

fn paint_watermark_aperture(
    painter: &Painter,
    center: Pos2,
    size: f32,
    rotation: f32,
    color: Color32,
) {
    let frame = watermark_quad(center, vec2(size * 0.86, size * 0.68), rotation * 0.35);
    painter.add(Shape::closed_line(frame, Stroke::new(1.8_f32, color)));
    let radius = size * 0.56;
    painter.circle_stroke(center, radius, Stroke::new(2.0_f32, color));
    painter.circle_stroke(
        center,
        radius * 0.42,
        Stroke::new(1.4_f32, fade(color, 0.8)),
    );
    for index in 0..6 {
        let start = rotation + index as f32 * TAU / 6.0;
        let end = start + TAU / 6.0;
        let outer = center + vec2(start.cos(), start.sin()) * radius;
        let shoulder = center + vec2(end.cos(), end.sin()) * (radius * 0.86);
        let inner = center + vec2(end.cos(), end.sin()) * (radius * 0.42);
        painter.line_segment([outer, shoulder], Stroke::new(1.6_f32, color));
        painter.line_segment([shoulder, inner], Stroke::new(1.3_f32, fade(color, 0.75)));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_watermark_equalizer(
    painter: &Painter,
    center: Pos2,
    size: f32,
    time: f32,
    index: u32,
    color: Color32,
) {
    let bars = 7;
    let bar_width = size * 0.11;
    let gap = size * 0.055;
    let total_width = bars as f32 * bar_width + (bars - 1) as f32 * gap;
    let bottom = center.y + size * 0.38;
    for bar in 0..bars {
        let phase = time * 0.9 + (bar as f32 + index as f32) * 0.7;
        let height = size * (0.34 + 0.38 * (0.5 + 0.5 * phase.sin()));
        let x = center.x - total_width * 0.5 + bar as f32 * (bar_width + gap) + bar_width * 0.5;
        let rect = Rect::from_min_max(
            pos2(x - bar_width * 0.5, bottom - height),
            pos2(x + bar_width * 0.5, bottom),
        );
        painter.rect_filled(rect, CornerRadius::same(2), fade(color, 0.60));
        painter.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.4_f32, color),
            StrokeKind::Inside,
        );
    }
    let mut wave = Vec::with_capacity(24);
    for point in 0..24 {
        let t = point as f32 / 23.0;
        let x = center.x + (t - 0.5) * size * 2.0;
        let y = center.y
            + size * 0.62
            + (t * TAU * 2.0 + time * 0.7 + index as f32).sin() * size * 0.10;
        wave.push(pos2(x, y));
    }
    painter.add(Shape::line(wave, Stroke::new(1.6_f32, fade(color, 0.85))));
}

fn paint_watermark_document(
    painter: &Painter,
    center: Pos2,
    size: f32,
    rotation: f32,
    color: Color32,
) {
    let width = size * 0.72;
    let height = size * 0.94;
    let fold = size * 0.20;
    let back = watermark_quad(
        center + vec2(size * 0.22, size * 0.13).rotated(rotation),
        vec2(width * 0.5, height * 0.5),
        rotation + 0.14,
    );
    painter.add(Shape::closed_line(
        back,
        Stroke::new(1.6_f32, fade(color, 0.55)),
    ));
    let corner = |x: f32, y: f32| center + vec2(x, y).rotated(rotation);
    let left = -width * 0.5;
    let top = -height * 0.5;
    let right = width * 0.5;
    let bottom = height * 0.5;
    let outline = vec![
        corner(left, top),
        corner(right - fold, top),
        corner(right, top + fold),
        corner(right, bottom),
        corner(left, bottom),
        corner(left, top),
    ];
    painter.add(Shape::line(outline, Stroke::new(2.0_f32, color)));
    painter.line_segment(
        [corner(right - fold, top), corner(right - fold, top + fold)],
        Stroke::new(1.5_f32, color),
    );
    painter.line_segment(
        [corner(right - fold, top + fold), corner(right, top + fold)],
        Stroke::new(1.5_f32, color),
    );
    for line in 0..5 {
        let y = top + fold + height * 0.15 * (line as f32 + 1.0);
        let length = if line == 4 {
            width * 0.34
        } else {
            width * 0.66
        };
        painter.line_segment(
            [
                corner(left + width * 0.17, y),
                corner(left + width * 0.17 + length, y),
            ],
            Stroke::new(1.5_f32, fade(color, 0.85)),
        );
    }
}

fn paint_watermark_gear(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    rotation: f32,
    color: Color32,
) {
    let teeth = 9usize;
    let mut points = Vec::with_capacity(teeth * 2);
    for index in 0..teeth * 2 {
        let angle = rotation + index as f32 * TAU / (teeth * 2) as f32;
        let r = if index % 2 == 0 {
            radius
        } else {
            radius * 0.80
        };
        points.push(center + vec2(angle.cos(), angle.sin()) * r);
    }
    painter.add(Shape::closed_line(points, Stroke::new(1.8_f32, color)));
    painter.circle_stroke(
        center,
        radius * 0.34,
        Stroke::new(1.6_f32, fade(color, 0.9)),
    );
    for index in 0..4 {
        let angle = rotation + index as f32 * TAU / 4.0;
        let direction = vec2(angle.cos(), angle.sin());
        painter.line_segment(
            [
                center + direction * radius * 0.40,
                center + direction * radius * 0.64,
            ],
            Stroke::new(1.2_f32, fade(color, 0.7)),
        );
    }
}

fn paint_watermark_gears(
    painter: &Painter,
    center: Pos2,
    size: f32,
    rotation: f32,
    color: Color32,
    time: f32,
) {
    paint_watermark_gear(
        painter,
        center + vec2(-size * 0.24, 0.0),
        size * 0.52,
        rotation,
        color,
    );
    paint_watermark_gear(
        painter,
        center + vec2(size * 0.42, -size * 0.30),
        size * 0.30,
        -rotation * 1.35 + 0.4,
        fade(color, 0.8),
    );
    for index in 0..4 {
        let angle = index as f32 * TAU / 4.0 + rotation * 0.5;
        let pulse = 0.55 + 0.45 * (time * 1.3 + index as f32).sin().abs();
        let spark = center + vec2(angle.cos(), angle.sin()) * size * 0.72;
        let arm = size * 0.11 * pulse;
        let direction = vec2(angle.cos(), angle.sin());
        let side = vec2(-angle.sin(), angle.cos());
        painter.line_segment(
            [spark - direction * arm, spark + direction * arm],
            Stroke::new(1.3_f32, fade(color, 0.9)),
        );
        painter.line_segment(
            [spark - side * arm, spark + side * arm],
            Stroke::new(1.3_f32, fade(color, 0.9)),
        );
    }
}

fn paint_watermark_branch(
    painter: &Painter,
    center: Pos2,
    size: f32,
    rotation: f32,
    color: Color32,
) {
    let corner = |x: f32, y: f32| center + vec2(x, y).rotated(rotation);
    let root = watermark_quad(
        corner(-size * 0.82, 0.0),
        vec2(size * 0.20, size * 0.15),
        rotation,
    );
    painter.add(Shape::closed_line(root, Stroke::new(1.8_f32, color)));
    let trunk_x = -size * 0.34;
    painter.line_segment(
        [corner(-size * 0.62, 0.0), corner(trunk_x, 0.0)],
        Stroke::new(1.8_f32, color),
    );
    painter.line_segment(
        [corner(trunk_x, -size * 0.46), corner(trunk_x, size * 0.46)],
        Stroke::new(1.8_f32, color),
    );
    for index in 0..3 {
        let y = (index as f32 - 1.0) * size * 0.44;
        let joint = corner(trunk_x, y);
        let end = corner(size * 0.24, y);
        painter.line_segment([joint, end], Stroke::new(1.6_f32, color));
        painter.line_segment(
            [
                end,
                end + vec2(-size * 0.11, -size * 0.085).rotated(rotation),
            ],
            Stroke::new(1.6_f32, color),
        );
        painter.line_segment(
            [
                end,
                end + vec2(-size * 0.11, size * 0.085).rotated(rotation),
            ],
            Stroke::new(1.6_f32, color),
        );
        let leaf = watermark_quad(
            corner(size * 0.52, y),
            vec2(size * 0.17, size * 0.12),
            rotation,
        );
        painter.add(Shape::closed_line(
            leaf,
            Stroke::new(1.5_f32, fade(color, 0.8)),
        ));
    }
}

fn paint_corrupted_silhouette(
    painter: &Painter,
    center: Pos2,
    size: f32,
    color: Color32,
    folder: bool,
) {
    let body = if folder {
        Rect::from_center_size(center, vec2(size, size * 0.72))
    } else {
        Rect::from_center_size(center, vec2(size * 0.78, size))
    };
    painter.rect_stroke(
        body,
        CornerRadius::same(3),
        Stroke::new(1.6_f32, color),
        StrokeKind::Middle,
    );
    if folder {
        let tab = Rect::from_min_size(
            pos2(body.left() + 3.0, body.top() - 5.0),
            vec2(size * 0.38, 6.0),
        );
        painter.rect_stroke(
            tab,
            CornerRadius::same(2),
            Stroke::new(1.6_f32, color),
            StrokeKind::Middle,
        );
    } else {
        let fold = size * 0.20;
        painter.line_segment(
            [
                pos2(body.right() - fold, body.top()),
                pos2(body.right(), body.top() + fold),
            ],
            Stroke::new(1.6_f32, color),
        );
        painter.line_segment(
            [
                pos2(body.right() - fold, body.top()),
                pos2(body.right() - fold, body.top() + fold),
            ],
            Stroke::new(1.0_f32, color),
        );
        painter.line_segment(
            [
                pos2(body.right() - fold, body.top() + fold),
                pos2(body.right(), body.top() + fold),
            ],
            Stroke::new(1.0_f32, color),
        );
    }
    let mut x = body.left() + 2.0;
    let mut up = true;
    while x < body.right() - 2.0 {
        let next_x = (x + 6.0).min(body.right() - 2.0);
        let y = body.bottom() + if up { 4.0 } else { -2.0 };
        painter.line_segment(
            [pos2(x, body.bottom()), pos2(next_x, y)],
            Stroke::new(1.2_f32, color),
        );
        x = next_x;
        up = !up;
    }
    let crack = [
        pos2(body.center().x - size * 0.14, body.top() + size * 0.18),
        pos2(body.center().x + size * 0.06, body.center().y - size * 0.04),
        pos2(body.center().x - size * 0.05, body.center().y + size * 0.10),
        pos2(body.center().x + size * 0.15, body.bottom() - size * 0.12),
    ];
    for pair in crack.windows(2) {
        painter.line_segment([pair[0], pair[1]], Stroke::new(1.1_f32, color));
    }
    painter.text(
        pos2(body.center().x + size * 0.24, body.center().y + size * 0.18),
        Align2::CENTER_CENTER,
        "!",
        FontId::proportional(size * 0.34),
        color,
    );
}

/// Идентификатор накопленного монотонного времени фоновых анимаций.
const WATERMARK_CLOCK_ID: &str = "vd_watermark_monotonic_clock_v1";
/// Максимальный шаг времени за один кадр. После долгой блокировки UI
/// модальным диалогом фаза не прыгает, а продолжает движение с того же места.
const WATERMARK_MAX_FRAME_STEP: f32 = 0.05;

#[derive(Clone, Copy)]
struct WatermarkClock {
    last: Instant,
    elapsed: f32,
}

/// Непрерывные монотонные часы фоновых анимаций. Хранятся в контексте egui,
/// поэтому не сбрасываются при выборе папки и не наследуют скачок `input.time`
/// после закрытия системного диалога.
fn watermark_clock(ctx: &egui::Context) -> f32 {
    let now = Instant::now();
    let id = egui::Id::new(WATERMARK_CLOCK_ID);
    let mut clock = ctx.data_mut(|data| {
        data.get_temp::<WatermarkClock>(id)
            .unwrap_or(WatermarkClock {
                last: now,
                elapsed: 0.0,
            })
    });
    let step = now
        .saturating_duration_since(clock.last)
        .as_secs_f32()
        .min(WATERMARK_MAX_FRAME_STEP);
    clock.elapsed += step;
    clock.last = now;
    ctx.data_mut(|data| data.insert_temp(id, clock));
    clock.elapsed
}

/// Тематический водяной знак рабочей области: 14 крупных медленно дрейфующих
/// силуэтов с прозрачностью 0.025–0.055. В режиме `AnimationMode::Off`
/// силуэты статичны и рисуются с прозрачностью 0.03. Вызывается до контента
/// панели, поэтому карточки и списки перекрывают фон.
pub fn draw_tab_watermark_bg(ui: &Ui, tab_kind: TabKind, anim_mode: AnimationMode) {
    let rect = ui.max_rect().intersect(ui.clip_rect());
    if rect.width() < 120.0 || rect.height() < 100.0 {
        return;
    }
    let animated = anim_mode != AnimationMode::Off;
    // Часы обновляются всегда, чтобы выключение и включение анимаций не
    // сбрасывало фазу фоновых силуэтов.
    let clock = watermark_clock(ui.ctx());
    let time = if animated { clock } else { 0.0 };
    let painter = ui.painter().with_clip_rect(rect);
    for index in 0..WATERMARK_COUNT {
        let fx_pos = ((index * 37 + 11) % 97) as f32 / 97.0;
        let fy_pos = ((index * 53 + 7) % 89) as f32 / 89.0;
        let drift = if animated {
            let phase = time * 0.11 + index as f32 * 0.9;
            vec2((phase * 0.8).sin() * 16.0, (phase * 0.6).cos() * 10.0)
        } else {
            Vec2::ZERO
        };
        let center = pos2(
            rect.left() + rect.width() * (0.05 + fx_pos * 0.90),
            rect.top() + rect.height() * (0.07 + fy_pos * 0.86),
        ) + drift;
        let size = 54.0 + ((index * 19) % 5) as f32 * 14.0;
        let alpha = watermark_alpha(time, index, animated);
        let byte = (alpha * 255.0).round() as u8;
        let color = if index % 3 == 0 {
            Color32::from_rgba_unmultiplied(176, 26, 34, byte)
        } else {
            Color32::from_rgba_unmultiplied(92, 92, 108, byte)
        };
        let rotation = if animated {
            time * 0.12 + index as f32 * 0.37
        } else {
            index as f32 * 0.37
        };
        match tab_kind {
            TabKind::Video => {
                paint_watermark_film(&painter, center, size, rotation * 0.4, color);
            }
            TabKind::Photo => {
                paint_watermark_aperture(&painter, center, size, rotation, color);
            }
            TabKind::Music => {
                paint_watermark_equalizer(&painter, center, size, time, index, color);
            }
            TabKind::Documents => {
                paint_watermark_document(&painter, center, size, rotation * 0.3, color);
            }
            TabKind::System | TabKind::Space | TabKind::Tails => {
                paint_watermark_gears(&painter, center, size, rotation, color, time);
            }
            TabKind::BrokenFiles => {
                paint_corrupted_silhouette(&painter, center, size, color, index % 3 == 0);
            }
            TabKind::SortTargets | TabKind::SortSmart => {
                paint_watermark_branch(&painter, center, size, rotation * 0.25, color);
            }
        }
    }
}

fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge1 <= edge0 {
        return if value >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Плавное торможение в конце.
pub fn ease_out_cubic(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Стремительное ускорение с резким торможением `ease-out-expo`.
pub fn ease_out_expo(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    if t >= 1.0 {
        1.0
    } else {
        1.0 - (2.0_f32).powf(-10.0 * t)
    }
}

/// `ease-out-quint`: стремительный старт и мягкое торможение для перехода
/// вкладок за `TAB_CUT_SECONDS`.
pub fn ease_out_quint(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(5)
}

fn ease_in_out_cubic(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

/// Плавное появление панели прогресса после рассечения.
pub fn scan_intro_alpha(elapsed: f32) -> f32 {
    smoothstep(0.15, 0.82, elapsed / SCAN_INTRO_SECONDS)
}

/// Прогресс головной части следа клинка (0…1) за время перехода.
#[cfg(test)]
pub fn scan_cut_head(elapsed: f32) -> f32 {
    ease_out_expo(elapsed / BLADE_STRIKE_SECONDS)
}

/// Обратная функция `ease_out_expo`: в какой момент взмаха клинок пройдёт
/// точку дуги с параметром `spawn` (0…1).
fn expo_pass_time(spawn: f32, sweep: f32) -> f32 {
    let spawn = spawn.clamp(0.0, 0.999_9);
    sweep * (-(1.0 - spawn).log2() / 10.0).clamp(0.0, 1.0)
}

/// Затухание раскалённого блика лезвия к концу перехода.
#[cfg(test)]
pub fn scan_cut_alpha(elapsed: f32) -> f32 {
    let t = (elapsed / SCAN_INTRO_SECONDS).clamp(0.0, 1.0);
    1.0 - smoothstep(0.62, 1.0, t)
}

/// Параметры одной разрезаемой карточки ревью.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewCardTiming {
    /// Прогресс дуги разреза (0…1).
    pub slash: f32,
    /// Непрозрачность карточки.
    pub fade: f32,
    /// Схлопывание по высоте (0 — полная высота, 1 — карточка исчезла).
    pub collapse: f32,
    /// Нормированное локальное время карточки (0…1) — для жизни искр.
    pub local: f32,
    /// Случайный рецепт именно этой карточки: меняется от удаления к удалению.
    pub seed: u32,
}

/// Тайминг карточки с учётом каскадной задержки по порядку в списке.
/// Карточка остаётся читаемой почти до конца: стремительный удар клинка
/// (≈0.16 с), разлёт брызг, затем короткое растворение и схлопывание строки.
#[cfg(test)]
pub fn review_card_timing(elapsed: f32, order: usize, total: usize) -> ReviewCardTiming {
    review_card_timing_seeded(elapsed, order, total, 0x0B10_0D77)
}

/// То же, но с seed конкретной церемонии удаления: каждая карточка получает
/// свой неповторяющийся набор направления, кривизны и брызг.
pub fn review_card_timing_seeded(
    elapsed: f32,
    order: usize,
    total: usize,
    seed: u32,
) -> ReviewCardTiming {
    let delay = if total <= 1 {
        0.0
    } else {
        REVIEW_STAGGER_SECONDS * (order.min(total - 1) as f32 / (total - 1) as f32)
    };
    let local = ((elapsed - delay) / REVIEW_CARD_SECONDS).clamp(0.0, 1.0);
    ReviewCardTiming {
        slash: ease_out_expo((local / CARD_STRIKE_FRACTION).clamp(0.0, 1.0)),
        fade: 1.0 - smoothstep(0.72, 0.98, local),
        collapse: ease_in_out_cubic(smoothstep(0.84, 1.0, local)),
        local,
        seed: scramble(seed ^ (order as u32).wrapping_mul(0x9E37_79B1)),
    }
}

/// Сколько байт показать на счётчике освобождённого места.
pub fn freed_count_bytes(elapsed: f32, total: u64) -> u64 {
    let t = if FREED_COUNT_SECONDS <= 0.0 {
        1.0
    } else {
        (elapsed / FREED_COUNT_SECONDS).clamp(0.0, 1.0)
    };
    let value = ease_out_cubic(t) * total as f32;
    value.round().clamp(0.0, u64::MAX as f32) as u64
}

/// Непрозрачность итогового баннера: держим итог, затем мягко уводим.
pub fn freed_banner_alpha(elapsed: f32) -> f32 {
    if elapsed < 0.0 {
        return 0.0;
    }
    1.0 - smoothstep(FREED_BANNER_SECONDS - 0.55, FREED_BANNER_SECONDS, elapsed)
}

fn polar(center: Pos2, radius: f32, angle: f32) -> Pos2 {
    center + vec2(angle.cos() * radius, angle.sin() * radius)
}

fn hash01(seed: f32) -> f32 {
    let value = (seed * 127.1 + 311.7).sin() * 43_758.545;
    value - value.floor()
}

// ---------------------------------------------------------------------------
// Процедурные мягкие RGBA-текстуры (создаются один раз на контекст egui)
// ---------------------------------------------------------------------------

const GLOW_W: usize = 256;
const GLOW_H: usize = 64;
const DROP_W: usize = 32;
const DROP_H: usize = 32;

/// Пара мягких текстур эффекта: мазок света для дуги и капля для брызг.
#[derive(Clone)]
struct SlashTextures {
    glow: TextureHandle,
    droplet: TextureHandle,
}

/// Ленивая однократная инициализация текстур: `TextureHandle` живёт в
/// временных данных контекста, поэтому текстуры не перегенерируются кадр
/// за кадром и корректно освобождаются вместе с контекстом.
fn slash_textures(ctx: &egui::Context) -> SlashTextures {
    let key = egui::Id::new("vd_slash_soft_textures_v1");
    if let Some(textures) = ctx.data(|data| data.get_temp::<SlashTextures>(key)) {
        return textures;
    }
    let textures = SlashTextures {
        glow: ctx.load_texture(
            "vd_slash_glow",
            make_slash_glow_image(),
            TextureOptions::LINEAR,
        ),
        droplet: ctx.load_texture("vd_droplet", make_droplet_image(), TextureOptions::LINEAR),
    };
    ctx.data_mut(|data| data.insert_temp(key, textures.clone()));
    textures
}

fn hash_cell(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x8DA6_B343)
        ^ (y as u32).wrapping_mul(0xD816_3841)
        ^ seed.wrapping_mul(0xCB1A_B31F);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h >> 8) as f32 / 16_777_216.0
}

/// Гладкий value-noise 0…1 — органическая неровность границ текстур.
fn value_noise(x: f32, y: f32, seed: u32) -> f32 {
    let xf = x.floor();
    let yf = y.floor();
    let ix = xf as i32;
    let iy = yf as i32;
    let fx = x - xf;
    let fy = y - yf;
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);
    let a = hash_cell(ix, iy, seed);
    let b = hash_cell(ix + 1, iy, seed);
    let c = hash_cell(ix, iy + 1, seed);
    let d = hash_cell(ix + 1, iy + 1, seed);
    let ab = a + (b - a) * sx;
    let cd = c + (d - c) * sx;
    ab + (cd - ab) * sy
}

fn fbm(x: f32, y: f32, seed: u32) -> f32 {
    value_noise(x, y, seed) * 0.55
        + value_noise(x * 2.07 + 11.3, y * 2.07 + 5.1, seed ^ 0x9E37) * 0.30
        + value_noise(x * 4.30 + 3.7, y * 4.30 + 9.2, seed ^ 0x51ED) * 0.15
}

/// `slash_glow_tex` 256×64: мягкий вытянутый световой мазок с гауссовым
/// спадом альфы к краям и лёгкой органической текстурой вдоль границы.
fn make_slash_glow_image() -> ColorImage {
    let mut rgba = vec![0_u8; GLOW_W * GLOW_H * 4];
    for y in 0..GLOW_H {
        for x in 0..GLOW_W {
            let u = (x as f32 + 0.5) / GLOW_W as f32;
            let v = ((y as f32 + 0.5) / GLOW_H as f32) * 2.0 - 1.0;
            let boundary = (fbm(u * 6.5, 1.7, 11) - 0.5) * 0.14;
            let ragged = (fbm(u * 19.0, 4.3, 23) - 0.5) * 0.06;
            let v_org = v + boundary + ragged;
            let sigma = 0.34 + 0.11 * fbm(u * 2.4, 7.3, 37);
            let body = (-(v_org / sigma).powi(2)).exp();
            let core = (-(v_org / (sigma * 0.40)).powi(2)).exp();
            let ends = smoothstep(0.0, 0.10, u) * (1.0 - smoothstep(0.80, 1.0, u));
            let streak = 0.74 + 0.26 * fbm(u * 13.0, v * 3.0 + 2.0, 53);
            let fine = 0.90 + 0.10 * value_noise(u * 58.0, 1.3, 67);
            let alpha = ((body * 0.70 + core * 0.38) * ends * streak * fine).clamp(0.0, 1.0);
            let light = (190.0 + 32.0 * core.clamp(0.0, 1.0)) as u8;
            let index = (y * GLOW_W + x) * 4;
            rgba[index] = light;
            rgba[index + 1] = light;
            rgba[index + 2] = light;
            rgba[index + 3] = (alpha * 255.0).round() as u8;
        }
    }
    ColorImage::from_rgba_unmultiplied([GLOW_W, GLOW_H], &rgba)
}

/// `droplet_tex` 32×32: мягкая капля с плотным центром, плавно тающим
/// краем и влажным бликом, который умножается на цвет частицы.
fn make_droplet_image() -> ColorImage {
    let mut rgba = vec![0_u8; DROP_W * DROP_H * 4];
    for y in 0..DROP_H {
        for x in 0..DROP_W {
            let u = ((x as f32 + 0.5) / DROP_W as f32) * 2.0 - 1.0;
            let v = ((y as f32 + 0.5) / DROP_H as f32) * 2.0 - 1.0;
            let r = (u * u + v * v).sqrt();
            let ragged = (fbm(u * 2.2 + 3.0, v * 2.2 + 7.0, 5) - 0.5) * 0.14;
            let r_org = (r * (1.0 + ragged)).min(1.6);
            let edge = 1.0 - smoothstep(0.38, 0.98, r_org);
            let core = (-(r_org / 0.34).powi(2) * 1.35).exp();
            let alpha = (edge * (0.28 + 0.72 * core)).clamp(0.0, 1.0);
            let highlight = (-(((u + 0.30).powi(2) + (v + 0.34).powi(2)) / 0.050)).exp();
            let shade = (0.72 + 0.20 * (1.0 - smoothstep(0.0, 0.95, r_org)) + 0.32 * highlight)
                .clamp(0.0, 1.0);
            let light = (255.0 * shade).round() as u8;
            let index = (y * DROP_W + x) * 4;
            rgba[index] = light;
            rgba[index + 1] = light;
            rgba[index + 2] = light;
            rgba[index + 3] = (alpha * 255.0).round() as u8;
        }
    }
    ColorImage::from_rgba_unmultiplied([DROP_W, DROP_H], &rgba)
}

fn mix_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

// ---------------------------------------------------------------------------
// Хаотичный разрез: PRNG, Безье, приглушённые ленты, микро-росчерки, брызги
// ---------------------------------------------------------------------------

/// Тёмный кармин основного пореза: `#4D060A`, alpha ≈ 130.
pub const CUT_CARMINE: Color32 = Color32::from_rgb(0x4D, 0x06, 0x0A);
/// Приглушённый гранат тела разреза: `#8F1118`, alpha ≈ 170.
pub const CUT_GARNET: Color32 = Color32::from_rgb(0x8F, 0x11, 0x18);
/// Тонкая тускло-розовая нить лезвия: `#C96A70`, alpha ≈ 140.
pub const CUT_THREAD: Color32 = Color32::from_rgb(0xC9, 0x6A, 0x70);
/// Тёмно-бордовые брызги: `#3B0205` и `#6E080E`.
pub const SPLAT_DEEP: Color32 = Color32::from_rgb(0x3B, 0x02, 0x05);
pub const SPLAT_BURGUNDY: Color32 = Color32::from_rgb(0x6E, 0x08, 0x0E);

/// На один разрез: 25–35 брызг и 3–4 вязкие капли.
pub const SPLASH_MIN: usize = 25;
pub const SPLASH_MAX: usize = 35;
pub const DRIP_MIN: usize = 3;
pub const DRIP_MAX: usize = 4;
pub const MAX_BLOOD_PARTICLES: usize = SPLASH_MAX + DRIP_MAX;

static CUT_SEED_COUNTER: AtomicU32 = AtomicU32::new(0x51A7_C0DE);

fn scramble(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^= x >> 16;
    if x == 0 { 0x9E37_79B9 } else { x }
}

/// Новый seed для каждого срабатывания эффекта: наносекунды текущего времени,
/// смешанные со сквозным счётчиком. Два вызова подряд не совпадают.
pub fn next_cut_seed() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = CUT_SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
    scramble(
        (nanos as u32) ^ ((nanos >> 32) as u32).rotate_left(13) ^ counter.wrapping_mul(0x9E37_79B9),
    )
}

/// Seed перехода вкладок: смешивает счётчик переходов, ID старой и новой
/// вкладки и наносекунды текущего времени. Каждый клик получает новый
/// неповторяющийся рисунок разреза.
pub fn next_tab_cut_seed(transition_counter: u64, from_tab: u32, to_tab: u32) -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = CUT_SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
    let transition = transition_counter as u32;
    scramble(
        (nanos as u32).rotate_left(7)
            ^ ((nanos >> 32) as u32).rotate_left(19)
            ^ transition.wrapping_mul(0x9E37_79B9)
            ^ transition.rotate_right(17).wrapping_mul(0x85EB_CA6B)
            ^ from_tab.wrapping_mul(0xC2B2_AE35)
            ^ to_tab.wrapping_mul(0x27D4_EB2F)
            ^ counter.wrapping_mul(0x1656_67B1),
    )
}

/// Лёгкий xorshift32 PRNG: без аллокаций, состояние — одно `u32`.
#[derive(Clone, Copy, Debug)]
pub struct CutRng {
    state: u32,
}

impl CutRng {
    pub fn new(seed: u32) -> Self {
        Self {
            state: scramble(seed ^ 0xA5A5_5A5A) | 1,
        }
    }

    pub fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        x
    }

    /// Равномерное число 0…1 (не включая 1).
    pub fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / 16_777_216.0
    }

    pub fn range(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * self.unit()
    }

    pub fn index(&mut self, count: usize) -> usize {
        if count == 0 {
            0
        } else {
            self.next_u32() as usize % count
        }
    }

    fn sign(&mut self) -> f32 {
        if self.next_u32() & 1 == 0 { -1.0 } else { 1.0 }
    }
}

fn bezier_point(c: &[Pos2; 3], t: f32) -> Pos2 {
    let it = 1.0 - t;
    pos2(
        it * it * c[0].x + 2.0 * it * t * c[1].x + t * t * c[2].x,
        it * it * c[0].y + 2.0 * it * t * c[1].y + t * t * c[2].y,
    )
}

fn bezier_tangent(c: &[Pos2; 3], t: f32) -> Vec2 {
    let it = 1.0 - t;
    vec2(
        2.0 * it * (c[1].x - c[0].x) + 2.0 * t * (c[2].x - c[1].x),
        2.0 * it * (c[1].y - c[0].y) + 2.0 * t * (c[2].y - c[1].y),
    )
}

/// Точка, единичная касательная и нормаль дуги в параметре `t`.
fn bezier_frame(c: &[Pos2; 3], t: f32) -> (Pos2, Vec2, Vec2) {
    let point = bezier_point(c, t);
    let tangent = bezier_tangent(c, t);
    let len = tangent.length();
    let unit = if len > 1e-4 {
        tangent / len
    } else {
        vec2(1.0, 0.0)
    };
    (point, unit, vec2(-unit.y, unit.x))
}

fn curve_length(c: &[Pos2; 3]) -> f32 {
    const STEPS: usize = 32;
    let mut total = 0.0;
    let mut prev = bezier_point(c, 0.0);
    for i in 1..=STEPS {
        let p = bezier_point(c, i as f32 / STEPS as f32);
        total += (p - prev).length();
        prev = p;
    }
    total
}

/// Фракция брызг: быстро летящие точки и вязкие капли, сползающие по шраму.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BloodFraction {
    Splash,
    Drip,
}

/// Одна частица разреза. Скорости и радиусы заданы в пикселях для области,
/// с которой был создан `CutParams`.
#[derive(Clone, Copy, Debug)]
pub struct BloodParticle {
    pub fraction: BloodFraction,
    /// Позиция рождения на дуге (0…1).
    pub spawn: f32,
    /// Смещение по нормали к дуге, px.
    pub offset: f32,
    /// Случайная задержка после прохода лезвия, секунды.
    pub jitter: f32,
    /// Скорость по касательной, px/с.
    pub along: f32,
    /// Скорость по нормали, px/с.
    pub across: f32,
    /// Подъём вверх, px/с.
    pub lift: f32,
    /// Базовый радиус капли, px.
    pub radius: f32,
    /// Цвет из пары `SPLAT_DEEP` / `SPLAT_BURGUNDY`.
    pub color: Color32,
    /// Сопротивление воздуха, 1/с.
    pub drag: f32,
    /// Гравитация, px/с².
    pub gravity: f32,
    /// Время жизни, секунды.
    pub life: f32,
    /// Вертикальное сползание вязкой капли, px (12…25).
    pub slide: f32,
    /// Длительность сползания, секунды.
    pub slide_time: f32,
    /// Фаза лёгкого дрейфа.
    pub phase: f32,
}

impl BloodParticle {
    const EMPTY: Self = Self {
        fraction: BloodFraction::Splash,
        spawn: 0.0,
        offset: 0.0,
        jitter: 0.0,
        along: 0.0,
        across: 0.0,
        lift: 0.0,
        radius: 1.0,
        color: SPLAT_DEEP,
        drag: 3.0,
        gravity: 1.0,
        life: 0.5,
        slide: 0.0,
        slide_time: 0.0,
        phase: 0.0,
    };
}

/// Тонкий параллельный росчерк-зазубрина вдоль основного пореза.
#[derive(Clone, Copy, Debug)]
pub struct MicroStroke {
    /// Смещение по нормали от основной дуги, px.
    pub offset: f32,
    /// Начало и конец участка вдоль дуги (0…1).
    pub start: f32,
    pub end: f32,
    /// Собственный изгиб росчерка, px.
    pub bend: f32,
    /// Амплитуда зазубрин, px.
    pub ragged: f32,
    /// Толщина, px.
    pub width: f32,
    /// Seed шума неровностей.
    pub seed: u32,
}

impl Default for MicroStroke {
    fn default() -> Self {
        Self {
            offset: 0.0,
            start: 0.0,
            end: 0.0,
            bend: 0.0,
            ragged: 0.0,
            width: 1.0,
            seed: 0,
        }
    }
}

/// Полный случайный рецепт одного разреза: направление и наклон 15°–75°,
/// кривизна Безье, длина полотна, задержка, разлёт брызг, росчерки.
#[derive(Clone, Debug)]
pub struct CutParams {
    pub seed: u32,
    pub ctrl: [Pos2; 3],
    pub length: f32,
    /// Длительность пролёта лезвия, секунды.
    pub sweep_time: f32,
    /// Задержка перед началом удара, секунды.
    pub delay: f32,
    pub trail_half_width: f32,
    pub micro_count: usize,
    pub micro: [MicroStroke; 2],
    pub particles: [BloodParticle; MAX_BLOOD_PARTICLES],
    pub particle_count: usize,
}

impl CutParams {
    /// Полностью случайный разрез для запуска сканирования / очистки.
    pub fn new(rect: Rect, seed: u32) -> Self {
        Self::build(rect, seed, true)
    }

    /// Разрез карточки: тайминг лезвия синхронизирован с `review_card_timing`,
    /// но геометрия, росчерки и брызги всё равно случайны для каждого seed.
    pub fn for_card(rect: Rect, seed: u32) -> Self {
        Self::build(rect, seed, false)
    }

    fn build(rect: Rect, seed: u32, chaotic_timing: bool) -> Self {
        let mut rng = CutRng::new(seed);
        let w = rect.width().max(1.0);
        let h = rect.height().max(1.0);
        let diag = (w * w + h * h).sqrt().max(1.0);

        // Направление: 0 — слева-сверху вниз-вправо, 1 — справа-сверху
        // вниз-влево, 2 — снизу-вверх. Угол наклона к горизонту 15°–75°.
        let mode = rng.index(3);
        let angle = rng.range(15.0_f32.to_radians(), 75.0_f32.to_radians());
        let (ca, sa) = (angle.cos(), angle.sin());
        let (start, dir) = match mode {
            0 => {
                let sx = rect.left() - w * rng.range(0.03, 0.14);
                let sy = rect.top() - h * rng.range(0.01, 0.10);
                (pos2(sx, sy), vec2(ca, sa))
            }
            1 => {
                let sx = rect.right() + w * rng.range(0.03, 0.14);
                let sy = rect.top() - h * rng.range(0.01, 0.10);
                (pos2(sx, sy), vec2(-ca, sa))
            }
            _ => {
                let sx = rect.left() + w * rng.range(0.06, 0.94);
                let sy = rect.bottom() + h * rng.range(0.03, 0.12);
                (pos2(sx, sy), vec2(rng.sign() * ca, -sa))
            }
        };
        // Длина полотна: до вылета за ближайшую границу области, со случайным
        // запасом — каждый разной длины.
        let horizontal_reach = if dir.x >= 0.0 {
            (rect.right() + w * 0.06 - start.x) / ca.max(0.05)
        } else {
            (start.x - (rect.left() - w * 0.06)) / ca.max(0.05)
        };
        let vertical_reach = if dir.y >= 0.0 {
            (rect.bottom() + h * 0.06 - start.y) / sa.max(0.05)
        } else {
            (start.y - (rect.top() - h * 0.06)) / sa.max(0.05)
        };
        let span = horizontal_reach.min(vertical_reach).max(diag * 0.35) * rng.range(0.96, 1.14);
        let end = start + dir * span;
        let mid = start + (end - start) * 0.5;
        let normal = vec2(-dir.y, dir.x);
        // Кривизна: вогнутая или выгнутая дуга Безье.
        let bend = normal * (span * rng.range(0.055, 0.22) * rng.sign());
        let ctrl = [start, mid + bend, end];
        let length = curve_length(&ctrl).max(1.0);

        let (sweep_time, delay) = if chaotic_timing {
            (rng.range(0.13, 0.21), rng.range(0.0, 0.07))
        } else {
            (BLADE_STRIKE_SECONDS, 0.0)
        };
        let trail_half_width = (length * rng.range(0.016, 0.028))
            .min(h * 0.20)
            .clamp(1.5, 32.0);

        // 1–2 параллельных микро-росчерка на небольшом смещении от пореза.
        let micro_count = 1 + rng.index(2);
        let mut micro = [MicroStroke::default(); 2];
        for stroke in micro.iter_mut().take(micro_count) {
            let side = rng.sign();
            *stroke = MicroStroke {
                offset: side * trail_half_width * rng.range(0.30, 0.96),
                start: rng.range(0.02, 0.28),
                end: rng.range(0.64, 0.99),
                bend: rng.range(-0.016, 0.016) * length,
                ragged: rng.range(0.55, 1.9),
                width: rng.range(0.55, 1.35),
                seed: rng.next_u32(),
            };
        }

        let splash_count = SPLASH_MIN + rng.index(SPLASH_MAX - SPLASH_MIN + 1);
        let drip_count = DRIP_MIN + rng.index(DRIP_MAX - DRIP_MIN + 1);
        let mut particles = [BloodParticle::EMPTY; MAX_BLOOD_PARTICLES];
        let mut cursor = 0_usize;

        for index in 0..drip_count {
            let spread = (index as f32 + rng.range(0.15, 0.85)) / drip_count as f32;
            particles[cursor] = BloodParticle {
                fraction: BloodFraction::Drip,
                spawn: (0.12 + 0.76 * spread).clamp(0.06, 0.94),
                offset: rng.range(-0.32, 0.32) * trail_half_width,
                jitter: rng.range(0.02, 0.10),
                along: 0.0,
                across: 0.0,
                lift: 0.0,
                radius: rng.range(2.4, 4.2),
                color: if rng.unit() < 0.62 {
                    SPLAT_BURGUNDY
                } else {
                    SPLAT_DEEP
                },
                drag: 1.0,
                gravity: 0.0,
                life: rng.range(0.80, 0.92),
                slide: rng.range(12.0, 25.0),
                slide_time: rng.range(0.36, 0.56),
                phase: rng.range(0.0, TAU),
            };
            cursor += 1;
        }

        for _ in 0..splash_count {
            let side = rng.sign();
            let size_roll = rng.unit();
            let radius = if size_roll < 0.68 {
                rng.range(0.8, 2.0)
            } else if size_roll < 0.93 {
                rng.range(2.0, 3.2)
            } else {
                rng.range(3.2, 4.6)
            };
            particles[cursor] = BloodParticle {
                fraction: BloodFraction::Splash,
                spawn: rng.range(0.03, 0.97),
                offset: rng.range(-0.35, 0.35) * trail_half_width,
                jitter: rng.range(0.01, 0.08),
                along: rng.range(-0.10, 0.36) * diag,
                across: side * rng.range(0.04, 0.36).powf(1.5) * diag,
                lift: rng.range(0.01, 0.12) * diag,
                radius,
                color: if rng.unit() < 0.66 {
                    SPLAT_DEEP
                } else {
                    SPLAT_BURGUNDY
                },
                drag: rng.range(2.4, 5.2),
                gravity: rng.range(0.55, 0.95) * diag,
                life: rng.range(0.26, 0.56),
                slide: 0.0,
                slide_time: 0.0,
                phase: rng.range(0.0, TAU),
            };
            cursor += 1;
        }

        Self {
            seed,
            ctrl,
            length,
            sweep_time,
            delay,
            trail_half_width,
            micro_count,
            micro,
            particles,
            particle_count: cursor,
        }
    }
}

/// Строит текстурированную ленту вдоль участка дуги `0..head`: три ряда
/// вершин (кромка — середина — кромка), UV меняется вдоль кривой, ширина
/// сужается в иглу на концах и органически дрожит.
#[allow(clippy::too_many_arguments)]
fn add_ribbon(
    mesh: &mut Mesh,
    ctrl: &[Pos2; 3],
    head: f32,
    segments: usize,
    half_width: f32,
    needle_power: f32,
    wobble: f32,
    seed: u32,
    center_color: &dyn Fn(f32) -> Color32,
    edge_color: &dyn Fn(f32) -> Color32,
) {
    let head = head.clamp(0.0, 1.0);
    let mut previous: Option<u32> = None;
    for i in 0..=segments {
        let local = i as f32 / segments as f32;
        let t = head * local;
        let (mut center, _tangent, normal) = bezier_frame(ctrl, t);
        if wobble > 0.0 {
            let n = value_noise(t * 13.0 + 3.1, 1.7, seed) * 0.65
                + value_noise(t * 5.5 + 8.2, 4.4, seed ^ 0x77) * 0.35
                - 0.5;
            center += normal * (n * 2.0 * wobble);
        }
        let needle = (PI * local).sin().clamp(0.0, 1.0).powf(needle_power);
        let width_mod = if wobble > 0.0 {
            0.55 + 0.85 * value_noise(t * 11.0 + 1.9, 6.1, seed ^ 0x33)
        } else {
            1.0
        };
        let hw = half_width * needle * width_mod;
        let base = mesh.vertices.len() as u32;
        let center_col = center_color(local);
        let edge_col = edge_color(local);
        mesh.vertices.push(Vertex {
            pos: center - normal * hw,
            uv: pos2(t, 0.0),
            color: edge_col,
        });
        mesh.vertices.push(Vertex {
            pos: center,
            uv: pos2(t, 0.5),
            color: center_col,
        });
        mesh.vertices.push(Vertex {
            pos: center + normal * hw,
            uv: pos2(t, 1.0),
            color: edge_col,
        });
        if let Some(prev) = previous {
            mesh.add_triangle(prev, prev + 1, base);
            mesh.add_triangle(prev + 1, base + 1, base);
            mesh.add_triangle(prev + 1, prev + 2, base + 1);
            mesh.add_triangle(prev + 2, base + 2, base + 1);
        }
        previous = Some(base);
    }
}

/// Два приглушённых слоя дуги: широкий карминно-гранатовый шлейф и тонкая
/// тускло-розовая нить лезвия вдоль той же кривой Безье.
fn paint_slash_ribbons(
    painter: &Painter,
    params: &CutParams,
    textures: &SlashTextures,
    head: f32,
    deep_alpha: f32,
    thread_alpha: f32,
) {
    if head > 0.002 && deep_alpha > 0.002 {
        let mut mesh = Mesh::with_texture(textures.glow.id());
        let center = |local: f32| {
            let profile = 0.48 + 0.52 * smoothstep(0.0, 0.40, local);
            let tail = 1.0 - 0.42 * smoothstep(0.70, 1.0, local);
            fade(
                CUT_GARNET,
                (0.67 * profile * tail * deep_alpha).clamp(0.0, 1.0),
            )
        };
        let edge = |local: f32| {
            let profile = 0.40 + 0.60 * smoothstep(0.0, 0.48, local);
            let tail = 1.0 - 0.55 * smoothstep(0.68, 1.0, local);
            fade(
                CUT_CARMINE,
                (0.50 * profile * tail * deep_alpha).clamp(0.0, 1.0),
            )
        };
        add_ribbon(
            &mut mesh,
            &params.ctrl,
            head,
            34,
            params.trail_half_width,
            0.80,
            params.trail_half_width * 0.42,
            params.seed ^ 0x51A7,
            &center,
            &edge,
        );
        painter.add(Shape::mesh(mesh));
    }
    if head > 0.002 && thread_alpha > 0.002 {
        let mut mesh = Mesh::with_texture(textures.glow.id());
        let hw = (params.trail_half_width * 0.11).clamp(0.85, 2.6);
        let center = |local: f32| {
            let alpha = (0.40 + 0.16 * smoothstep(0.0, 0.55, local)) * thread_alpha;
            fade(CUT_THREAD, alpha.clamp(0.0, 1.0))
        };
        let edge = |local: f32| {
            let alpha = (0.22 + 0.10 * smoothstep(0.0, 0.55, local)) * thread_alpha;
            fade(CUT_THREAD, alpha.clamp(0.0, 1.0))
        };
        add_ribbon(
            &mut mesh,
            &params.ctrl,
            head,
            34,
            hw,
            0.92,
            hw * 0.6,
            params.seed ^ 0x7EAD,
            &center,
            &edge,
        );
        painter.add(Shape::mesh(mesh));
    }
}

/// 1–2 тонких параллельных росчерка с зазубринами: видны только на той
/// части дуги, которую лезвие уже прошло (`head`).
fn paint_micro_strokes(painter: &Painter, params: &CutParams, head: f32, alpha: f32) {
    if alpha <= 0.002 || head <= 0.002 {
        return;
    }
    for stroke in params.micro.iter().take(params.micro_count) {
        let visible_end = stroke.end.min(head);
        if visible_end <= stroke.start + 0.012 {
            continue;
        }
        let steps = (((visible_end - stroke.start) * 54.0).ceil() as usize).max(4);
        let mut prev: Option<Pos2> = None;
        for i in 0..=steps {
            let local = i as f32 / steps as f32;
            let t = stroke.start + (visible_end - stroke.start) * local;
            let (point, _tangent, normal) = bezier_frame(&params.ctrl, t);
            let bow = (PI * local).sin() * stroke.bend;
            let ragged = (value_noise(
                t * 93.0 + 3.0,
                stroke.seed as f32 * 0.000_13,
                stroke.seed & 0xFFFF,
            ) - 0.5)
                * 2.0
                * stroke.ragged;
            let notch = if i % 5 == 2 {
                -stroke.ragged * 0.9
            } else {
                0.0
            };
            let current = point + normal * (stroke.offset + bow + ragged + notch);
            if let Some(prev) = prev {
                let taper = (PI * local).sin().clamp(0.0, 1.0).powf(0.55);
                let ends = (1.0 - 0.55 * smoothstep(0.84, 1.0, local))
                    * (0.55 + 0.45 * smoothstep(0.0, 0.08, local));
                let grain = 0.75 + 0.25 * value_noise(t * 46.0, 2.0, stroke.seed.wrapping_add(71));
                let color = if i % 3 == 0 { CUT_GARNET } else { CUT_CARMINE };
                let a = (alpha * (0.32 + 0.34 * taper) * ends * grain).clamp(0.0, 1.0);
                painter.line_segment(
                    [prev, current],
                    Stroke::new(stroke.width * (0.55 + 0.45 * taper), fade(color, a)),
                );
            }
            prev = Some(current);
        }
    }
}

/// Тлеющий след разреза: узкая неровная полоса от кармина к гранату,
/// которая остывает и растворяется за `duration` секунд.
fn paint_scar(
    painter: &Painter,
    params: &CutParams,
    textures: &SlashTextures,
    age: f32,
    duration: f32,
    alpha_mul: f32,
) {
    if age <= 0.0 || age >= duration || alpha_mul <= 0.002 {
        return;
    }
    let cool = (age / duration).clamp(0.0, 1.0);
    let presence = (1.0 - smoothstep(0.28, 1.0, cool)) * smoothstep(0.0, 0.06, cool);
    let heat = (1.0 - cool).powf(1.2);
    if presence * alpha_mul <= 0.002 {
        return;
    }
    let center_rgb = mix_rgb(CUT_CARMINE, CUT_GARNET, heat);
    let center = |_local: f32| {
        fade(
            center_rgb,
            (presence * alpha_mul * (0.34 + 0.24 * heat)).clamp(0.0, 1.0),
        )
    };
    let edge = |_local: f32| {
        fade(
            CUT_CARMINE,
            (presence * alpha_mul * (0.22 + 0.12 * heat)).clamp(0.0, 1.0),
        )
    };
    let half_width = (params.trail_half_width * 0.15).clamp(0.8, 3.2);
    let mut mesh = Mesh::with_texture(textures.glow.id());
    add_ribbon(
        &mut mesh,
        &params.ctrl,
        1.0,
        34,
        half_width,
        0.55,
        half_width * 1.9,
        params.seed ^ 0x5CA7,
        &center,
        &edge,
    );
    painter.add(Shape::mesh(mesh));
}

/// Пульс тёмно-красной виньетки в момент пика удара.
fn vignette_pulse(elapsed: f32) -> f32 {
    if !(0.03..=0.34).contains(&elapsed) {
        return 0.0;
    }
    if elapsed < 0.09 {
        smoothstep(0.03, 0.09, elapsed)
    } else {
        1.0 - smoothstep(0.09, 0.34, elapsed)
    }
}

fn add_vignette_band(mesh: &mut Mesh, a: Pos2, b: Pos2, c: Pos2, d: Pos2, outer: Color32) {
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(a, outer);
    mesh.colored_vertex(b, outer);
    mesh.colored_vertex(c, Color32::TRANSPARENT);
    mesh.colored_vertex(d, Color32::TRANSPARENT);
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

/// Градиентная виньетка по краям `rect`: плотный тёмный край плавно
/// растворяется к прозрачному центру области действия.
fn paint_vignette(painter: &Painter, rect: Rect, thickness: f32, outer: Color32) {
    if outer.a() == 0 || rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let thickness = thickness.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let inner = rect.shrink(thickness);
    let mut mesh = Mesh::default();
    add_vignette_band(
        &mut mesh,
        rect.left_top(),
        rect.right_top(),
        inner.right_top(),
        inner.left_top(),
        outer,
    );
    add_vignette_band(
        &mut mesh,
        rect.right_top(),
        rect.right_bottom(),
        inner.right_bottom(),
        inner.right_top(),
        outer,
    );
    add_vignette_band(
        &mut mesh,
        rect.right_bottom(),
        rect.left_bottom(),
        inner.left_bottom(),
        inner.right_bottom(),
        outer,
    );
    add_vignette_band(
        &mut mesh,
        rect.left_bottom(),
        rect.left_top(),
        inner.left_top(),
        inner.left_bottom(),
        outer,
    );
    painter.add(Shape::mesh(mesh));
}

/// Упругая микро-отдача контента в момент пика удара: затухающая
/// гармоника с амплитудой 1.5–3 px.
pub fn impact_shake(elapsed: f32) -> Vec2 {
    if !(0.05..=0.20).contains(&elapsed) {
        return Vec2::ZERO;
    }
    let t = ((elapsed - 0.05) / 0.15).clamp(0.0, 1.0);
    let window = 1.0 - smoothstep(0.80, 1.0, t);
    let amplitude = (1.5 + 1.5 * (1.0 - t)) * window;
    let theta = t * TAU * 2.25;
    let dir = vec2(theta.cos(), 0.55 * (theta * 1.27 + 0.6).sin());
    let norm = (1.0_f32 + 0.55 * 0.55).sqrt();
    (dir / norm) * amplitude
}

/// Длительность лёгкого импульса рабочей области при смене вкладки.
pub const TAB_SHAKE_SECONDS: f32 = 0.10;

/// Мягкая отдача CentralPanel при запуске сканера: не более 2 px, с плавным
/// затуханием ровно к 0.10 с. Направление детерминировано seed перехода.
pub fn tab_impact_shake(elapsed: f32, seed: u32) -> Vec2 {
    if !(0.0..TAB_SHAKE_SECONDS).contains(&elapsed) {
        return Vec2::ZERO;
    }
    let p = (elapsed / TAB_SHAKE_SECONDS).clamp(0.0, 1.0);
    let mut rng = CutRng::new(seed ^ 0x7A8B_9C0D);
    let angle = rng.range(0.0, TAU);
    let dir = vec2(angle.cos(), angle.sin());
    let decay = (1.0 - p).powi(2);
    let wobble = 0.78 + 0.22 * (p * TAU * 1.5).cos();
    dir * (2.0 * decay * wobble)
}

/// Вертикальная координата лазерной линии в момент `elapsed`.
/// `None` за пределами 0.18-секундного окна: после него эффект не существует.
pub fn scanner_sweep_y(rect: Rect, elapsed: f32) -> Option<f32> {
    if !(0.0..SCANNER_SWEEP_SECONDS).contains(&elapsed) {
        return None;
    }
    let progress = ease_out_cubic(elapsed / SCANNER_SWEEP_SECONDS);
    Some(rect.top() + rect.height() * progress)
}

/// Непрозрачность затемняющей вуали, которая проявляет контент новой вкладки
/// за 0.12 с. После этого значения вуаль не рисуется вовсе.
pub fn tab_content_fade_alpha(elapsed: f32) -> f32 {
    if !(0.0..TAB_CONTENT_FADE_SECONDS).contains(&elapsed) {
        return 0.0;
    }
    (1.0 - ease_out_cubic(elapsed / TAB_CONTENT_FADE_SECONDS)) * 0.36
}

/// Чистый Cyber-Scanner: тонкая алая линия проходит CentralPanel сверху вниз,
/// оставляя за собой короткий градиентный след и боковые засечки. Широких
/// треугольников, брызг и лент здесь нет. Вне окна 0.18 с не рисует ничего.
pub fn paint_cyber_scanner(painter: &Painter, rect: Rect, elapsed: f32) {
    let Some(y) = scanner_sweep_y(rect, elapsed) else {
        return;
    };
    let clip = rect.intersect(painter.clip_rect());
    if clip.width() <= 2.0 || clip.height() <= 2.0 {
        return;
    }
    let painter = painter.with_clip_rect(clip);
    let fade = tab_content_fade_alpha(elapsed);
    if fade > 0.0 {
        painter.rect_filled(
            clip,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(11, 11, 13, (fade * 255.0).round() as u8),
        );
    }
    // Шесть полос по 3 px образуют 18-пиксельный шлейф с alpha 7…45.
    for layer in 0..6 {
        let bottom = y - layer as f32 * 3.0;
        let top = bottom - 3.0;
        if bottom <= clip.top() {
            continue;
        }
        let band = Rect::from_min_max(
            pos2(clip.left(), top.max(clip.top())),
            pos2(clip.right(), bottom.min(clip.bottom())),
        );
        if band.height() > 0.0 {
            let alpha = ((layer as f32 + 1.0) / 6.0 * 45.0).round() as u8;
            painter.rect_filled(
                band,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(245, 34, 52, alpha),
            );
        }
    }
    let beam = Rect::from_min_max(pos2(clip.left(), y - 0.75), pos2(clip.right(), y + 0.75));
    painter.rect_filled(
        beam,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(245, 34, 52, 255),
    );
    let tick_stroke = Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(245, 34, 52, 255));
    for x in [clip.left() + 0.75, clip.right() - 0.75] {
        painter.line_segment([pos2(x, y - 2.0), pos2(x, y + 2.0)], tick_stroke);
    }
}

/// Сдвигает только уже нарисованные шейпы CentralPanel: верхняя шапка и
/// боковые панели остаются неподвижными. После исчезновения импульса
/// трансформация не применяется вовсе, поэтому idle-нагрузки нет.
pub fn apply_tab_content_shake(ctx: &egui::Context, central: Rect, elapsed: f32, seed: u32) {
    let offset = tab_impact_shake(elapsed, seed);
    if offset.length_sq() < 0.0004 {
        return;
    }
    ctx.graphics_mut(|layers| {
        let Some(list) = layers.get_mut(LayerId::background()) else {
            return;
        };
        let targets: Vec<usize> = list
            .all_entries()
            .enumerate()
            .filter(|(_, clipped)| central.contains(clipped.clip_rect.center()))
            .map(|(index, _)| index)
            .collect();
        for index in targets {
            list.mutate_shape(egui::layers::ShapeIdx(index), |clipped| {
                clipped.shape.translate(offset);
            });
        }
    });
}

/// Сдвигает уже нарисованные фигуры фонового слоя на кадр удара. Трансформация
/// действует только на этот кадр и не меняет вёрстку или логику интерфейса.
fn apply_content_shake(painter: &Painter, rect: Rect, elapsed: f32) {
    let offset = impact_shake(elapsed);
    let strength = offset.length();
    if strength < 0.05 {
        return;
    }
    let scale = 1.0 + 0.0035 * (strength / 3.0);
    let center = rect.center();
    let translation = center.to_vec2() * (1.0 - scale) + offset;
    painter
        .ctx()
        .transform_layer_shapes(LayerId::background(), TSTransform::new(translation, scale));
}

// ---------------------------------------------------------------------------
// Брызги разреза: мягкие текстурированные точки и вязкие сползающие капли
// ---------------------------------------------------------------------------

/// Рисует все частицы разреза в момент `elapsed` секунды от старта эффекта.
#[allow(clippy::too_many_arguments)]
fn paint_particles(
    painter: &Painter,
    params: &CutParams,
    rect: Rect,
    elapsed: f32,
    total: f32,
    alpha_mul: f32,
    textures: &SlashTextures,
) {
    if elapsed <= 0.0
        || elapsed >= total
        || alpha_mul <= 0.002
        || params.sweep_time <= 0.0
        || params.length <= 1.0
    {
        return;
    }
    let scale = (rect.height() / 560.0).clamp(0.55, 1.15);
    let texture = textures.droplet.id();
    for particle in &params.particles[..params.particle_count] {
        // Частица рождается, когда головная часть лезвия прошла её точку
        // на дуге (обратная функция ease-out-expo), плюс случайная задержка.
        let passed = expo_pass_time(particle.spawn, params.sweep_time);
        let birth = (params.delay + passed + particle.jitter).max(params.delay + 0.03);
        let age = elapsed - birth;
        if age <= 0.0 {
            continue;
        }
        let life = particle.life.min((total - birth).max(0.05));
        if age >= life {
            continue;
        }
        let u = (age / life).clamp(0.0, 1.0);
        let (base, tangent, normal) = bezier_frame(&params.ctrl, particle.spawn);
        let anchor = base + normal * particle.offset;
        let radius = particle.radius * scale;

        if particle.fraction == BloodFraction::Drip {
            let slide_t = (age / particle.slide_time.max(0.05)).clamp(0.0, 1.0);
            let slide = ease_in_out_cubic(slide_t);
            let drop_pos = anchor + vec2(0.0, particle.slide * slide);
            let alpha = alpha_mul * smoothstep(0.0, 0.04, u) * (1.0 - smoothstep(0.55, 1.0, u));
            if alpha <= 0.003 {
                continue;
            }
            let fall = drop_pos - anchor;
            // Вязкий затухающий след от точки разреза до сползающей капли.
            if fall.length() > 0.8 {
                let trail_alpha = alpha * (0.36 + 0.22 * slide_t);
                let trail_w = radius * (0.38 + 0.14 * slide);
                let center = anchor + fall * 0.5;
                paint_textured_quad(
                    painter,
                    texture,
                    center,
                    vec2(0.0, 1.0),
                    fall.length() * 0.5,
                    trail_w,
                    fade(particle.color, trail_alpha.clamp(0.0, 1.0)),
                );
                paint_textured_quad(
                    painter,
                    texture,
                    center,
                    vec2(0.0, 1.0),
                    fall.length() * 0.5,
                    trail_w * 0.4,
                    fade(particle.color, (trail_alpha * 0.8).clamp(0.0, 1.0)),
                );
            }
            let stretch = 1.05 + 0.42 * smoothstep(0.05, 0.65, slide_t);
            paint_textured_quad(
                painter,
                texture,
                drop_pos,
                vec2(0.0, 1.0),
                radius * stretch,
                radius,
                fade(particle.color, alpha.clamp(0.0, 1.0)),
            );
            paint_textured_quad(
                painter,
                texture,
                drop_pos,
                vec2(0.0, 1.0),
                radius * stretch * 0.55,
                radius * 0.52,
                fade(particle.color, (alpha * 0.55).clamp(0.0, 1.0)),
            );
            continue;
        }

        // Баллистика с линейным сопротивлением: v(t)=v0·e^(−kt)+g/k·(1−e^(−kt)).
        let drag = particle.drag.max(0.2);
        let decay = (-drag * age).exp();
        let travel = (1.0 - decay) / drag;
        let gravity = particle.gravity.max(0.0);
        let v0 = tangent * particle.along + normal * particle.across + vec2(0.0, -particle.lift);
        let mut pos = pos2(
            anchor.x + v0.x * travel,
            anchor.y + v0.y * travel + (gravity / drag) * (age - travel),
        );
        if radius < 1.3 {
            // Самые мелкие точки слегка дрейфуют, как аэрозоль.
            let drift = 1.6 * scale * (0.35 + 0.65 * u);
            pos += vec2(
                (age * 2.1 + particle.phase).sin() * drift,
                (age * 1.7 + particle.phase * 1.6).cos() * drift * 0.7,
            );
        }
        let velocity = vec2(
            v0.x * decay,
            v0.y * decay + (gravity / drag) * (1.0 - decay),
        );
        let alpha = alpha_mul * smoothstep(0.0, 0.055, u) * (1.0 - smoothstep(0.50, 1.0, u));
        if alpha <= 0.003 {
            continue;
        }
        let speed = velocity.length();
        let direction = if speed > 6.0 {
            velocity / speed
        } else {
            vec2(0.0, 1.0)
        };
        let current = radius * (0.84 + 0.16 * smoothstep(0.0, 0.14, u));
        let stretch = (1.0 + speed * 0.0014).clamp(1.0, 2.7);
        paint_textured_quad(
            painter,
            texture,
            pos,
            direction,
            current * stretch,
            current,
            fade(particle.color, alpha.clamp(0.0, 1.0)),
        );
        // Более тёмное плотное ядро поверх — текстурный, не плоский край.
        paint_textured_quad(
            painter,
            texture,
            pos,
            direction,
            current * stretch * 0.56,
            current * 0.54,
            fade(SPLAT_DEEP, (alpha * 0.42).clamp(0.0, 1.0)),
        );
    }
}

/// Текстурированный квад, вытянутый вдоль `direction`: мягкая капля или
/// мазок, который поворачивается по вектору скорости частицы.
#[allow(clippy::too_many_arguments)]
fn paint_textured_quad(
    painter: &Painter,
    texture: TextureId,
    center: Pos2,
    direction: Vec2,
    half_len: f32,
    half_w: f32,
    color: Color32,
) {
    if half_len <= 0.02 || half_w <= 0.02 || color.a() == 0 {
        return;
    }
    let len = direction.length();
    let dir = if len > 1e-4 {
        direction / len
    } else {
        vec2(0.0, 1.0)
    };
    let perp = vec2(-dir.y, dir.x);
    let along = dir * half_len;
    let across = perp * half_w;
    let mut mesh = Mesh::with_texture(texture);
    mesh.vertices = vec![
        Vertex {
            pos: center - along - across,
            uv: pos2(0.0, 0.0),
            color,
        },
        Vertex {
            pos: center + along - across,
            uv: pos2(1.0, 0.0),
            color,
        },
        Vertex {
            pos: center + along + across,
            uv: pos2(1.0, 1.0),
            color,
        },
        Vertex {
            pos: center - along + across,
            uv: pos2(0.0, 1.0),
            color,
        },
    ];
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    painter.add(Shape::mesh(mesh));
}

/// Крупный сигил на экране сканирования: пульсирующая пентаграмма в двух
/// вращающихся в противоположные стороны кольцах с геометрическими засечками.
pub fn paint_scan_sigil(painter: &Painter, rect: Rect, time: f32) {
    if rect.width() < 2.0 || rect.height() < 2.0 {
        return;
    }
    let center = rect.center();
    let side = rect.width().min(rect.height()).max(1.0);
    let time = time.rem_euclid(240.0);
    let pulse = 0.5 + 0.5 * (time * 2.35).sin();
    let glow = 0.32 + 0.68 * pulse;

    let r_out = side * 0.435;
    let r_in = side * 0.365;
    let r_pent = side * 0.292;
    let outer_angle = time * 0.30;
    let inner_angle = -time * 0.49;
    let pent_angle = -std::f32::consts::FRAC_PI_2 + time * 0.16;

    // Пульсирующее кровавое свечение: несколько полупрозрачных колец-ореолов.
    for (scale, width, alpha) in [
        (0.82, side * 0.17, 0.032),
        (0.96, side * 0.10, 0.052),
        (1.10, side * 0.055, 0.036),
    ] {
        painter.circle_stroke(
            center,
            r_out * scale,
            Stroke::new(width, blood(alpha * glow)),
        );
    }
    painter.circle_filled(center, r_pent * 1.12, blood(0.025 + 0.045 * glow));

    // Внешнее кольцо: неподвижная градусная шкала из 36 засечек (шаг 10°).
    painter.circle_stroke(
        center,
        r_out,
        Stroke::new(1.5_f32, blood(0.55 + 0.35 * glow)),
    );
    let outer_ticks = 36;
    for index in 0..outer_ticks {
        let angle = -std::f32::consts::FRAC_PI_2
            + index as f32 * std::f32::consts::TAU / outer_ticks as f32;
        let major = index % 3 == 0;
        let medium = index % 3 != 0;
        let length = if major {
            side * 0.040
        } else if medium {
            side * 0.027
        } else {
            side * 0.016
        };
        let width: f32 = if major { 1.8 } else { 1.0 };
        let alpha = if major {
            0.95
        } else if medium {
            0.56
        } else {
            0.34
        };
        painter.line_segment(
            [
                polar(center, r_out - length, angle),
                polar(center, r_out, angle),
            ],
            Stroke::new(width, blood(alpha * (0.65 + 0.35 * glow))),
        );
    }
    // Четыре ромбовидных наконечника на внешнем кольце (медленно дрейфуют).
    for index in 0..4 {
        let angle = std::f32::consts::FRAC_PI_2 * 0.5
            + outer_angle * 0.55
            + index as f32 * std::f32::consts::FRAC_PI_2;
        let node = polar(center, r_out + side * 0.026, angle);
        let tangent = vec2(-angle.sin(), angle.cos());
        let radial = vec2(angle.cos(), angle.sin());
        let long = side * 0.021;
        let short = side * 0.010;
        let diamond = vec![
            node + radial * long,
            node + tangent * short,
            node - radial * long,
            node - tangent * short,
        ];
        painter.add(Shape::convex_polygon(
            diamond,
            blood(0.72 + 0.26 * glow),
            Stroke::NONE,
        ));
    }

    // Два концентрических кольца дуг: вращаются в противоположные стороны
    // с разной угловой скоростью.
    for (radius, segments, span, spin, thickness, alpha) in [
        (r_out * 0.905, 14, 0.16_f32, time * 0.56, 1.6_f32, 0.52_f32),
        (r_in * 0.93, 10, 0.22_f32, -time * 0.84, 2.0_f32, 0.44_f32),
    ] {
        for index in 0..segments {
            let angle = spin + index as f32 * std::f32::consts::TAU / segments as f32;
            let from = polar(center, radius, angle - span * 0.5);
            let mid = polar(center, radius, angle);
            let to = polar(center, radius, angle + span * 0.5);
            let stroke = Stroke::new(thickness, blood(alpha * (0.62 + 0.38 * glow)));
            painter.line_segment([from, mid], stroke);
            painter.line_segment([mid, to], stroke);
        }
    }

    // Внутреннее кольцо вращается в противоположную сторону, засечки — наружу.
    painter.circle_stroke(
        center,
        r_in,
        Stroke::new(1.2_f32, blood(0.50 + 0.34 * glow)),
    );
    let inner_ticks = 24;
    for index in 0..inner_ticks {
        let angle = inner_angle + index as f32 * std::f32::consts::TAU / inner_ticks as f32;
        let major = index % 3 == 0;
        let length = if major { side * 0.031 } else { side * 0.016 };
        let alpha = if major { 0.86 } else { 0.42 };
        painter.line_segment(
            [
                polar(center, r_in, angle),
                polar(center, r_in + length, angle),
            ],
            Stroke::new(
                if major { 1.5_f32 } else { 0.9_f32 },
                blood(alpha * (0.64 + 0.36 * glow)),
            ),
        );
    }

    // Пентаграмма: мягкие светящиеся хорды, поверх — чёткие линии.
    let vertices: Vec<Pos2> = (0..5)
        .map(|index| {
            polar(
                center,
                r_pent,
                pent_angle + index as f32 * std::f32::consts::TAU / 5.0,
            )
        })
        .collect();
    let chords = [[0, 2], [2, 4], [4, 1], [1, 3], [3, 0]];
    for pair in chords {
        painter.add(Shape::convex_polygon(
            vec![center, vertices[pair[0]], vertices[pair[1]]],
            blood(0.022 + 0.045 * glow),
            Stroke::NONE,
        ));
    }
    for pair in chords {
        let [from, to] = [vertices[pair[0]], vertices[pair[1]]];
        painter.line_segment([from, to], Stroke::new(side * 0.040, blood(0.060 * glow)));
        painter.line_segment([from, to], Stroke::new(side * 0.017, blood(0.14 * glow)));
        painter.line_segment([from, to], Stroke::new(2.4_f32, blood(0.78 + 0.22 * glow)));
    }
    for &vertex in &vertices {
        painter.circle_filled(vertex, side * 0.012, blood(0.35 + 0.45 * glow));
        painter.circle_filled(
            vertex,
            side * 0.0055,
            fade(Color32::from_rgb(255, 186, 190), 0.72 + 0.22 * glow),
        );
    }
    painter.circle_stroke(
        center,
        side * 0.032,
        Stroke::new(1.2_f32, blood(0.70 * glow)),
    );
    painter.circle_filled(center, side * 0.011, blood(0.72 + 0.26 * glow));

    // Радиальная волна-импульс: раз в 1.5 секунды расходится от пентаграммы
    // к внешней шкале и плавно гаснет. Две тонкие линии дают мягкий фронт.
    let wave_t = time.rem_euclid(1.5) / 1.5;
    let wave_ease = 1.0 - (1.0 - wave_t).powi(2);
    let wave_start = r_pent * 0.35;
    let wave_end = r_out * 1.12;
    let wave_radius = wave_start + (wave_end - wave_start) * wave_ease;
    let wave_alpha = (1.0 - wave_t).powf(1.7);
    painter.circle_stroke(
        center,
        wave_radius,
        Stroke::new(1.3 + 1.6 * wave_alpha, blood(0.50 * wave_alpha)),
    );
    painter.circle_stroke(
        center,
        (wave_radius - 2.5).max(1.0),
        Stroke::new(0.8_f32, blood(0.20 * wave_alpha)),
    );

    // Медленно кружащие искры вокруг сигила.
    for index in 0..18 {
        let seed = index as f32;
        let f1 = hash01(seed + 1.0);
        let f2 = hash01(seed + 7.3);
        let f3 = hash01(seed + 13.7);
        let f4 = hash01(seed + 21.1);
        let angle = time * (0.055 + 0.10 * f1) + f2 * std::f32::consts::TAU;
        let radius = side * (0.09 + 0.385 * f3) + side * 0.006 * (time * 0.5 + f4 * 6.0).sin();
        let twinkle =
            (0.5 + 0.5 * (time * (0.8 + 1.2 * f4) + f2 * std::f32::consts::TAU).sin()).powi(2);
        painter.circle_filled(
            polar(center, radius, angle),
            0.7 + 1.2 * f1,
            blood((0.08 + 0.48 * twinkle) * glow),
        );
    }
}

/// Диагональный удар клинка при старте сканирования / системной очистки.
/// `seed` — новый для каждого срабатывания (см. `next_cut_seed`): направление,
/// наклон 15°–75°, кривизна Безье, длина полотна, задержка, росчерки и
/// разлёт брызг не повторяются. `elapsed` измеряется от начала перехода.
pub fn paint_scan_cut(painter: &Painter, rect: Rect, elapsed: f32, seed: u32) {
    if !(0.0..SCAN_CUT_SECONDS).contains(&elapsed) || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let params = CutParams::new(rect, seed);
    let local = elapsed - params.delay;
    if local <= 0.0 {
        return;
    }
    let textures = slash_textures(painter.ctx());
    let head = ease_out_expo(local / params.sweep_time);
    let sweep_end = params.delay + params.sweep_time;
    let deep_alpha = 1.0 - smoothstep(sweep_end, sweep_end + 0.34, elapsed);
    let thread_alpha = 1.0 - smoothstep(sweep_end, sweep_end + 0.16, elapsed);
    paint_slash_ribbons(painter, &params, &textures, head, deep_alpha, thread_alpha);
    paint_micro_strokes(painter, &params, head, deep_alpha.max(thread_alpha * 0.72));
    // Тлеющий след разреза на месте пореза (0.45 с после пролёта клинка).
    paint_scar(
        painter,
        &params,
        &textures,
        local - params.sweep_time,
        SCAR_SECONDS,
        1.0,
    );
    // Живые брызги: 25–35 мелких точек и 3–4 вязкие сползающие капли.
    paint_particles(
        painter,
        &params,
        rect,
        elapsed,
        SCAN_CUT_SECONDS,
        1.0,
        &textures,
    );
    // Приглушённая тёмно-карминная виньетка в пик удара.
    let flash = vignette_pulse(local);
    if flash > 0.002 {
        paint_vignette(
            painter,
            rect,
            (rect.height() * 0.20).clamp(24.0, 170.0),
            fade(CUT_CARMINE, (0.46 * flash).clamp(0.0, 1.0)),
        );
    }
    // Лёгкая упругая микро-отдача контента (1.5–3 px по затухающей гармонике).
    apply_content_shake(painter, rect, local);
}

/// Прежний чистый лазерный разрез вкладок, сохранённый для мгновенного
/// отката переключателем `REALISTIC_BLOOD_SLASH`. Вся прежняя анимация
/// сжимается ровно в `TAB_CUT_SECONDS`, поэтому тайминги вкладок не меняются.
#[allow(dead_code)]
pub fn draw_tab_cut_classic(painter: &Painter, rect: Rect, elapsed: f32, seed: u32) {
    if !(0.0..TAB_CUT_SECONDS).contains(&elapsed) {
        return;
    }
    let classic_elapsed = elapsed / TAB_CUT_SECONDS * SCAN_CUT_SECONDS;
    paint_scan_cut(painter, rect, classic_elapsed, seed);
}

/// Короткий зацикленный разрез для маленьких иконок: только дуга-росчерк
/// и параллельные микро-росчерки, без шрама и пула брызг. Геометрия
/// детерминирована прямоугольником, поэтому иконка не мерцает между кадрами.
pub fn paint_blade_slash(painter: &Painter, rect: Rect, slash: f32, alpha: f32) {
    let slash = slash.clamp(0.0, 1.0);
    let alpha = alpha.clamp(0.0, 1.0);
    if slash <= 0.002 || alpha <= 0.002 || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let seed = 0x51A7_C0DE
        ^ rect.left().to_bits()
        ^ rect.top().to_bits().rotate_left(9)
        ^ rect.width().to_bits().rotate_left(17)
        ^ rect.height().to_bits().rotate_left(25);
    let params = CutParams::new(rect, seed);
    let textures = slash_textures(painter.ctx());
    let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    paint_slash_ribbons(&clipped, &params, &textures, slash, alpha, alpha);
    paint_micro_strokes(&clipped, &params, slash, alpha);
}

/// Разрез карточки в окне подтверждения удаления. `rect` — полный
/// (несхлопнутый) прямоугольник карточки; `local` — нормированное время
/// карточки 0…1 (см. `review_card_timing`), `seed` — уникальный для каждой
/// церемонии удаления. Дуга и шрам обрезаются самой карточкой, а брызги
/// рисуются переданным painter'ом (он обрезан областью прокрутки).
pub fn paint_blade_slash_at(
    painter: &Painter,
    rect: Rect,
    slash: f32,
    alpha: f32,
    local: f32,
    seed: u32,
) {
    let slash = slash.clamp(0.0, 1.0);
    let alpha = alpha.clamp(0.0, 1.0);
    let local = local.clamp(0.0, 1.0);
    if slash <= 0.002 || alpha <= 0.002 || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let params = CutParams::for_card(rect, seed);
    let textures = slash_textures(painter.ctx());
    let seconds = local * REVIEW_CARD_SECONDS;
    let sweep_end = params.sweep_time;
    let deep_alpha = alpha * (1.0 - smoothstep(sweep_end * 0.95, sweep_end + 0.30, seconds));
    let thread_alpha = alpha * (1.0 - smoothstep(sweep_end, sweep_end + 0.16, seconds));
    let card_painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    paint_slash_ribbons(
        &card_painter,
        &params,
        &textures,
        slash,
        deep_alpha,
        thread_alpha,
    );
    paint_micro_strokes(
        &card_painter,
        &params,
        slash,
        deep_alpha.max(thread_alpha * 0.72),
    );
    paint_scar(
        &card_painter,
        &params,
        &textures,
        seconds - params.sweep_time,
        SCAR_SECONDS,
        alpha,
    );
    paint_particles(
        painter,
        &params,
        rect,
        seconds,
        REVIEW_CARD_SECONDS,
        alpha,
        &textures,
    );
    let flash = vignette_pulse(seconds);
    if flash > 0.002 {
        paint_vignette(
            painter,
            rect,
            (rect.height() * 0.26).clamp(9.0, 32.0),
            fade(CUT_CARMINE, (0.42 * flash * alpha).clamp(0.0, 1.0)),
        );
    }
}

/// Длительность кинематографичной анимации итогов очистки системы.
pub const SYSTEM_RESULTS_SECONDS: f32 = 2.8;
/// Длительность одного этапа итогов.
pub const SYSTEM_STAGE_SECONDS: f32 = 0.70;
/// Количество этапов итогов.
pub const SYSTEM_STAGE_COUNT: usize = 4;

/// Состояние этапа итогов в момент `elapsed`: (индекс, прозрачность, масштаб).
fn system_stage_state(elapsed: f32) -> (usize, f32, f32) {
    if !(0.0..SYSTEM_RESULTS_SECONDS).contains(&elapsed) {
        return (SYSTEM_STAGE_COUNT, 0.0, 1.0);
    }
    let index = ((elapsed / SYSTEM_STAGE_SECONDS).floor() as usize).min(SYSTEM_STAGE_COUNT - 1);
    let local = (elapsed - index as f32 * SYSTEM_STAGE_SECONDS) / SYSTEM_STAGE_SECONDS;
    let alpha = if local < 0.20 {
        smoothstep(0.0, 0.20, local)
    } else if local > 0.80 {
        1.0 - smoothstep(0.80, 1.0, local)
    } else {
        1.0
    };
    let scale = 0.92 + 0.08 * ease_out_cubic((local / 0.28).clamp(0.0, 1.0));
    (index, alpha, scale)
}

fn matrix_hash(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7feb_352d);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846c_a68b);
    value ^ (value >> 16)
}

/// Рисует фон «Матрицы» в чёрно-красной палитре, текущий этап итогов и
/// нижний прогресс из четырёх сегментов. `stages` — четыре готовых строки.
pub fn paint_system_matrix(
    painter: &Painter,
    rect: Rect,
    elapsed: f32,
    seed: u32,
    stages: &[String; SYSTEM_STAGE_COUNT],
) {
    let clip = rect.intersect(painter.clip_rect());
    if clip.width() <= 1.0 || clip.height() <= 1.0 {
        return;
    }
    let p = painter.with_clip_rect(clip);
    p.rect_filled(clip, egui::CornerRadius::ZERO, Color32::from_rgb(9, 9, 12));

    let glyphs: Vec<char> = "01ABCDEF#%&@$*+=<>/\\|[]{};:^~".chars().collect();
    let cell_w = 14.0_f32;
    let cell_h = 17.0_f32;
    let cols = (rect.width() / cell_w).ceil() as usize;
    let rows = (rect.height() / cell_h).floor() as isize;
    let palette = [
        Color32::from_rgb(0x4A, 0x06, 0x0A),
        Color32::from_rgb(0x6C, 0x0B, 0x10),
        Color32::from_rgb(0x9E, 0x11, 0x18),
    ];
    for column in 0..cols {
        let salt = seed ^ (column as u32).wrapping_mul(0x9E37_79B9);
        let hash = matrix_hash(salt);
        let speed = 0.42 + ((hash & 0xFF) as f32 / 255.0) * 0.48;
        let trail = 5 + ((hash >> 8) & 0x7) as isize;
        let phase = ((hash >> 16) & 0x3FF) as f32 / 1024.0;
        let span = (rows + trail + 6).max(1) as f32;
        let head = (elapsed * speed * 12.0 + phase * span) % span - trail as f32;
        let x = rect.left() + column as f32 * cell_w + cell_w * 0.5;
        if x > rect.right() {
            continue;
        }
        for step in 0..trail {
            let row = head - step as f32;
            if row < 0.0 || row >= rows as f32 {
                continue;
            }
            let row_index = row as i32;
            let falloff = 1.0 - step as f32 / trail as f32;
            let flicker = 0.78 + 0.22 * (elapsed * 1.7 + column as f32 * 0.61).sin().abs();
            let alpha = (falloff.powf(1.5) * 0.86 * flicker).clamp(0.0, 1.0);
            if alpha < 0.02 {
                continue;
            }
            let glyph_index = (matrix_hash(salt ^ (row_index as u32).wrapping_mul(2_654_435_761))
                as usize)
                % glyphs.len();
            let color = if step == 0 {
                Color32::from_rgba_unmultiplied(229, 9, 20, (alpha * 255.0) as u8)
            } else {
                let palette_index = ((step * palette.len() as isize) / trail)
                    .min(palette.len() as isize - 1) as usize;
                let base = palette[palette_index];
                Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), (alpha * 255.0) as u8)
            };
            p.text(
                Pos2::new(x, rect.top() + row_index as f32 * cell_h + cell_h * 0.5),
                egui::Align2::CENTER_CENTER,
                glyphs[glyph_index].to_string(),
                egui::FontId::monospace(11.5),
                color,
            );
        }
    }

    // Затемняющая полоса для контраста крупного текста этапа.
    let center = rect.center();
    let band = Rect::from_center_size(center, egui::vec2(rect.width().min(980.0), 118.0));
    p.rect_filled(
        band,
        egui::CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(9, 9, 12, 205),
    );
    p.rect_filled(
        Rect::from_min_size(band.min, egui::vec2(2.0, band.height())),
        egui::CornerRadius::ZERO,
        blood(0.85),
    );

    let (stage, alpha, scale) = system_stage_state(elapsed);
    if stage < stages.len() && alpha > 0.002 {
        let text_color = Color32::from_rgba_unmultiplied(255, 255, 255, (alpha * 255.0) as u8);
        let font = egui::FontId::monospace((31.0 * scale).clamp(17.0, 36.0));
        let mut galley = p.layout_no_wrap(stages[stage].clone(), font, text_color);
        let max_width = (rect.width() - 48.0).max(120.0);
        if galley.size().x > max_width {
            let font =
                egui::FontId::monospace((max_width / galley.size().x * 31.0 * scale).max(13.0));
            galley = p.layout_no_wrap(stages[stage].clone(), font, text_color);
        }
        let text_pos = center - galley.size() / 2.0 - egui::vec2(0.0, 4.0);
        p.galley(text_pos, galley.clone(), text_color);
        let line_width = (galley.size().x * 0.46 * scale).clamp(30.0, 420.0);
        let line = Rect::from_center_size(
            Pos2::new(center.x, text_pos.y + galley.size().y + 16.0),
            egui::vec2(line_width, 2.0),
        );
        p.rect_filled(
            line,
            egui::CornerRadius::same(1),
            Color32::from_rgba_unmultiplied(229, 9, 20, (alpha * 235.0) as u8),
        );
    }

    // Верхние технические подписи и нижний прогресс из четырёх сегментов.
    let mono_small = egui::FontId::monospace(9.5);
    p.text(
        Pos2::new(rect.left() + 18.0, rect.top() + 18.0),
        egui::Align2::LEFT_CENTER,
        "СИСТЕМА // ОТЧЁТ ОБ ОЧИСТКЕ",
        mono_small.clone(),
        Color32::from_rgb(126, 86, 92),
    );
    p.text(
        Pos2::new(rect.right() - 18.0, rect.top() + 18.0),
        egui::Align2::RIGHT_CENTER,
        format!("СЕАНС 0x{seed:04X}"),
        mono_small,
        Color32::from_rgb(126, 86, 92),
    );

    let progress = (elapsed / SYSTEM_RESULTS_SECONDS).clamp(0.0, 1.0);
    let total_w = 248.0_f32;
    let gap = 6.0_f32;
    let seg_w = (total_w - gap * 3.0) / 4.0;
    let seg_y = rect.bottom() - 30.0;
    let seg_x0 = center.x - total_w / 2.0;
    for index in 0..SYSTEM_STAGE_COUNT {
        let seg = Rect::from_min_size(
            Pos2::new(seg_x0 + index as f32 * (seg_w + gap), seg_y),
            egui::vec2(seg_w, 3.0),
        );
        p.rect_filled(
            seg,
            egui::CornerRadius::same(1),
            Color32::from_rgb(42, 18, 22),
        );
        let local = (progress * 4.0 - index as f32).clamp(0.0, 1.0);
        if local > 0.0 {
            let filled =
                Rect::from_min_size(seg.min, egui::vec2(seg.width() * local, seg.height()));
            p.rect_filled(filled, egui::CornerRadius::same(1), blood(0.95));
        }
    }
    p.text(
        Pos2::new(center.x, rect.bottom() - 15.0),
        egui::Align2::CENTER_CENTER,
        "КЛИК — ПРОПУСТИТЬ АНИМАЦИЮ",
        egui::FontId::proportional(8.8),
        Color32::from_rgb(118, 70, 76),
    );
}

#[derive(Clone, Copy)]
struct RadarMotionState {
    angle: f32,
    velocity: f32,
    energy: f32,
    last_time: f64,
}

/// Плавно разгоняет и останавливает вращение радара инспектора.
/// Возвращает угол поворота звезды и сглаженную интенсивность свечения.
pub fn radar_motion(ctx: &egui::Context, is_scanning: bool) -> (f32, f32) {
    let now = ctx.input(|input| input.time);
    let id = egui::Id::new("vd_radar_motion_state");
    let mut state = ctx
        .data(|data| data.get_temp::<RadarMotionState>(id))
        .unwrap_or(RadarMotionState {
            angle: 0.0,
            velocity: 0.0,
            energy: 0.0,
            last_time: now,
        });
    let dt = (now - state.last_time).clamp(0.0, 0.05) as f32;
    state.last_time = now;
    let target_speed = if is_scanning { 2.4 } else { 0.0 };
    let target_energy = if is_scanning { 1.0 } else { 0.0 };
    state.velocity += (target_speed - state.velocity) * (1.0 - (-dt * 9.0).exp());
    state.energy += (target_energy - state.energy) * (1.0 - (-dt * 5.5).exp());
    if !is_scanning && state.velocity.abs() < 0.004 {
        state.velocity = 0.0;
    }
    if !is_scanning && state.energy < 0.004 {
        state.energy = 0.0;
    }
    state.angle = (state.angle + state.velocity * dt).rem_euclid(TAU);
    ctx.data_mut(|data| data.insert_temp(id, state));
    if is_scanning || state.velocity.abs() > 0.004 || state.energy > 0.004 {
        ctx.request_repaint();
    }
    (state.angle, state.energy)
}

/// Векторные глифы кнопок безрамочного окна.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowGlyph {
    Tray,
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Рисует тонкий красный контурный глиф окна шириной 1.3 px.
pub fn paint_window_glyph(painter: &Painter, rect: Rect, glyph: WindowGlyph, color: Color32) {
    let stroke = Stroke::new(1.4_f32, color);
    // Полупиксельная привязка сохраняет тонкие линии чёткими при 100% масштабе.
    let center = pos2(rect.center().x.round() + 0.5, rect.center().y.round() + 0.5);
    match glyph {
        WindowGlyph::Tray => {
            let tip = center + vec2(0.0, 0.5);
            painter.line_segment([center + vec2(0.0, -7.0), tip], stroke);
            painter.add(Shape::line(
                vec![center + vec2(-4.0, -3.5), tip, center + vec2(4.0, -3.5)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![
                    center + vec2(-7.0, 3.0),
                    center + vec2(-7.0, 7.0),
                    center + vec2(7.0, 7.0),
                    center + vec2(7.0, 3.0),
                ],
                stroke,
            ));
        }
        WindowGlyph::Minimize => {
            painter.line_segment([center + vec2(-6.0, 0.0), center + vec2(6.0, 0.0)], stroke);
        }
        WindowGlyph::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(center, vec2(12.0, 12.0)),
                CornerRadius::ZERO,
                stroke,
                StrokeKind::Inside,
            );
        }
        WindowGlyph::Restore => {
            for offset in [vec2(-2.0, -2.0), vec2(2.0, 2.0)] {
                painter.rect_stroke(
                    Rect::from_center_size(center + offset, vec2(10.0, 10.0)),
                    CornerRadius::ZERO,
                    stroke,
                    StrokeKind::Inside,
                );
            }
        }
        WindowGlyph::Close => {
            for (start, end) in [
                (vec2(-5.5, -5.5), vec2(5.5, 5.5)),
                (vec2(5.5, -5.5), vec2(-5.5, 5.5)),
            ] {
                painter.line_segment([center + start, center + end], stroke);
            }
        }
    }
}

/// Оверлей подтверждения выбора папки: тонкое тёмное стекло с угловыми
/// ретикулами, папка-хайрлайн 56 × 42 px, имя выбранной папки и
/// микро-подпись «ПАПКА ВЫБРАНА». Живёт 0.85 с по монотонному `Instant`,
/// запущенному уже после возврата системного диалога.
#[derive(Clone, Debug)]
pub struct FolderPickAnimation {
    pub started: Instant,
    pub folder: PathBuf,
}

impl FolderPickAnimation {
    pub fn new(folder: PathBuf, started: Instant) -> Self {
        Self { started, folder }
    }

    /// Монотонное время с момента возврата `pick_folder`.
    pub fn elapsed(&self) -> f32 {
        self.started.elapsed().as_secs_f32()
    }

    pub fn is_active(&self) -> bool {
        self.elapsed() < FOLDER_PICK_SECONDS
    }

    /// Огибающая прозрачности: мягкий ease-in 0.00–0.16 с, короткий пик
    /// 0.16–0.32 с и длинное шелковистое затухание 0.32–0.85 с.
    fn envelope(elapsed: f32) -> f32 {
        smoothstep(0.0, 0.16, elapsed) * (1.0 - smoothstep(0.32, FOLDER_PICK_SECONDS, elapsed))
    }

    /// Дополнительный всплеск на вершине пика: подсвечивает кромку папки и
    /// ретикулы, не утяжеляя заливку.
    fn peak(elapsed: f32) -> f32 {
        smoothstep(0.09, 0.17, elapsed) * (1.0 - smoothstep(0.21, 0.34, elapsed))
    }

    /// Имя папки; для корней диска (без `file_name`) — полный путь.
    fn folder_name(&self) -> String {
        self.folder
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.folder.display().to_string())
    }

    /// Размер подложки-пилюли в пределах рабочей области.
    pub fn panel_size(workspace: Rect) -> Vec2 {
        vec2((workspace.width() - 48.0).clamp(300.0, 420.0), 180.0)
    }

    pub fn paint(&self, painter: &Painter, panel: Rect) {
        let elapsed = self.elapsed();
        let alpha = Self::envelope(elapsed);
        if alpha <= 0.002 {
            return;
        }
        let center = panel.center();
        let flash = Self::peak(elapsed);
        let glow_color = Color32::from_rgb(150, 18, 28);
        let folder_red = Color32::from_rgb(215, 38, 52);

        // Сдержанное свечение: несколько едва заметных расширений подложки.
        for layer in 0..3 {
            let expand = 3.0 + layer as f32 * 5.0;
            let glow = alpha * (0.050 - layer as f32 * 0.013) * (0.65 + 0.35 * flash);
            painter.rect_filled(
                panel.expand(expand),
                CornerRadius::same(7 + layer * 3),
                fade(glow_color, glow),
            );
        }
        // Тонкое тёмное стекло без плотной заливки и тяжёлой рамки.
        let glass_alpha = (alpha * 150.0).round() as u8;
        painter.rect_filled(
            panel,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(10, 11, 15, glass_alpha),
        );
        // Угловые ретикулы: только четыре уголка, штрих ровно 1.0 px.
        paint_pick_reticle(
            painter,
            panel,
            fade(folder_red, alpha * (0.60 + 0.30 * flash)),
        );

        // Мягкий ореол за иконкой и деликатный контур папки 56 × 42 px.
        let icon_center = pos2(center.x, panel.top() + 60.0);
        for layer in 0..2 {
            let radius = 32.0 + layer as f32 * 12.0;
            let glow = alpha * (0.055 - layer as f32 * 0.022) * (0.65 + 0.35 * flash);
            painter.circle_filled(icon_center, radius, fade(glow_color, glow));
        }
        paint_pick_folder_outline(
            painter,
            icon_center,
            fade(folder_red, alpha * (0.82 + 0.18 * flash)),
        );

        // Чистое имя выбранной папки непосредственно под иконкой.
        let name_font = FontId::proportional(22.0);
        let name = truncate_to_width(
            painter,
            &self.folder_name(),
            name_font.clone(),
            panel.width() - 64.0,
        );
        painter.text(
            pos2(center.x, panel.top() + 108.0),
            Align2::CENTER_CENTER,
            &name,
            name_font,
            fade(Color32::from_rgb(234, 234, 240), alpha),
        );

        // Микро-подпись с увеличенным межбуквенным интервалом.
        paint_tracked_centered_text(
            painter,
            center.x,
            panel.top() + 134.0,
            "ПАПКА ВЫБРАНА",
            FontId::proportional(9.5),
            fade(
                Color32::from_rgb(170, 92, 103),
                alpha * (0.82 + 0.18 * flash),
            ),
            1.6,
        );
    }
}

/// Четыре угловых ретикула-скобки толщиной 1.0 px по периметру подложки.
fn paint_pick_reticle(painter: &Painter, panel: Rect, color: Color32) {
    let rect = panel.shrink(1.0);
    let arm = 13.0;
    let stroke = Stroke::new(1.0_f32, color);
    for (corner, sx, sy) in [
        (rect.left_top(), 1.0_f32, 1.0_f32),
        (rect.right_top(), -1.0, 1.0),
        (rect.left_bottom(), 1.0, -1.0),
        (rect.right_bottom(), -1.0, -1.0),
    ] {
        painter.line_segment([corner, corner + vec2(arm * sx, 0.0)], stroke);
        painter.line_segment([corner, corner + vec2(0.0, arm * sy)], stroke);
    }
}

/// Текст с трекингом, отцентрированный по горизонтали относительно `center_x`.
fn paint_tracked_centered_text(
    painter: &Painter,
    center_x: f32,
    center_y: f32,
    text: &str,
    font: FontId,
    color: Color32,
    tracking: f32,
) {
    let galleys: Vec<_> = text
        .chars()
        .map(|ch| painter.layout_no_wrap(ch.to_string(), font.clone(), color))
        .collect();
    let glyphs = galleys.len();
    if glyphs == 0 {
        return;
    }
    let total: f32 = galleys.iter().map(|galley| galley.size().x).sum::<f32>()
        + tracking * glyphs.saturating_sub(1) as f32;
    let mut x = center_x - total * 0.5;
    for galley in galleys {
        let width = galley.size().x;
        let height = galley.size().y;
        painter.galley(pos2(x, center_y - height * 0.5), galley, color);
        x += width + tracking;
    }
}

/// Хайрлайн-папка 56 × 42 px: двойной контур язычка и тонкие линии листа.
fn paint_pick_folder_outline(painter: &Painter, center: Pos2, color: Color32) {
    let width = 56.0;
    let height = 42.0;
    let left = center.x - width * 0.5;
    let right = center.x + width * 0.5;
    let top = center.y - height * 0.5;
    let bottom = top + height;
    let tab_right = left + 22.0;
    let body_top = top + 9.0;
    let outline = vec![
        pos2(left, bottom),
        pos2(left, top + 4.0),
        pos2(left + 4.0, top),
        pos2(tab_right - 2.0, top),
        pos2(tab_right + 2.0, top + 4.0),
        pos2(tab_right + 2.0, body_top),
        pos2(right - 4.0, body_top),
        pos2(right, body_top + 4.0),
        pos2(right, bottom),
        pos2(left, bottom),
    ];
    painter.add(Shape::line(outline, Stroke::new(1.0_f32, color)));

    // Двойная линия язычка: параллельный внутренний контур.
    painter.add(Shape::line(
        vec![
            pos2(left + 4.5, top + 2.6),
            pos2(tab_right - 1.8, top + 2.6),
            pos2(tab_right + 0.2, top + 4.8),
            pos2(tab_right + 0.2, body_top - 1.2),
        ],
        Stroke::new(0.9_f32, fade(color, 0.72)),
    ));
    // Тонкая передняя кромка корпуса.
    painter.line_segment(
        [
            pos2(left + 4.0, body_top + 2.8),
            pos2(right - 4.0, body_top + 2.8),
        ],
        Stroke::new(0.8_f32, fade(color, 0.55)),
    );

    // Едва заметные строки внутреннего листа.
    let sheet = Stroke::new(0.9_f32, fade(color, 0.50));
    let sheet_left = center.x - 9.0;
    let first_line = body_top + 11.0;
    painter.line_segment(
        [
            pos2(sheet_left, first_line),
            pos2(center.x + 12.0, first_line),
        ],
        sheet,
    );
    painter.line_segment(
        [
            pos2(sheet_left, first_line + 6.0),
            pos2(sheet_left + 15.0, first_line + 6.0),
        ],
        sheet,
    );
    painter.line_segment(
        [
            pos2(sheet_left, first_line + 12.0),
            pos2(sheet_left + 20.0, first_line + 12.0),
        ],
        sheet,
    );
    painter.line_segment(
        [
            pos2(sheet_left, first_line),
            pos2(sheet_left, first_line + 12.0),
        ],
        Stroke::new(0.8_f32, fade(color, 0.38)),
    );
}

/// Обрезает строку по фактической ширине шрифта, добавляя многоточие.
fn truncate_to_width(painter: &Painter, text: &str, font: FontId, max_width: f32) -> String {
    if painter
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_width
    {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 1 {
        end -= 1;
        let mut candidate: String = chars[..end].iter().collect();
        candidate.push('…');
        if painter
            .layout_no_wrap(candidate.clone(), font.clone(), Color32::WHITE)
            .size()
            .x
            <= max_width
        {
            return candidate;
        }
    }
    "…".to_owned()
}

/// Векторная иконка папки: тонкие красные линии (контур с язычком и
/// внутренние строки документа). Никаких растровых картинок и эмодзи —
/// масштабируется под любой размер плитки.
pub fn paint_folder_icon(painter: &Painter, rect: Rect, color: Color32, stroke: f32) {
    if rect.width() < 6.0 || rect.height() < 5.0 {
        return;
    }
    let stroke = stroke.max(0.7);
    let left = rect.left() + rect.width() * 0.07;
    let right = rect.right() - rect.width() * 0.07;
    let top = rect.top() + rect.height() * 0.10;
    let bottom = rect.bottom() - rect.height() * 0.08;
    let tab_right = left + rect.width() * 0.40;
    let body_top = top + rect.height() * 0.20;
    // Силуэт папки: язычок сверху слева переходит в корпус.
    let outline = vec![
        pos2(left, bottom),
        pos2(left, top),
        pos2(tab_right, top),
        pos2(tab_right, body_top),
        pos2(right, body_top),
        pos2(right, bottom),
        pos2(left, bottom),
    ];
    painter.add(Shape::line(outline, Stroke::new(stroke, color)));
    // Внутренние строки «документа» — чуть приглушённее контура.
    let inner = fade(color, 0.55);
    let line_stroke = Stroke::new((stroke * 0.8).max(0.6), inner);
    let doc_left = left + rect.width() * 0.46;
    let doc_right = right - rect.width() * 0.16;
    let first_y = body_top + rect.height() * 0.26;
    painter.line_segment(
        [pos2(doc_left, first_y), pos2(doc_right, first_y)],
        line_stroke,
    );
    let second_y = first_y + rect.height() * 0.20;
    painter.line_segment(
        [
            pos2(doc_left, second_y),
            pos2(doc_right - rect.width() * 0.16, second_y),
        ],
        line_stroke,
    );
}

/// Геометрическая шкала прогресса под сигилом сканирования.
///
/// `fraction` — доля выполненного объёма; `None` рисует бегущий импульс
/// неопределённого этапа (например, обхода каталогов). `glints` выключает
/// световой блик-клинок и подвижные блики в режиме `AnimationMode::Off`.
pub fn paint_progress_scale(
    painter: &Painter,
    rect: Rect,
    fraction: Option<f32>,
    time: f32,
    glints: bool,
) {
    if rect.width() < 24.0 || rect.height() < 8.0 {
        return;
    }
    let track = Color32::from_rgb(18, 18, 22);
    let dark_accent = Color32::from_rgb(184, 29, 36);
    let bright_accent = Color32::from_rgb(229, 9, 20);
    let inner = rect.shrink2(vec2(2.0, 2.0));
    if inner.width() <= 1.0 || inner.height() <= 1.0 {
        return;
    }
    painter.rect_filled(rect, egui::CornerRadius::same(3), track);

    match fraction {
        Some(value) => {
            let value = value.clamp(0.0, 1.0);
            if value > 0.001 {
                let right = inner.left() + inner.width() * value;
                let right_color = mix_rgb(dark_accent, bright_accent, value);
                let mut mesh = Mesh::default();
                mesh.colored_vertex(pos2(inner.left(), inner.top()), dark_accent);
                mesh.colored_vertex(pos2(right, inner.top()), right_color);
                mesh.colored_vertex(pos2(right, inner.bottom()), right_color);
                mesh.colored_vertex(pos2(inner.left(), inner.bottom()), dark_accent);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                painter.add(Shape::mesh(mesh));

                if glints {
                    let breathe = 0.72 + 0.28 * (time * 5.8).sin().abs();
                    let light = Color32::from_rgb(255, 238, 238);
                    painter.line_segment(
                        [
                            pos2(right, rect.top() + 1.0),
                            pos2(right, rect.bottom() - 1.0),
                        ],
                        Stroke::new(4.0_f32, fade(light, 0.17 * breathe)),
                    );
                    painter.line_segment(
                        [
                            pos2(right, inner.top() - 1.0),
                            pos2(right, inner.bottom() + 1.0),
                        ],
                        Stroke::new(1.4_f32, fade(light, 0.88 * breathe)),
                    );
                    // Наклонный клинок на фронте загрузки.
                    let blade = vec![
                        pos2(right - 1.2, rect.top() + 1.0),
                        pos2(right + 1.6, rect.top() + 1.0),
                        pos2(right + 4.2, rect.bottom() - 1.0),
                        pos2(right + 1.4, rect.bottom() - 1.0),
                    ];
                    painter.add(Shape::convex_polygon(
                        blade,
                        fade(light, 0.22 * breathe),
                        Stroke::NONE,
                    ));
                    let sweep = (time * 0.33).fract();
                    if sweep <= value {
                        let x = inner.left() + inner.width() * sweep;
                        painter.line_segment(
                            [pos2(x, inner.top()), pos2(x + 5.0, inner.bottom())],
                            Stroke::new(1.0_f32, fade(light, 0.16)),
                        );
                    }
                }
            }
        }
        None => {
            let center = if glints { (time * 0.55).fract() } else { 0.5 };
            let center_x = inner.left() + inner.width() * center;
            let half = inner.width() * 0.11;
            let left = (center_x - half).max(inner.left());
            let right = (center_x + half).min(inner.right());
            if right > left {
                let mut mesh = Mesh::default();
                mesh.colored_vertex(pos2(left, inner.top()), Color32::TRANSPARENT);
                mesh.colored_vertex(pos2(center_x, inner.top()), bright_accent);
                mesh.colored_vertex(pos2(right, inner.top()), Color32::TRANSPARENT);
                mesh.colored_vertex(pos2(left, inner.bottom()), Color32::TRANSPARENT);
                mesh.colored_vertex(pos2(center_x, inner.bottom()), bright_accent);
                mesh.colored_vertex(pos2(right, inner.bottom()), Color32::TRANSPARENT);
                mesh.add_triangle(0, 1, 4);
                mesh.add_triangle(0, 4, 3);
                mesh.add_triangle(1, 2, 5);
                mesh.add_triangle(1, 5, 4);
                painter.add(Shape::mesh(mesh));
                if glints {
                    painter.line_segment(
                        [
                            pos2(center_x, inner.top() - 1.0),
                            pos2(center_x + 2.0, inner.bottom() + 1.0),
                        ],
                        Stroke::new(1.2_f32, fade(Color32::from_rgb(255, 238, 238), 0.65)),
                    );
                }
            }
        }
    }

    // Засечки каждые 10% — поверх заполнения, чтобы геометрия читалась всегда.
    for index in 0..=10 {
        let x = inner.left() + inner.width() * index as f32 / 10.0;
        let major = index == 0 || index == 10;
        let height = if major {
            inner.height() + 4.0
        } else {
            inner.height() * 0.58
        };
        painter.line_segment(
            [
                pos2(x, rect.center().y - height * 0.5),
                pos2(x, rect.center().y + height * 0.5),
            ],
            Stroke::new(
                1.0_f32,
                fade(
                    Color32::from_rgb(255, 130, 138),
                    if major { 0.60 } else { 0.36 },
                ),
            ),
        );
    }
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(3),
        Stroke::new(1.0_f32, dark_accent),
        egui::StrokeKind::Inside,
    );
}

// ---------------------------------------------------------------------------
// Стартовая заставка: «Кровавая Матрица», многослойная папка, двойное
// рассечение и три независимых слоя обломков за 2.0 секунды
// ---------------------------------------------------------------------------

/// Полная длительность стартовой заставки, секунды.
pub const STARTUP_SPLASH_SECONDS: f32 = 2.0;
/// Плавное растворение заставки в последние 0.35 секунды.
pub const STARTUP_SPLASH_FADE_SECONDS: f32 = 0.35;
/// Момент срабатывания двойного рассечения, секунды.
pub const STARTUP_SPLASH_BURST_SECONDS: f32 = 0.58;
/// Сколько листов документов вылетает из папки.
pub const STARTUP_SPLASH_DOCUMENT_COUNT: usize = 24;
/// Сколько полигональных обломков корпуса разлетается.
pub const STARTUP_SPLASH_SHARD_COUNT: usize = 48;
/// Сколько алых искр с короткими шлейфами вылетает.
pub const STARTUP_SPLASH_SPARK_COUNT: usize = 55;
/// Всего геометрических обломков трёх независимых слоёв.
#[cfg(test)]
pub const STARTUP_SPLASH_FRAGMENT_COUNT: usize =
    STARTUP_SPLASH_DOCUMENT_COUNT + STARTUP_SPLASH_SHARD_COUNT + STARTUP_SPLASH_SPARK_COUNT;

/// Акцентный алый цвет матрицы и заставки: `#ff2a36`.
pub const SPLASH_RED: Color32 = Color32::from_rgb(0xff, 0x2a, 0x36);
/// Тёплый раскалённый оттенок кромок среза.
const SPLASH_EMBER: Color32 = Color32::from_rgb(0xff, 0x7b, 0x5c);
/// Почти белое ядро клинка и искр.
const SPLASH_WHITE_HOT: Color32 = Color32::from_rgb(0xff, 0xf1, 0xe8);
const SPLASH_BG: Color32 = Color32::from_rgb(0x05, 0x05, 0x07);
const SPLASH_TITLE: Color32 = Color32::from_rgb(0xf1, 0xeb, 0xe8);
const SPLASH_MUTED: Color32 = Color32::from_rgb(0x94, 0x82, 0x89);
const SPLASH_PAPER: Color32 = Color32::from_rgb(0xcf, 0xc7, 0xbc);
const SPLASH_PAPER_SHADE: Color32 = Color32::from_rgb(0x7e, 0x74, 0x70);
const SPLASH_INK: Color32 = Color32::from_rgb(0x33, 0x23, 0x28);
/// Тёмно-рубиновый хвост колонны «Кровавой Матрицы».
const SPLASH_MATRIX_TAIL: Color32 = Color32::from_rgb(0x3b, 0x02, 0x05);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplashPhase {
    Pending,
    Running,
    Done,
}

/// Лист документа первого независимого слоя обломков.
#[derive(Clone, Copy, Debug)]
struct SplashDocument {
    origin: Vec2,
    velocity: Vec2,
    gravity: f32,
    size: Vec2,
    rotation: f32,
    spin: f32,
    delay: f32,
    alpha: f32,
    seed: u32,
}

/// Рваный треугольный или четырёхугольный обломок корпуса папки.
#[derive(Clone, Copy, Debug)]
struct SplashShard {
    origin: Vec2,
    velocity: Vec2,
    gravity: f32,
    points: [Vec2; 4],
    sides: u8,
    rotation: f32,
    spin: f32,
    delay: f32,
    alpha: f32,
    heat: f32,
    fill: Color32,
}

/// Быстрая алая искра с коротким световым шлейфом.
#[derive(Clone, Copy, Debug)]
struct SplashSpark {
    origin: Vec2,
    velocity: Vec2,
    gravity: f32,
    drag: f32,
    delay: f32,
    trail: f32,
    width: f32,
    life: f32,
    alpha: f32,
    hot: f32,
    phase: f32,
}

fn make_splash_documents() -> [SplashDocument; STARTUP_SPLASH_DOCUMENT_COUNT] {
    let mut rng = CutRng::new(0x444F_4353);
    std::array::from_fn(|index| {
        let base_angle = index as f32 / STARTUP_SPLASH_DOCUMENT_COUNT as f32 * TAU;
        let angle = base_angle + rng.range(-0.42, 0.42);
        let speed = rng.range(170.0, 430.0);
        SplashDocument {
            origin: vec2(rng.range(-86.0, 82.0), rng.range(-60.0, 42.0)),
            velocity: vec2(
                angle.cos() * speed,
                angle.sin() * speed * 0.82 - rng.range(24.0, 118.0),
            ),
            gravity: rng.range(330.0, 620.0),
            size: vec2(rng.range(22.0, 33.0), rng.range(28.0, 44.0)),
            rotation: rng.range(-0.9, 0.9),
            spin: rng.range(-6.0, 6.0),
            delay: rng.range(0.0, 0.055),
            alpha: rng.range(0.72, 0.98),
            seed: rng.next_u32(),
        }
    })
}

fn splash_shard_points(rng: &mut CutRng, sides: usize) -> [Vec2; 4] {
    let radius = rng.range(7.0, 21.0);
    let start = rng.range(0.0, TAU);
    let step = TAU / sides as f32;
    let mut points = [Vec2::ZERO; 4];
    for (index, point) in points.iter_mut().take(sides).enumerate() {
        let angle = start + step * index as f32 + rng.range(-step * 0.22, step * 0.22);
        let local_radius = radius * rng.range(0.62, 1.14);
        *point = vec2(angle.cos() * local_radius, angle.sin() * local_radius);
    }
    points
}

fn make_splash_shards() -> [SplashShard; STARTUP_SPLASH_SHARD_COUNT] {
    let mut rng = CutRng::new(0x5348_4152);
    let palette = [
        Color32::from_rgb(0x1b, 0x14, 0x1b),
        Color32::from_rgb(0x2a, 0x1c, 0x25),
        Color32::from_rgb(0x14, 0x12, 0x18),
        Color32::from_rgb(0x33, 0x17, 0x1e),
    ];
    std::array::from_fn(|index| {
        let base_angle = index as f32 / STARTUP_SPLASH_SHARD_COUNT as f32 * TAU;
        let angle = base_angle + rng.range(-0.38, 0.38);
        let speed = rng.range(150.0, 540.0);
        let sides = if rng.unit() < 0.55 { 3 } else { 4 };
        let points = splash_shard_points(&mut rng, sides);
        SplashShard {
            origin: vec2(rng.range(-96.0, 96.0), rng.range(-52.0, 68.0)),
            velocity: vec2(
                angle.cos() * speed,
                angle.sin() * speed * 0.82 - rng.range(30.0, 150.0),
            ),
            gravity: rng.range(520.0, 920.0),
            points,
            sides: sides as u8,
            rotation: rng.range(-0.7, 0.7),
            spin: rng.range(-7.4, 7.4),
            delay: rng.range(0.0, 0.07),
            alpha: rng.range(0.76, 1.0),
            heat: rng.range(0.55, 1.0),
            fill: palette[rng.index(palette.len())],
        }
    })
}

fn make_splash_sparks() -> [SplashSpark; STARTUP_SPLASH_SPARK_COUNT] {
    let mut rng = CutRng::new(0x5350_4152);
    std::array::from_fn(|index| {
        let base_angle = index as f32 / STARTUP_SPLASH_SPARK_COUNT as f32 * TAU;
        let angle = base_angle + rng.range(-0.30, 0.30);
        let speed = rng.range(560.0, 1_280.0);
        SplashSpark {
            origin: vec2(rng.range(-78.0, 78.0), rng.range(-46.0, 48.0)),
            velocity: vec2(
                angle.cos() * speed,
                angle.sin() * speed * 0.82 - rng.range(30.0, 150.0),
            ),
            gravity: rng.range(240.0, 560.0),
            drag: rng.range(1.6, 2.8),
            delay: rng.range(0.0, 0.045),
            trail: rng.range(0.028, 0.060),
            width: rng.range(1.0, 2.3),
            life: rng.range(0.42, 1.05),
            alpha: rng.range(0.78, 1.0),
            hot: rng.unit(),
            phase: rng.range(0.0, TAU),
        }
    })
}

/// Детерминированная стартовая заставка VOID_CLEANER: плотная «Кровавая
/// Матрица», многослойная папка, двойной разрез и три независимых слоя
/// обломков. Не использует текстуры и шейдеры — только `egui::Painter`.
pub struct StartupSplash {
    phase: SplashPhase,
    started_at: f64,
    documents: [SplashDocument; STARTUP_SPLASH_DOCUMENT_COUNT],
    shards: [SplashShard; STARTUP_SPLASH_SHARD_COUNT],
    sparks: [SplashSpark; STARTUP_SPLASH_SPARK_COUNT],
}

impl Default for StartupSplash {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupSplash {
    pub fn new() -> Self {
        Self {
            phase: SplashPhase::Pending,
            started_at: 0.0,
            documents: make_splash_documents(),
            shards: make_splash_shards(),
            sparks: make_splash_sparks(),
        }
    }

    /// Запускает заставку с текущего времени; повторный вызов не перезапускает её.
    pub fn start(&mut self, now: f64) {
        if self.phase == SplashPhase::Pending {
            self.phase = SplashPhase::Running;
            self.started_at = now;
        }
    }

    /// Досрочно завершает заставку (клик, клавиша или отключённые анимации).
    pub fn skip(&mut self) {
        self.phase = SplashPhase::Done;
    }

    pub fn is_pending(&self) -> bool {
        self.phase == SplashPhase::Pending
    }

    pub fn is_active(&self) -> bool {
        self.phase == SplashPhase::Running
    }

    pub fn is_done(&self) -> bool {
        self.phase == SplashPhase::Done
    }

    /// Суммарное число обломков всех трёх независимых слоёв.
    #[cfg(test)]
    pub fn fragment_count(&self) -> usize {
        self.documents.len() + self.shards.len() + self.sparks.len()
    }

    /// Нормированный прогресс 0…1 по времени `now`.
    pub fn progress(&self, now: f64) -> f32 {
        if self.phase != SplashPhase::Running {
            return if self.phase == SplashPhase::Done {
                1.0
            } else {
                0.0
            };
        }
        let elapsed = (now - self.started_at).max(0.0);
        (elapsed / f64::from(STARTUP_SPLASH_SECONDS)).clamp(0.0, 1.0) as f32
    }

    /// Продвигает заставку к `now`; возвращает `true`, пока она ещё видна.
    pub fn advance(&mut self, now: f64) -> bool {
        if self.phase == SplashPhase::Running
            && now - self.started_at + 1e-6 >= f64::from(STARTUP_SPLASH_SECONDS)
        {
            self.phase = SplashPhase::Done;
        }
        self.is_active()
    }

    /// Рисует заставку поверх всего окна в момент `now`.
    pub fn paint(&self, painter: &Painter, rect: Rect, now: f64) {
        if !self.is_active() || rect.width() <= 1.0 || rect.height() <= 1.0 {
            return;
        }
        let clip = rect.intersect(painter.clip_rect());
        if clip.width() <= 1.0 || clip.height() <= 1.0 {
            return;
        }
        let elapsed = self.progress(now) * STARTUP_SPLASH_SECONDS;
        let fade_span_start = STARTUP_SPLASH_SECONDS - STARTUP_SPLASH_FADE_SECONDS;
        let fade_out = 1.0 - smoothstep(fade_span_start, STARTUP_SPLASH_SECONDS, elapsed);
        if fade_out <= 0.001 {
            return;
        }
        let p = painter.with_clip_rect(clip);
        let scale = (rect.height() / 720.0).clamp(0.62, 1.25);
        let center = rect.center() + vec2(0.0, -38.0 * scale);
        let burst_age = elapsed - STARTUP_SPLASH_BURST_SECONDS;

        p.rect_filled(rect, egui::CornerRadius::ZERO, fade(SPLASH_BG, fade_out));
        paint_splash_matrix(&p, rect, elapsed, fade_out);
        paint_splash_vignette(&p, rect, center, scale, elapsed, fade_out);

        // До разреза собирается многослойная папка и выезжают дубликаты.
        if elapsed < STARTUP_SPLASH_BURST_SECONDS + 0.11 {
            paint_splash_duplicate_files(&p, center, scale, elapsed, fade_out);
            paint_splash_folder(&p, center, scale, elapsed, fade_out);
        }

        if burst_age >= 0.0 {
            paint_splash_shockwave(&p, center, scale, burst_age, fade_out);
            paint_splash_cross_cut(&p, center, scale, burst_age, fade_out);
            if burst_age > 0.0 {
                // Три независимых слоя: обломки корпуса, листы, искры.
                paint_splash_shards(&p, center, scale, burst_age, fade_out, &self.shards);
                paint_splash_documents(&p, center, scale, burst_age, fade_out, &self.documents);
                paint_splash_sparks(&p, center, scale, burst_age, fade_out, &self.sparks);
            }
        }

        paint_splash_branding(&p, rect, elapsed, fade_out, scale);
    }
}

fn rotate_splash_vec(vector: Vec2, angle: f32) -> Vec2 {
    let (sin, cos) = angle.sin_cos();
    vec2(
        vector.x * cos - vector.y * sin,
        vector.x * sin + vector.y * cos,
    )
}

fn splash_corners(center: Pos2, size: Vec2, rotation: f32) -> [Pos2; 4] {
    let half = size * 0.5;
    [
        vec2(-half.x, -half.y),
        vec2(half.x, -half.y),
        vec2(half.x, half.y),
        vec2(-half.x, half.y),
    ]
    .map(|point| center + rotate_splash_vec(point, rotation))
}

/// Плотный поток крупных падающих hex-символов: шаг колонок 15.5 px,
/// кегль 18–21 pt, от тёмно-рубинового хвоста к алому лидеру `#ff2a36`.
fn paint_splash_matrix(painter: &Painter, rect: Rect, elapsed: f32, fade_out: f32) {
    const SEED: u32 = 0x564F_4944;
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let cell_w = 15.5_f32;
    let cell_h = 22.0_f32;
    let columns = (rect.width() / cell_w).ceil() as usize + 1;
    let rows = (rect.height() / cell_h).ceil() as isize + 1;

    for column in 0..columns {
        let x = rect.left() + (column as f32 + 0.5) * cell_w;
        if x > rect.right() + cell_w * 0.5 {
            continue;
        }
        let salt = SEED ^ (column as u32).wrapping_mul(0x9E37_79B9);
        let hash = matrix_hash(salt);
        let speed = 6.0 + ((hash & 0xFF) as f32 / 255.0) * 5.5;
        let trail = 9 + ((hash >> 8) & 0x7) as isize;
        let phase = ((hash >> 16) & 0x3FF) as f32 / 1024.0;
        let span = (rows + trail + 4).max(1) as f32;
        let head = (phase * span + elapsed * speed) % span - trail as f32;
        let font_size = 18.0 + (((hash >> 28) & 0x3) as f32) * 0.9;
        let font = FontId::monospace(font_size);

        for step in 0..trail {
            let row = head - step as f32;
            if row < 0.0 || row >= rows as f32 {
                continue;
            }
            let row_index = row.floor() as i32;
            let falloff = 1.0 - step as f32 / trail as f32;
            let flicker = 0.82 + 0.18 * (elapsed * 2.2 + column as f32 * 0.37).sin().abs();
            let alpha = (falloff.powf(1.7) * 0.92 * flicker * fade_out).clamp(0.0, 1.0);
            if alpha < 0.02 {
                continue;
            }
            let glyph_salt = salt ^ (row_index as u32).wrapping_mul(0x85EB_CA6B);
            let glyph = HEX[(matrix_hash(glyph_salt) as usize) & 0x0F] as char;
            let base = if step == 0 {
                SPLASH_RED
            } else {
                mix_rgb(SPLASH_MATRIX_TAIL, SPLASH_RED, falloff.powf(1.15))
            };
            let color = Color32::from_rgba_unmultiplied(
                base.r(),
                base.g(),
                base.b(),
                (alpha * 255.0).round() as u8,
            );
            painter.text(
                pos2(x, rect.top() + (row_index as f32 + 0.5) * cell_h),
                Align2::CENTER_CENTER,
                glyph,
                font.clone(),
                color,
            );
        }
    }
}

/// Центральная радиальная виньетка: тёмный фокус под папкой и мягкое
/// затемнение краёв экрана концентрическими кольцами.
fn paint_splash_vignette(
    painter: &Painter,
    rect: Rect,
    center: Pos2,
    scale: f32,
    elapsed: f32,
    fade_out: f32,
) {
    let focus_alpha = (0.60 + 0.12 * (elapsed * 5.0).sin().abs()) * fade_out;
    let halo_radius = 230.0 * scale;
    for index in (0..10).rev() {
        let fraction = (index as f32 + 1.0) / 10.0;
        let radius = halo_radius * fraction;
        painter.circle_filled(
            center,
            radius,
            Color32::from_rgba_unmultiplied(5, 5, 7, (14.0 * focus_alpha).round() as u8),
        );
    }

    let inner = rect.height().min(rect.width()) * 0.34;
    let outer = (center.x - rect.left())
        .hypot(center.y - rect.top())
        .max(rect.width().max(rect.height()) * 0.62);
    let rings = 10;
    let band = (outer - inner).max(1.0) / rings as f32;
    for index in 0..rings {
        let t = (index as f32 + 0.5) / rings as f32;
        let alpha = (0.05 + 0.25 * t * t) * fade_out;
        painter.circle_stroke(
            center,
            inner + (index as f32 + 0.5) * band,
            Stroke::new(
                band + 1.0,
                Color32::from_black_alpha((alpha * 255.0).round() as u8),
            ),
        );
    }
}

fn paint_splash_gothic_corners(
    painter: &Painter,
    rect: Rect,
    elapsed: f32,
    fade_out: f32,
    scale: f32,
) {
    let pulse = 0.80 + 0.20 * (elapsed * 3.2).sin().abs();
    let alpha = 0.72 * pulse * fade_out;
    for (right, bottom) in [(false, false), (true, false), (false, true), (true, true)] {
        paint_splash_gothic_corner(painter, rect, right, bottom, scale, alpha);
    }
}

/// Острый двойной готический уголок: внешний и внутренний ломаные контуры,
/// диагональная игла и ромб-навершие.
fn paint_splash_gothic_corner(
    painter: &Painter,
    rect: Rect,
    right: bool,
    bottom: bool,
    scale: f32,
    alpha: f32,
) {
    let origin_x = if right {
        rect.right() - 18.0 * scale
    } else {
        rect.left() + 18.0 * scale
    };
    let origin_y = if bottom {
        rect.bottom() - 18.0 * scale
    } else {
        rect.top() + 18.0 * scale
    };
    let sx = if right { -1.0 } else { 1.0 };
    let sy = if bottom { -1.0 } else { 1.0 };
    let point = |u: f32, v: f32| pos2(origin_x + sx * u * scale, origin_y + sy * v * scale);

    let outer: Vec<Pos2> = [
        (0.0, 184.0),
        (0.0, 66.0),
        (7.0, 39.0),
        (20.0, 20.0),
        (39.0, 7.0),
        (66.0, 0.0),
        (184.0, 0.0),
    ]
    .into_iter()
    .map(|(u, v)| point(u, v))
    .collect();
    let inner: Vec<Pos2> = [
        (13.0, 148.0),
        (13.0, 76.0),
        (19.0, 51.0),
        (30.0, 32.0),
        (51.0, 19.0),
        (76.0, 13.0),
        (148.0, 13.0),
    ]
    .into_iter()
    .map(|(u, v)| point(u, v))
    .collect();
    painter.add(Shape::line(
        outer,
        Stroke::new((2.0 * scale).max(1.25), fade(SPLASH_RED, alpha * 0.58)),
    ));
    painter.add(Shape::line(
        inner,
        Stroke::new((1.15 * scale).max(0.85), fade(SPLASH_RED, alpha * 0.92)),
    ));
    painter.line_segment(
        [point(17.0, 17.0), point(72.0, 72.0)],
        Stroke::new((1.1 * scale).max(0.8), fade(SPLASH_RED, alpha * 0.55)),
    );
    let diamond = [
        point(29.0, 20.0),
        point(38.0, 29.0),
        point(29.0, 38.0),
        point(20.0, 29.0),
    ];
    painter.add(Shape::convex_polygon(
        diamond.to_vec(),
        fade(SPLASH_RED, alpha * 0.45),
        Stroke::new((1.0 * scale).max(0.8), fade(SPLASH_RED, alpha * 0.92)),
    ));
    painter.line_segment(
        [point(0.0, 184.0), point(9.0, 172.0)],
        Stroke::new((1.4 * scale).max(0.9), fade(SPLASH_RED, alpha * 0.75)),
    );
    painter.line_segment(
        [point(184.0, 0.0), point(172.0, 9.0)],
        Stroke::new((1.4 * scale).max(0.9), fade(SPLASH_RED, alpha * 0.75)),
    );
}

/// Два дубликата по бокам: выезжают навстречу папке, соединяются с ней
/// пунктирной красной линией и исчезают в момент рассечения.
fn paint_splash_duplicate_files(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    elapsed: f32,
    fade_out: f32,
) {
    let slide = ease_out_cubic(((elapsed - 0.06) / 0.36).clamp(0.0, 1.0));
    let alpha = smoothstep(0.06, 0.22, elapsed)
        * (1.0
            - smoothstep(
                STARTUP_SPLASH_BURST_SECONDS - 0.02,
                STARTUP_SPLASH_BURST_SECONDS + 0.06,
                elapsed,
            ))
        * fade_out;
    if alpha <= 0.002 {
        return;
    }
    let slide_out = (1.0 - slide) * 150.0 * scale;
    let left_center = pos2(center.x - 276.0 * scale - slide_out, center.y + 8.0 * scale);
    let right_center = pos2(
        center.x + 276.0 * scale + slide_out,
        center.y + 26.0 * scale,
    );
    let reveal = slide.clamp(0.0, 1.0);
    paint_splash_connection(
        painter,
        pos2(left_center.x + 76.0 * scale, left_center.y),
        pos2(center.x - 108.0 * scale, center.y + 4.0 * scale),
        reveal,
        scale,
        alpha,
    );
    paint_splash_connection(
        painter,
        pos2(right_center.x - 76.0 * scale, right_center.y),
        pos2(center.x + 108.0 * scale, center.y + 16.0 * scale),
        reveal,
        scale,
        alpha,
    );
    paint_splash_duplicate(painter, left_center, scale, alpha, true);
    paint_splash_duplicate(painter, right_center, scale, alpha, false);
}

/// Пунктирная красная линия связи от файла-дубликата к папке.
fn paint_splash_connection(
    painter: &Painter,
    start: Pos2,
    end: Pos2,
    reveal: f32,
    scale: f32,
    alpha: f32,
) {
    let delta = end - start;
    let length = delta.length();
    if length <= 1.0 || reveal <= 0.002 {
        return;
    }
    let direction = delta / length;
    let visible = length * reveal;
    let dash = 6.0 * scale;
    let gap = 5.0 * scale;
    let stroke = Stroke::new((1.25 * scale).max(0.9), fade(SPLASH_RED, alpha * 0.62));
    let mut offset = 0.0;
    while offset < visible {
        let segment_end = (offset + dash).min(visible);
        painter.line_segment(
            [start + direction * offset, start + direction * segment_end],
            stroke,
        );
        offset += dash + gap;
    }
    let tip = start + delta * reveal;
    let radius = 3.0 * scale * reveal.min(1.0);
    if radius > 0.2 {
        let diamond = [
            pos2(tip.x, tip.y - radius),
            pos2(tip.x + radius, tip.y),
            pos2(tip.x, tip.y + radius),
            pos2(tip.x - radius, tip.y),
        ];
        painter.add(Shape::convex_polygon(
            diamond.to_vec(),
            fade(SPLASH_RED, alpha * 0.85),
            Stroke::NONE,
        ));
    }
}

/// Файл-дубликат со скошенным уголком, превью медиа, треугольником `▶`,
/// строками метаданных и технической маркировкой.
fn paint_splash_duplicate(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    alpha: f32,
    left_side: bool,
) {
    let base = |x: f32, y: f32| pos2(center.x + x * scale, center.y + y * scale);
    let outline = vec![
        base(-74.0, -53.0),
        base(53.0, -53.0),
        base(74.0, -32.0),
        base(74.0, 53.0),
        base(-74.0, 53.0),
    ];
    painter.add(Shape::convex_polygon(
        outline.clone(),
        fade(Color32::from_rgb(0x17, 0x13, 0x1a), alpha * 0.96),
        Stroke::NONE,
    ));
    let mut closed = outline;
    closed.push(base(-74.0, -53.0));
    painter.add(Shape::line(
        closed,
        Stroke::new((1.5 * scale).max(1.0), fade(SPLASH_RED, alpha * 0.62)),
    ));

    let fold = vec![base(53.0, -53.0), base(53.0, -32.0), base(74.0, -32.0)];
    painter.add(Shape::convex_polygon(
        fold.clone(),
        fade(Color32::from_rgb(0x3c, 0x17, 0x20), alpha * 0.95),
        Stroke::NONE,
    ));
    painter.add(Shape::line(
        vec![fold[0], fold[1], fold[2], fold[0]],
        Stroke::new((1.1 * scale).max(0.8), fade(SPLASH_RED, alpha * 0.7)),
    ));

    let preview = Rect::from_min_max(base(-64.0, -41.0), base(-6.0, -1.0));
    painter.rect_filled(
        preview,
        egui::CornerRadius::same((2.0 * scale) as u8),
        fade(Color32::from_rgb(0x08, 0x07, 0x0a), alpha * 0.95),
    );
    painter.rect_stroke(
        preview,
        egui::CornerRadius::same((2.0 * scale) as u8),
        Stroke::new((1.0 * scale).max(0.8), fade(SPLASH_RED, alpha * 0.62)),
        egui::StrokeKind::Inside,
    );
    let play_center = preview.center();
    let triangle = vec![
        play_center + vec2(-4.2 * scale, -7.2 * scale),
        play_center + vec2(-4.2 * scale, 7.2 * scale),
        play_center + vec2(7.5 * scale, 0.0),
    ];
    painter.add(Shape::convex_polygon(
        triangle,
        fade(SPLASH_WHITE_HOT, alpha * 0.86),
        Stroke::NONE,
    ));
    let timeline_y = preview.bottom() - 6.0 * scale;
    painter.line_segment(
        [
            pos2(preview.left() + 6.0 * scale, timeline_y),
            pos2(preview.right() - 6.0 * scale, timeline_y),
        ],
        Stroke::new((1.0 * scale).max(0.8), fade(SPLASH_MUTED, alpha * 0.45)),
    );
    painter.line_segment(
        [
            pos2(preview.left() + 6.0 * scale, timeline_y),
            pos2(
                preview.left() + 6.0 * scale + (preview.width() - 12.0 * scale) * 0.43,
                timeline_y,
            ),
        ],
        Stroke::new((1.6 * scale).max(1.0), fade(SPLASH_RED, alpha * 0.8)),
    );

    let name = if left_side {
        "CLIP_042.MP4"
    } else {
        "CLIP_042(1).MP4"
    };
    painter.text(
        base(0.0, -35.0),
        Align2::LEFT_CENTER,
        name,
        FontId::monospace(8.0 * scale),
        fade(SPLASH_TITLE, alpha * 0.88),
    );
    painter.text(
        base(0.0, -23.0),
        Align2::LEFT_CENTER,
        "00:42 // 1080P",
        FontId::monospace(8.0 * scale),
        fade(SPLASH_MUTED, alpha * 0.9),
    );

    for (y, width, color) in [
        (14.0_f32, 54.0_f32, SPLASH_MUTED),
        (25.0_f32, 42.0_f32, SPLASH_RED),
        (36.0_f32, 62.0_f32, SPLASH_MUTED),
    ] {
        painter.line_segment(
            [base(-64.0, y), base(-64.0 + width, y)],
            Stroke::new(
                (1.4 * scale).max(0.9),
                fade(color, alpha * if y == 25.0 { 0.6 } else { 0.42 }),
            ),
        );
    }
    painter.text(
        base(66.0, 42.0),
        Align2::RIGHT_CENTER,
        "0xFA",
        FontId::monospace(9.0 * scale),
        fade(SPLASH_RED, alpha * 0.82),
    );
}

/// Многослойная папка: задняя стенка с ярлыком, два листа внутри, передняя
/// створка с фасками, заклёпками, штрих-кодом, печатью и лучом сканера.
fn paint_splash_folder(painter: &Painter, center: Pos2, scale: f32, elapsed: f32, fade_out: f32) {
    let appear = ease_out_cubic((elapsed / 0.30).clamp(0.0, 1.0));
    let vanish = 1.0
        - smoothstep(
            STARTUP_SPLASH_BURST_SECONDS - 0.012,
            STARTUP_SPLASH_BURST_SECONDS + 0.055,
            elapsed,
        );
    let alpha = appear * vanish * fade_out;
    if alpha <= 0.002 {
        return;
    }
    let s = scale * (0.88 + 0.12 * appear);
    let back_shift = (1.0 - appear) * 15.0;
    let docs_shift = (1.0 - appear) * 34.0;
    let front_shift = (1.0 - appear) * 28.0;
    let q = |x: f32, y: f32| pos2(center.x + x * s, center.y + y * s);
    let qb = |x: f32, y: f32| q(x, y + back_shift);
    let qd = |x: f32, y: f32| q(x, y + docs_shift);
    let qf = |x: f32, y: f32| q(x, y + front_shift);

    let line_red = fade(SPLASH_RED, alpha * 0.72);
    let dim_red = fade(SPLASH_RED, alpha * 0.42);
    let bone = fade(Color32::from_rgb(0xe8, 0xdc, 0xd7), alpha * 0.9);

    // Задняя стенка со скошенным ярлыком.
    let tab_points = vec![
        qb(-108.0, -54.0),
        qb(-102.0, -71.0),
        qb(-35.0, -76.0),
        qb(-20.0, -60.0),
    ];
    painter.add(Shape::convex_polygon(
        tab_points,
        fade(Color32::from_rgb(0x2e, 0x17, 0x20), alpha),
        Stroke::NONE,
    ));
    let back_points = vec![
        qb(-20.0, -60.0),
        qb(94.0, -60.0),
        qb(108.0, -46.0),
        qb(108.0, 76.0),
        qb(-108.0, 76.0),
        qb(-108.0, -54.0),
    ];
    painter.add(Shape::convex_polygon(
        back_points,
        fade(Color32::from_rgb(0x20, 0x14, 0x1b), alpha),
        Stroke::NONE,
    ));
    let back_outline = vec![
        qb(-108.0, -54.0),
        qb(-102.0, -71.0),
        qb(-35.0, -76.0),
        qb(-20.0, -60.0),
        qb(94.0, -60.0),
        qb(108.0, -46.0),
        qb(108.0, 76.0),
        qb(-108.0, 76.0),
        qb(-108.0, -54.0),
    ];
    painter.add(Shape::line(
        back_outline,
        Stroke::new((1.8 * s).max(1.2), line_red),
    ));
    painter.line_segment(
        [qb(-102.0, -71.0), qb(-35.0, -76.0)],
        Stroke::new((1.3 * s).max(0.9), bone),
    );

    // Тёмная внутренняя полость, из которой выглядывают два листа.
    let cavity = Rect::from_min_max(qb(-98.0, -52.0), qb(98.0, 54.0));
    let cavity_round = egui::CornerRadius::same((3.0 * s).max(1.0) as u8);
    painter.rect_filled(
        cavity,
        cavity_round,
        fade(Color32::from_rgb(0x08, 0x06, 0x0a), alpha * 0.9),
    );
    painter.rect_stroke(
        cavity,
        cavity_round,
        Stroke::new((1.0 * s).max(0.8), dim_red),
        egui::StrokeKind::Inside,
    );

    let doc_alpha = alpha * 0.92;
    paint_splash_sheet(
        painter,
        qd(-14.0, -26.0),
        vec2(90.0, 112.0) * s,
        -0.09,
        SplashSheetStyle {
            alpha: doc_alpha,
            seed: 0x0FA1,
            torn: false,
            unit: s,
        },
    );
    paint_splash_sheet(
        painter,
        qd(16.0, -31.0),
        vec2(88.0, 116.0) * s,
        0.075,
        SplashSheetStyle {
            alpha: doc_alpha,
            seed: 0x0FA2,
            torn: false,
            unit: s,
        },
    );

    // Передняя створка со скошенными гранями.
    let flap_points = vec![
        qf(-92.0, -12.0),
        qf(90.0, -12.0),
        qf(102.0, 0.0),
        qf(102.0, 64.0),
        qf(92.0, 74.0),
        qf(-92.0, 74.0),
        qf(-102.0, 64.0),
        qf(-102.0, 0.0),
    ];
    painter.add(Shape::convex_polygon(
        flap_points.clone(),
        fade(Color32::from_rgb(0x1e, 0x11, 0x18), alpha),
        Stroke::NONE,
    ));
    let top_bevel = vec![
        qf(-92.0, -12.0),
        qf(90.0, -12.0),
        qf(80.0, -4.0),
        qf(-82.0, -4.0),
    ];
    painter.add(Shape::convex_polygon(
        top_bevel,
        fade(Color32::from_rgb(0x3b, 0x1d, 0x27), alpha * 0.95),
        Stroke::NONE,
    ));
    let left_bevel = vec![
        qf(-102.0, 0.0),
        qf(-92.0, -12.0),
        qf(-82.0, -4.0),
        qf(-82.0, 66.0),
        qf(-92.0, 74.0),
        qf(-102.0, 64.0),
    ];
    painter.add(Shape::convex_polygon(
        left_bevel,
        fade(Color32::from_rgb(0x2b, 0x15, 0x1d), alpha),
        Stroke::NONE,
    ));
    let right_bevel = vec![
        qf(102.0, 0.0),
        qf(102.0, 64.0),
        qf(92.0, 74.0),
        qf(84.0, 67.0),
        qf(84.0, -4.0),
        qf(92.0, -12.0),
    ];
    painter.add(Shape::convex_polygon(
        right_bevel,
        fade(Color32::from_rgb(0x13, 0x0b, 0x10), alpha),
        Stroke::NONE,
    ));
    let bottom_bevel = vec![
        qf(-92.0, 74.0),
        qf(92.0, 74.0),
        qf(84.0, 67.0),
        qf(-84.0, 67.0),
    ];
    painter.add(Shape::convex_polygon(
        bottom_bevel,
        fade(Color32::from_rgb(0x0f, 0x09, 0x0d), alpha),
        Stroke::NONE,
    ));
    let mut flap_closed = flap_points;
    flap_closed.push(qf(-92.0, -12.0));
    painter.add(Shape::line(
        flap_closed,
        Stroke::new((1.7 * s).max(1.2), line_red),
    ));

    let panel = Rect::from_min_max(qf(-86.0, -1.0), qf(86.0, 63.0));
    let panel_round = egui::CornerRadius::same((3.0 * s).max(1.0) as u8);
    painter.rect_filled(
        panel,
        panel_round,
        fade(Color32::from_rgb(0x13, 0x0d, 0x12), alpha),
    );
    painter.rect_stroke(
        panel,
        panel_round,
        Stroke::new((1.0 * s).max(0.8), dim_red),
        egui::StrokeKind::Inside,
    );

    // Четыре угловые заклёпки.
    for (rx, ry) in [
        (-80.0_f32, 7.0_f32),
        (80.0, 7.0),
        (-80.0, 57.0),
        (80.0, 57.0),
    ] {
        let rivet = qf(rx, ry);
        painter.circle_filled(
            rivet,
            3.6 * s,
            fade(Color32::from_rgb(0x43, 0x25, 0x2b), alpha),
        );
        painter.circle_stroke(
            rivet,
            3.6 * s,
            Stroke::new(
                (1.0 * s).max(0.7),
                fade(Color32::from_rgb(0x9a, 0x6b, 0x6e), alpha),
            ),
        );
        painter.circle_filled(rivet, 1.35 * s, fade(SPLASH_EMBER, alpha * 0.82));
    }

    // Вертикальный штрих-код слева.
    let mut bar_x = -72.0_f32;
    for width in [1.5_f32, 0.8, 1.9, 1.0, 1.4, 0.7, 1.8, 1.1] {
        if bar_x + width > -46.0 {
            break;
        }
        let bar = Rect::from_min_max(qf(bar_x, 8.0), qf(bar_x + width, 48.0));
        painter.rect_filled(
            bar,
            egui::CornerRadius::ZERO,
            fade(Color32::from_rgb(0xdc, 0xce, 0xcf), alpha * 0.64),
        );
        bar_x += width + 1.6;
    }

    // Маркировка справа.
    painter.text(
        qf(78.0, 16.0),
        Align2::RIGHT_CENTER,
        "DUP // 0xFA",
        FontId::monospace(9.0 * s),
        fade(SPLASH_EMBER, alpha * 0.92),
    );

    // Готический крест-печать в центре створки.
    let seal = qf(0.0, 30.0);
    painter.circle_filled(seal, 25.0 * s, fade(SPLASH_RED, alpha * 0.055));
    painter.circle_stroke(seal, 22.0 * s, Stroke::new((1.6 * s).max(1.1), line_red));
    painter.circle_stroke(
        seal,
        18.0 * s,
        Stroke::new((0.8 * s).max(0.6), fade(SPLASH_RED, alpha * 0.38)),
    );
    let cross = |x: f32, y: f32| pos2(seal.x + x * s, seal.y + y * s);
    let arms: [&[(f32, f32)]; 4] = [
        &[
            (0.0, -31.0),
            (3.4, -23.0),
            (3.4, 0.0),
            (-3.4, 0.0),
            (-3.4, -23.0),
        ],
        &[
            (0.0, 31.0),
            (3.4, 23.0),
            (3.4, 0.0),
            (-3.4, 0.0),
            (-3.4, 23.0),
        ],
        &[
            (-22.0, 0.0),
            (-15.0, -4.4),
            (-3.2, -4.4),
            (-3.2, 4.4),
            (-15.0, 4.4),
        ],
        &[
            (22.0, 0.0),
            (15.0, -4.4),
            (3.2, -4.4),
            (3.2, 4.4),
            (15.0, 4.4),
        ],
    ];
    for arm in arms {
        let points: Vec<Pos2> = arm.iter().map(|(x, y)| cross(*x, *y)).collect();
        painter.add(Shape::convex_polygon(
            points,
            fade(SPLASH_WHITE_HOT, alpha * 0.92),
            Stroke::NONE,
        ));
    }
    let center_diamond = [
        cross(0.0, -3.4),
        cross(3.4, 0.0),
        cross(0.0, 3.4),
        cross(-3.4, 0.0),
    ];
    painter.add(Shape::convex_polygon(
        center_diamond.to_vec(),
        fade(SPLASH_RED, alpha * 0.95),
        Stroke::NONE,
    ));

    // Алый луч сканера проходит сверху вниз поверх всех слоёв папки.
    let scan = ((elapsed - 0.16) / 0.38).clamp(0.0, 1.0);
    let beam_y = -78.0 + scan * 156.0;
    let beam_alpha =
        smoothstep(0.14, 0.21, elapsed) * (1.0 - smoothstep(0.54, 0.60, elapsed)) * fade_out;
    if beam_alpha > 0.002 {
        let beam_clip =
            Rect::from_min_max(q(-108.0, -78.0), q(108.0, 76.0)).intersect(painter.clip_rect());
        let bp = painter.with_clip_rect(beam_clip);
        for index in 0..8 {
            let tail_y = beam_y - index as f32 * 2.2;
            let tail_alpha = beam_alpha * (1.0 - index as f32 / 8.0).powi(2) * 0.13;
            bp.rect_filled(
                Rect::from_min_max(q(-104.0, tail_y - 1.1), q(104.0, tail_y + 1.1)),
                egui::CornerRadius::ZERO,
                fade(SPLASH_RED, tail_alpha),
            );
        }
        bp.rect_filled(
            Rect::from_min_max(q(-106.0, beam_y - 2.4), q(106.0, beam_y + 2.4)),
            egui::CornerRadius::same(1),
            fade(SPLASH_RED, beam_alpha * 0.38),
        );
        bp.rect_filled(
            Rect::from_min_max(q(-106.0, beam_y - 0.85), q(106.0, beam_y + 0.85)),
            egui::CornerRadius::ZERO,
            fade(SPLASH_WHITE_HOT, beam_alpha * 0.95),
        );
        bp.circle_filled(q(-104.0, beam_y), 2.0 * s, fade(SPLASH_RED, beam_alpha));
        bp.circle_filled(q(104.0, beam_y), 2.0 * s, fade(SPLASH_RED, beam_alpha));
    }
}

/// Расходящаяся красная ударная волна в момент 0.58 с.
fn paint_splash_shockwave(painter: &Painter, center: Pos2, scale: f32, age: f32, fade_out: f32) {
    if !(0.0..0.42).contains(&age) {
        return;
    }
    let t = (age / 0.42).clamp(0.0, 1.0);
    let radius = (22.0 + 440.0 * ease_out_cubic(t)) * scale;
    let alpha = (1.0 - t).powi(2) * fade_out;
    if alpha <= 0.002 {
        return;
    }
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(
            (22.0 * (1.0 - t) + 2.0) * scale,
            fade(SPLASH_RED, alpha * 0.22),
        ),
    );
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(
            (4.5 * (1.0 - t) + 0.9) * scale,
            fade(SPLASH_RED, alpha * 0.88),
        ),
    );
    painter.circle_stroke(
        center,
        radius * 0.93,
        Stroke::new((1.2 * scale).max(0.8), fade(SPLASH_WHITE_HOT, alpha * 0.45)),
    );
    let echo_age = age - 0.06;
    if echo_age > 0.0 {
        let echo_t = (echo_age / 0.36).clamp(0.0, 1.0);
        let echo_radius = (16.0 + 390.0 * ease_out_cubic(echo_t)) * scale;
        let echo_alpha = (1.0 - echo_t).powi(2) * fade_out * 0.45;
        if echo_alpha > 0.002 {
            painter.circle_stroke(
                center,
                echo_radius,
                Stroke::new(
                    (2.6 * (1.0 - echo_t) + 0.6) * scale,
                    fade(SPLASH_RED, echo_alpha),
                ),
            );
        }
    }
    if age < 0.13 {
        let flash = 1.0 - age / 0.13;
        painter.circle_filled(
            center,
            52.0 * scale * (1.0 + (1.0 - flash) * 1.2),
            fade(SPLASH_RED, flash * fade_out * 0.16),
        );
    }
}

/// Двойной перекрёстный разрез: алый ореол, яркая кромка и белое ядро клинка.
fn paint_splash_cross_cut(painter: &Painter, center: Pos2, scale: f32, age: f32, fade_out: f32) {
    if !(0.0..0.42).contains(&age) {
        return;
    }
    let half = 190.0 * scale;
    for (index, direction) in [vec2(1.0, 0.80), vec2(-1.0, 0.80)].into_iter().enumerate() {
        let stagger = index as f32 * 0.028;
        let local_age = age - stagger;
        if local_age < 0.0 {
            continue;
        }
        let sweep = ease_out_expo((local_age / 0.105).clamp(0.0, 1.0));
        let linger = 1.0 - smoothstep(0.105, 0.36 - stagger, local_age);
        if linger <= 0.002 {
            continue;
        }
        let alpha = linger * fade_out;
        let start = center - direction * half;
        let end = start + direction * (2.0 * half) * sweep;
        painter.line_segment(
            [start, end],
            Stroke::new((15.0 * scale).max(6.0), fade(SPLASH_RED, alpha * 0.14)),
        );
        painter.line_segment(
            [start, end],
            Stroke::new((6.0 * scale).max(2.5), fade(SPLASH_RED, alpha * 0.36)),
        );
        painter.line_segment(
            [start, end],
            Stroke::new((2.2 * scale).max(1.2), fade(SPLASH_RED, alpha * 0.95)),
        );
        painter.line_segment(
            [start, end],
            Stroke::new((1.0 * scale).max(0.8), fade(SPLASH_WHITE_HOT, alpha * 0.98)),
        );
        if sweep < 0.999 {
            painter.circle_filled(end, 6.8 * scale, fade(SPLASH_RED, alpha * 0.22));
            painter.circle_filled(end, 2.1 * scale, fade(SPLASH_WHITE_HOT, alpha * 0.95));
        }
    }
    if age < 0.17 {
        let flash = 1.0 - age / 0.17;
        painter.circle_filled(
            center,
            36.0 * scale,
            fade(SPLASH_WHITE_HOT, flash * fade_out * 0.46),
        );
        painter.circle_filled(
            center,
            84.0 * scale,
            fade(SPLASH_RED, flash * fade_out * 0.13),
        );
    }
}

/// Слой 1: вылетающие листы документов с вращением и обрывками строк.
fn paint_splash_documents(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    age: f32,
    fade_out: f32,
    documents: &[SplashDocument],
) {
    for document in documents {
        let local_age = age - document.delay;
        if local_age <= 0.0 {
            continue;
        }
        let life_alpha = 1.0 - smoothstep(1.07, 1.50, local_age);
        let alpha = document.alpha * fade_out * life_alpha * smoothstep(0.0, 0.03, local_age);
        if alpha <= 0.003 {
            continue;
        }
        let pos = center
            + (document.origin
                + document.velocity * local_age
                + vec2(0.0, 0.5 * document.gravity * local_age * local_age))
                * scale;
        let rotation = document.rotation + document.spin * local_age;
        paint_splash_sheet(
            painter,
            pos,
            document.size * scale,
            rotation,
            SplashSheetStyle {
                alpha,
                seed: document.seed,
                torn: true,
                unit: scale,
            },
        );
    }
}

/// Слой 2: рваные треугольные и четырёхугольные обломки корпуса папки с
/// раскалённой красной кромкой среза.
fn paint_splash_shards(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    age: f32,
    fade_out: f32,
    shards: &[SplashShard],
) {
    for shard in shards {
        let local_age = age - shard.delay;
        if local_age <= 0.0 {
            continue;
        }
        let life_alpha = 1.0 - smoothstep(1.05, 1.50, local_age);
        let alpha = shard.alpha * fade_out * life_alpha * smoothstep(0.0, 0.025, local_age);
        if alpha <= 0.003 {
            continue;
        }
        let pos = center
            + (shard.origin
                + shard.velocity * local_age
                + vec2(0.0, 0.5 * shard.gravity * local_age * local_age))
                * scale;
        let rotation = shard.rotation + shard.spin * local_age;
        let count = usize::from(shard.sides);
        let mut points = Vec::with_capacity(count);
        for point in shard.points.iter().take(count) {
            points.push(pos + rotate_splash_vec(*point, rotation) * scale);
        }
        if points.len() < 3 {
            continue;
        }
        let heat_now = (shard.heat * (1.0 - 0.55 * (local_age / 1.2).min(1.0))).clamp(0.0, 1.0);
        let edge_color = mix_rgb(SPLASH_RED, SPLASH_EMBER, heat_now);
        let mut closed = points.clone();
        closed.push(points[0]);
        painter.add(Shape::line(
            closed,
            Stroke::new(
                (5.0 * scale).max(2.2),
                fade(SPLASH_RED, alpha * (0.10 + 0.12 * heat_now)),
            ),
        ));
        painter.add(Shape::convex_polygon(
            points.clone(),
            fade(shard.fill, alpha),
            Stroke::new((1.35 * scale).max(0.9), fade(edge_color, alpha * 0.95)),
        ));
        painter.line_segment(
            [points[0], points[1]],
            Stroke::new(
                (1.9 * scale).max(1.1),
                fade(SPLASH_WHITE_HOT, alpha * (0.28 + 0.4 * heat_now)),
            ),
        );
    }
}

fn splash_spark_offset(spark: &SplashSpark, age: f32) -> Vec2 {
    let k = (1.0 - (-spark.drag * age).exp()) / spark.drag;
    spark.origin + spark.velocity * k + vec2(0.0, 0.5 * spark.gravity * age * age)
}

/// Слой 3: быстрые алые искры с короткими световыми шлейфами движения.
fn paint_splash_sparks(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    age: f32,
    fade_out: f32,
    sparks: &[SplashSpark],
) {
    for spark in sparks {
        let local_age = age - spark.delay;
        if local_age <= 0.0 || local_age >= spark.life {
            continue;
        }
        let progress = (local_age / spark.life).clamp(0.0, 1.0);
        let alpha = spark.alpha
            * fade_out
            * smoothstep(0.0, 0.02, local_age)
            * (1.0 - smoothstep(0.52, 1.0, progress));
        if alpha <= 0.003 {
            continue;
        }
        let head = center + splash_spark_offset(spark, local_age) * scale;
        let tail_age = (local_age - spark.trail).max(0.0);
        let tail = center + splash_spark_offset(spark, tail_age) * scale;
        let flicker = 0.78 + 0.22 * (local_age * 46.0 + spark.phase).sin().abs();
        let color = mix_rgb(SPLASH_RED, SPLASH_WHITE_HOT, spark.hot * 0.58);
        let trail_alpha = alpha * flicker;
        painter.line_segment(
            [tail, head],
            Stroke::new(
                (spark.width * 2.8 * scale).max(2.2),
                fade(SPLASH_RED, trail_alpha * 0.16),
            ),
        );
        painter.line_segment(
            [tail, head],
            Stroke::new(
                (spark.width * scale).max(1.0),
                fade(color, trail_alpha * 0.92),
            ),
        );
        painter.circle_filled(
            head,
            (spark.width * 1.05 * scale).max(1.2),
            fade(SPLASH_WHITE_HOT, trail_alpha * 0.95),
        );
    }
}

#[derive(Clone, Copy)]
struct SplashSheetStyle {
    alpha: f32,
    seed: u32,
    torn: bool,
    unit: f32,
}

/// Лист бумаги: заливка, светлая верхняя кромка и строки текста. В режиме
/// `torn` строки превращаются в короткие разорванные фрагменты.
fn paint_splash_sheet(
    painter: &Painter,
    center: Pos2,
    size: Vec2,
    rotation: f32,
    style: SplashSheetStyle,
) {
    if style.alpha <= 0.003 {
        return;
    }
    let corners = splash_corners(center, size, rotation);
    painter.add(Shape::convex_polygon(
        corners.to_vec(),
        fade(SPLASH_PAPER, style.alpha * 0.9),
        Stroke::new(
            (1.1 * style.unit).max(0.7),
            fade(SPLASH_PAPER_SHADE, style.alpha * 0.9),
        ),
    ));
    painter.line_segment(
        [corners[0], corners[1]],
        Stroke::new(
            (1.35 * style.unit).max(0.9),
            fade(Color32::from_rgb(0xf6, 0xf0, 0xe7), style.alpha * 0.62),
        ),
    );

    let mut rng = CutRng::new(style.seed);
    let rows = if style.torn {
        3 + rng.index(2)
    } else {
        4 + rng.index(2)
    };
    let half_width = size.x * 0.5;
    let half_height = size.y * 0.5;
    let first_y = -half_height + size.y * 0.30;
    let last_y = half_height - size.y * 0.14;
    for index in 0..rows {
        let t = if rows <= 1 {
            0.5
        } else {
            index as f32 / (rows - 1) as f32
        };
        let y = first_y + (last_y - first_y) * t;
        let (x0, x1) = if style.torn {
            let start = rng.range(-0.38, 0.08) * size.x;
            let length = rng.range(0.18, 0.50) * size.x;
            (start, (start + length).min(half_width * 0.9))
        } else {
            let fraction = if index + 1 == rows {
                0.22
            } else {
                rng.range(0.34, 0.62)
            };
            (-half_width * fraction, half_width * fraction)
        };
        let color = if index == 1 && (style.seed & 7) == 0 {
            fade(SPLASH_RED, style.alpha * 0.72)
        } else {
            fade(SPLASH_INK, style.alpha * 0.72)
        };
        let start = center + rotate_splash_vec(vec2(x0, y), rotation);
        let end = center + rotate_splash_vec(vec2(x1, y), rotation);
        painter.line_segment(
            [start, end],
            Stroke::new((1.25 * style.unit).max(0.8), color),
        );
    }
    if style.torn && (style.seed & 3) == 0 {
        let y = rng.range(-0.16, 0.24) * size.y;
        let x = rng.range(-0.22, 0.14) * size.x;
        let start = center + rotate_splash_vec(vec2(x, y), rotation);
        let end = center + rotate_splash_vec(vec2(x + size.x * 0.19, y + size.y * 0.015), rotation);
        painter.line_segment(
            [start, end],
            Stroke::new(
                (2.0 * style.unit).max(1.2),
                fade(SPLASH_RED, style.alpha * 0.72),
            ),
        );
    }
}

/// Нижний блок: логотип, подзаголовок и плавная красная прогресс-полоса.
fn paint_splash_branding(painter: &Painter, rect: Rect, elapsed: f32, fade_out: f32, scale: f32) {
    let logo_in = smoothstep(0.14, 0.42, elapsed);
    let logo_alpha = logo_in * fade_out;
    let center_x = rect.center().x;
    let footer_y = rect.bottom() - 82.0 * scale;
    if logo_alpha > 0.002 {
        let title_pos = pos2(center_x, footer_y);
        painter.text(
            title_pos,
            Align2::CENTER_CENTER,
            "VOID_CLEANER",
            FontId::monospace(32.5 * scale),
            fade(SPLASH_RED, logo_alpha * 0.22),
        );
        painter.text(
            title_pos,
            Align2::CENTER_CENTER,
            "VOID_CLEANER",
            FontId::monospace(31.0 * scale),
            fade(SPLASH_TITLE, logo_alpha),
        );
        let line_y = footer_y + 18.5 * scale;
        let half_gap = 14.0 * scale;
        let line_half = 152.0 * scale;
        let line_stroke = Stroke::new((1.4 * scale).max(1.0), fade(SPLASH_RED, logo_alpha * 0.68));
        painter.line_segment(
            [
                pos2(center_x - line_half, line_y),
                pos2(center_x - half_gap, line_y),
            ],
            line_stroke,
        );
        painter.line_segment(
            [
                pos2(center_x + half_gap, line_y),
                pos2(center_x + line_half, line_y),
            ],
            line_stroke,
        );
        let diamond = [
            pos2(center_x, line_y - 4.2 * scale),
            pos2(center_x + 5.2 * scale, line_y),
            pos2(center_x, line_y + 4.2 * scale),
            pos2(center_x - 5.2 * scale, line_y),
        ];
        painter.add(Shape::convex_polygon(
            diamond.to_vec(),
            fade(SPLASH_RED, logo_alpha * 0.92),
            Stroke::NONE,
        ));
    }

    let subtitle_alpha = smoothstep(0.24, 0.50, elapsed) * fade_out * 0.9;
    if subtitle_alpha > 0.002 {
        painter.text(
            pos2(center_x, footer_y + 34.0 * scale),
            Align2::CENTER_CENTER,
            "БЕЗОПАСНАЯ ОЧИСТКА  //  КОНТРОЛЬ МЕДИА",
            FontId::proportional((10.5 * scale).max(8.0)),
            fade(SPLASH_MUTED, subtitle_alpha),
        );
    }

    let bar_alpha = smoothstep(0.22, 0.48, elapsed) * fade_out;
    if bar_alpha > 0.002 {
        let bar_center = pos2(center_x, footer_y + 56.0 * scale);
        let bar_width = 330.0 * scale;
        let bar_height = (3.2 * scale).max(2.0);
        let track = Rect::from_center_size(bar_center, vec2(bar_width, bar_height));
        painter.rect_filled(
            track,
            egui::CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(42, 20, 24, (bar_alpha * 255.0).round() as u8),
        );
        let progress = (elapsed / STARTUP_SPLASH_SECONDS).clamp(0.0, 1.0);
        if progress > 0.0 {
            let filled = Rect::from_min_size(
                track.min,
                vec2((track.width() * progress).max(bar_height), bar_height),
            );
            painter.rect_filled(
                filled,
                egui::CornerRadius::same(2),
                fade(SPLASH_RED, bar_alpha * 0.95),
            );
            let head = pos2(track.left() + track.width() * progress, track.center().y);
            painter.circle_filled(head, 6.0 * scale, fade(SPLASH_RED, bar_alpha * 0.22));
            painter.circle_filled(
                head,
                (1.9 * scale).max(1.2),
                fade(SPLASH_WHITE_HOT, bar_alpha * 0.95),
            );
        }
    }

    let hint_alpha = fade_out * 0.55;
    if hint_alpha > 0.002 {
        painter.text(
            pos2(rect.right() - 24.0 * scale, rect.bottom() - 16.0 * scale),
            Align2::RIGHT_CENTER,
            "КЛИК ИЛИ КЛАВИША — ПРОПУСТИТЬ",
            FontId::proportional((8.5 * scale).max(7.5)),
            fade(SPLASH_MUTED, hint_alpha),
        );
    }

    paint_splash_gothic_corners(painter, rect, elapsed, fade_out, scale);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{RawInput, epaint::ClippedShape};

    fn paint_once(add: impl Fn(&Painter)) -> Vec<ClippedShape> {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0));
        let input = RawInput {
            screen_rect: Some(rect),
            ..RawInput::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| add(ui.painter()));
        });
        output.shapes
    }

    fn pixel(image: &ColorImage, x: usize, y: usize) -> Color32 {
        image.pixels[y * image.size[0] + x]
    }

    #[test]
    fn intro_is_short_and_alpha_is_monotonic() {
        assert!((SCAN_INTRO_SECONDS - 0.32).abs() < 0.001);
        let mut previous = 0.0;
        for step in 0..=32 {
            let elapsed = SCAN_INTRO_SECONDS * step as f32 / 32.0;
            let alpha = scan_intro_alpha(elapsed);
            assert!(alpha + 0.0001 >= previous, "alpha dropped at step {step}");
            assert!((0.0..=1.0).contains(&alpha));
            previous = alpha;
        }
        assert!(scan_intro_alpha(0.0) < 0.01);
        assert!(scan_intro_alpha(SCAN_INTRO_SECONDS) > 0.999);
    }

    #[test]
    fn scan_cut_sweeps_then_fades() {
        let heads: Vec<f32> = (0..=8)
            .map(|step| scan_cut_head(SCAN_INTRO_SECONDS * step as f32 / 8.0))
            .collect();
        assert!(heads.windows(2).all(|pair| pair[1] + 0.0001 >= pair[0]));
        assert!(heads[0] < 0.01);
        assert!(heads[heads.len() - 1] > 0.999);
        assert!(scan_cut_alpha(SCAN_INTRO_SECONDS * 0.2) > 0.95);
        assert!(scan_cut_alpha(SCAN_INTRO_SECONDS) < 0.01);
    }

    #[test]
    fn blade_sweep_is_fast_ease_out_expo_and_scar_lasts_045s() {
        assert!((BLADE_STRIKE_SECONDS - 0.16).abs() < 0.001);
        assert!((SCAR_SECONDS - 0.45).abs() < 0.001);
        assert!(ease_out_expo(0.0) < 0.0001);
        assert!((ease_out_expo(1.0) - 1.0).abs() < 0.0001);
        assert!(scan_cut_head(BLADE_STRIKE_SECONDS * 0.5) > 0.94);
        assert!(scan_cut_head(BLADE_STRIKE_SECONDS) > 0.999);
        assert!(scan_cut_head(BLADE_STRIKE_SECONDS * 2.0) > 0.999);
        for step in 1..20 {
            let spawn = step as f32 / 20.0;
            let pass = expo_pass_time(spawn, BLADE_STRIKE_SECONDS);
            assert!((scan_cut_head(pass) - spawn).abs() < 0.002);
        }
    }

    #[test]
    fn impact_shake_is_bounded_harmonic_and_dies_out() {
        assert_eq!(impact_shake(0.0), Vec2::ZERO);
        assert_eq!(impact_shake(0.04), Vec2::ZERO);
        assert_eq!(impact_shake(0.21), Vec2::ZERO);
        let mut peak = 0.0_f32;
        for step in 0..=60 {
            let elapsed = 0.05 + 0.15 * step as f32 / 60.0;
            let offset = impact_shake(elapsed);
            assert!(offset.length() <= 3.001, "shake too strong at {elapsed}");
            peak = peak.max(offset.length());
        }
        assert!((2.6..=3.001).contains(&peak), "peak shake {peak}");
        let early = impact_shake(0.052).length();
        let late = impact_shake(0.19).length();
        assert!(early > 2.5, "early shake {early}");
        assert!(late > 0.0 && late < 1.6, "late shake {late}");
    }

    #[test]
    fn tab_shake_is_short_bounded_and_dies_at_both_ends() {
        assert!((TAB_SHAKE_SECONDS - 0.10).abs() < 0.001);
        for seed in [1_u32, 0x51A7_C0DE, 0xDEAD_BEEF] {
            assert_eq!(tab_impact_shake(-0.01, seed), Vec2::ZERO);
            assert_eq!(tab_impact_shake(TAB_SHAKE_SECONDS, seed), Vec2::ZERO);
            assert_eq!(tab_impact_shake(TAB_SHAKE_SECONDS + 0.01, seed), Vec2::ZERO);
            let mut peak = 0.0_f32;
            for step in 0..=76 {
                let elapsed = TAB_SHAKE_SECONDS * step as f32 / 76.0;
                let offset = tab_impact_shake(elapsed, seed);
                assert!(
                    offset.length() <= 2.001,
                    "tab shake too strong at {elapsed}"
                );
                peak = peak.max(offset.length());
            }
            assert!(peak > 1.5, "tab shake never became visible: {peak}");
            // Импульс стартует на первом кадре и гаснет к 0.10 с.
            assert!(tab_impact_shake(0.0, seed).length() > 1.9);
            assert!(tab_impact_shake(0.09, seed).length() < 0.1);
        }
    }

    #[test]
    fn cyber_scanner_is_018_seconds_and_content_fades_in_012() {
        assert!((SCANNER_SWEEP_SECONDS - 0.18).abs() < 0.0001);
        assert!((TAB_CONTENT_FADE_SECONDS - 0.12).abs() < 0.0001);
        let rect = Rect::from_min_size(pos2(0.0, 20.0), vec2(640.0, 360.0));
        assert_eq!(scanner_sweep_y(rect, -0.01), None);
        assert_eq!(scanner_sweep_y(rect, SCANNER_SWEEP_SECONDS), None);
        let mut previous = f32::NEG_INFINITY;
        for step in 0..18 {
            let elapsed = SCANNER_SWEEP_SECONDS * step as f32 / 18.0;
            let y = scanner_sweep_y(rect, elapsed).expect("scanner must be active inside window");
            assert!(y + 0.0001 >= previous);
            previous = y;
        }
        assert!((scanner_sweep_y(rect, 0.0).unwrap() - rect.top()).abs() < 0.001);
        assert!(scanner_sweep_y(rect, 0.05).unwrap() > rect.center().y);
        assert!(
            scanner_sweep_y(rect, SCANNER_SWEEP_SECONDS * 0.5).unwrap()
                > rect.top() + rect.height() * 0.87
        );
        assert!(tab_content_fade_alpha(0.0) > 0.3);
        assert!(tab_content_fade_alpha(0.06) < tab_content_fade_alpha(0.01));
        assert_eq!(tab_content_fade_alpha(TAB_CONTENT_FADE_SECONDS), 0.0);
        assert_eq!(tab_content_fade_alpha(SCANNER_SWEEP_SECONDS), 0.0);
    }

    #[test]
    fn review_cards_cascade_fade_and_collapse() {
        assert!((REVIEW_CARD_SECONDS - 0.85).abs() < 0.001);
        let total = 5;
        let early = review_card_timing(0.0, 0, total);
        assert_eq!(early.slash, 0.0);
        assert_eq!(early.fade, 1.0);
        assert_eq!(early.collapse, 0.0);

        let done = review_card_timing(REVIEW_FINISH_SECONDS, total - 1, total);
        assert_eq!(done.slash, 1.0);
        assert_eq!(done.fade, 0.0);
        assert_eq!(done.collapse, 1.0);

        let early_first = review_card_timing(0.20, 0, total);
        let early_last = review_card_timing(0.20, total - 1, total);
        assert!(early_first.slash > early_last.slash);
        assert!(early_first.fade >= early_last.fade);
        let late_first = review_card_timing(0.72, 0, total);
        let late_last = review_card_timing(0.72, total - 1, total);
        assert!(late_first.fade < late_last.fade);
        assert!(late_first.collapse > late_last.collapse);
        assert_eq!(
            review_card_timing(REVIEW_FINISH_SECONDS, 0, 1).collapse,
            1.0
        );
    }

    #[test]
    fn freed_counter_counts_up_to_exact_total() {
        let total = 3_500_000_000_u64;
        assert_eq!(freed_count_bytes(0.0, total), 0);
        assert_eq!(freed_count_bytes(FREED_COUNT_SECONDS, total), total);
        assert_eq!(freed_count_bytes(FREED_COUNT_SECONDS * 2.0, total), total);
        let middle = freed_count_bytes(FREED_COUNT_SECONDS * 0.5, total);
        assert!(middle > 0 && middle < total);
        let mut previous = 0;
        for step in 0..=40 {
            let value = freed_count_bytes(FREED_COUNT_SECONDS * step as f32 / 40.0, total);
            assert!(value >= previous);
            previous = value;
        }
        assert_eq!(freed_count_bytes(FREED_COUNT_SECONDS, 0), 0);
    }

    #[test]
    fn freed_banner_holds_result_then_fades() {
        assert_eq!(freed_banner_alpha(0.0), 1.0);
        assert_eq!(freed_banner_alpha(2.0), 1.0);
        let fading = freed_banner_alpha(FREED_BANNER_SECONDS - 0.25);
        assert!(fading > 0.0 && fading < 1.0);
        assert!(freed_banner_alpha(FREED_BANNER_SECONDS) < 0.01);
    }

    #[test]
    fn procedural_textures_have_soft_alpha_falloff() {
        let glow = make_slash_glow_image();
        assert_eq!(glow.size, [GLOW_W, GLOW_H]);
        assert_eq!(glow.pixels.len(), GLOW_W * GLOW_H);
        assert_eq!(pixel(&glow, 0, 0).a(), 0);
        assert_eq!(pixel(&glow, GLOW_W - 1, GLOW_H - 1).a(), 0);
        let core = pixel(&glow, GLOW_W / 2, GLOW_H / 2);
        assert!(core.a() > 190, "glow core alpha {}", core.a());
        assert!(
            core.r() < 240 && core.g() < 240 && core.b() < 240,
            "glow texture must not be blinding white"
        );
        assert!(pixel(&glow, GLOW_W / 2, 1).a() < 12);
        assert!(pixel(&glow, GLOW_W / 2, GLOW_H - 2).a() < 12);
        let mut previous = core.a();
        for y in (GLOW_H / 2)..GLOW_H {
            let alpha = pixel(&glow, GLOW_W / 2, y).a();
            assert!(
                alpha <= previous + 8,
                "glow alpha must soften at y={y}: {alpha} > {previous}"
            );
            previous = alpha;
        }
        let mut variation = 0;
        for y in 0..GLOW_H {
            if pixel(&glow, 40, y).a() != pixel(&glow, 200, y).a() {
                variation += 1;
            }
        }
        assert!(variation > 8, "glow needs organic variation");

        let droplet = make_droplet_image();
        assert_eq!(droplet.size, [DROP_W, DROP_H]);
        assert_eq!(pixel(&droplet, 0, 0).a(), 0);
        let center = pixel(&droplet, DROP_W / 2, DROP_H / 2).a();
        assert!(center > 220, "droplet core alpha {center}");
        let quarter = pixel(&droplet, DROP_W / 2 + 8, DROP_H / 2).a();
        assert!(quarter > 0 && quarter < center);
        let rim = pixel(&droplet, DROP_W / 2 + 11, DROP_H / 2).a();
        assert!(rim > 0 && rim < quarter, "soft rim alpha {rim}");
    }

    #[test]
    fn palette_is_muted_carmine_garnet_and_dusty_pink() {
        assert_eq!(CUT_CARMINE, Color32::from_rgb(0x4D, 0x06, 0x0A));
        assert_eq!(CUT_GARNET, Color32::from_rgb(0x8F, 0x11, 0x18));
        assert_eq!(CUT_THREAD, Color32::from_rgb(0xC9, 0x6A, 0x70));
        assert_eq!(SPLAT_DEEP, Color32::from_rgb(0x3B, 0x02, 0x05));
        assert_eq!(SPLAT_BURGUNDY, Color32::from_rgb(0x6E, 0x08, 0x0E));
        for color in [
            CUT_CARMINE,
            CUT_GARNET,
            CUT_THREAD,
            SPLAT_DEEP,
            SPLAT_BURGUNDY,
        ] {
            assert!(
                color.r().max(color.g()).max(color.b()) <= 0xC9,
                "acid or white channel in {color:?}"
            );
            assert!(color.r() >= color.g() && color.r() >= color.b());
        }
        // Эффективная непрозрачность слоёв приглушена: ~130 / ~170 / ~140.
        assert!((120..=136).contains(&fade(CUT_CARMINE, 0.50).a()));
        assert!((162..=178).contains(&fade(CUT_GARNET, 0.67).a()));
        assert!((132..=150).contains(&fade(CUT_THREAD, 0.55).a()));
    }

    #[test]
    fn cut_params_are_randomized_per_trigger() {
        let a = next_cut_seed();
        let b = next_cut_seed();
        assert_ne!(a, b, "each trigger must get a fresh seed");

        let rect = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0));
        let mut directions = [0_usize; 3];
        let mut bends = [0_usize; 2];
        let mut sweeps: Vec<f32> = Vec::new();
        let mut delays: Vec<f32> = Vec::new();
        let mut spans: Vec<f32> = Vec::new();
        for seed in 1..=240_u32 {
            let p = CutParams::new(rect, seed);
            let delta = p.ctrl[2] - p.ctrl[0];
            if delta.y < 0.0 {
                directions[2] += 1;
            } else if delta.x > 0.0 {
                directions[0] += 1;
            } else {
                directions[1] += 1;
            }
            // Знак кривизны: куда контрольная точка смещена от хорды.
            let chord = p.ctrl[2] - p.ctrl[0];
            let to_ctrl = p.ctrl[1] - p.ctrl[0];
            let cross = chord.x * to_ctrl.y - chord.y * to_ctrl.x;
            bends[usize::from(cross > 0.0)] += 1;
            sweeps.push(p.sweep_time);
            delays.push(p.delay);
            spans.push(p.length);
            assert!(
                (15.0_f32.to_radians()..=75.0_f32.to_radians())
                    .contains(&delta.y.abs().atan2(delta.x.abs()))
            );
        }
        assert!(directions.iter().all(|count| *count > 10), "{directions:?}");
        assert!(bends.iter().all(|count| *count > 30), "{bends:?}");
        let spread = |values: &[f32]| {
            values.iter().copied().fold(f32::MIN, f32::max)
                - values.iter().copied().fold(f32::MAX, f32::min)
        };
        assert!(spread(&sweeps) > 0.04, "sweep time should vary");
        assert!(spread(&delays) > 0.03, "delay should vary");
        assert!(spread(&spans) > 150.0, "cloth length should vary");
        assert!(spans.iter().all(|length| *length > 100.0));

        let p = CutParams::new(rect, 0xC0FF_EE11);
        assert!((1..=2).contains(&p.micro_count));
        assert!(p.particle_count <= MAX_BLOOD_PARTICLES);
        let mut splashes = 0;
        let mut drips = 0;
        for particle in &p.particles[..p.particle_count] {
            assert!(matches!(particle.color, SPLAT_DEEP | SPLAT_BURGUNDY));
            match particle.fraction {
                BloodFraction::Drip => {
                    drips += 1;
                    assert!((12.0..=25.0).contains(&particle.slide));
                    assert!(particle.slide_time > 0.0);
                    assert!(particle.radius >= 2.0);
                }
                BloodFraction::Splash => {
                    splashes += 1;
                    assert!((0.8..=4.6).contains(&particle.radius));
                    assert!(particle.gravity > 0.0 && particle.drag > 0.0);
                }
            }
        }
        assert!((SPLASH_MIN..=SPLASH_MAX).contains(&splashes));
        assert!((DRIP_MIN..=DRIP_MAX).contains(&drips));
        assert_eq!(p.particle_count, splashes + drips);
        // Микро-росчерки смещены от основной дуги, но остаются рядом с ней.
        for stroke in p.micro.iter().take(p.micro_count) {
            assert!(stroke.offset.abs() > 0.0);
            assert!(stroke.offset.abs() <= p.trail_half_width * 0.97);
            assert!(stroke.end > stroke.start);
        }
    }

    #[test]
    fn animation_painters_emit_textured_meshes_without_panicking() {
        let shapes = paint_once(|painter| {
            paint_scan_sigil(
                painter,
                Rect::from_min_size(pos2(20.0, 20.0), vec2(300.0, 300.0)),
                1.25,
            );
            paint_scan_cut(
                painter,
                Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 600.0)),
                0.12,
                0xDEAD_BEEF,
            );
            let card = Rect::from_min_size(pos2(30.0, 380.0), vec2(760.0, 90.0));
            let clipped = painter.with_clip_rect(card);
            paint_blade_slash(&clipped, card, 0.55, 0.8);
        });
        assert!(
            shapes.len() > 18,
            "expected textured animation shapes, got {}",
            shapes.len()
        );
        let meshes: Vec<&egui::Mesh> = shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Mesh(mesh) => Some(mesh.as_ref()),
                _ => None,
            })
            .collect();
        assert!(meshes.len() >= 2, "expected textured meshes");
        assert!(
            meshes
                .iter()
                .any(|mesh| mesh.texture_id != TextureId::default()),
            "animation must use the procedural textures"
        );
    }

    #[test]
    fn zero_and_out_of_range_inputs_are_safe() {
        let baseline = paint_once(|_| {});
        let shapes = paint_once(|painter| {
            paint_scan_sigil(
                painter,
                Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 0.0)),
                0.0,
            );
            paint_scan_cut(painter, Rect::ZERO, 99.0, 1);
            paint_scan_cut(painter, Rect::ZERO, 0.1, 1);
            let card = Rect::from_min_size(pos2(10.0, 10.0), vec2(200.0, 40.0));
            paint_blade_slash(painter, card, 0.0, 1.0);
            paint_blade_slash(painter, card, 2.0, -1.0);
            paint_blade_slash_at(painter, card, 0.0, 1.0, 0.5, 1);
            paint_blade_slash_at(painter, Rect::ZERO, 1.0, 1.0, 0.5, 1);
        });
        assert_eq!(shapes.len(), baseline.len());
    }

    #[test]
    fn blood_spray_is_drawn_during_flight_and_gone_by_the_end() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 600.0));
        let early = paint_once(|painter| paint_scan_cut(painter, rect, 0.10, 0x51A7_C0DE));
        let flying = paint_once(|painter| paint_scan_cut(painter, rect, 0.50, 0x51A7_C0DE));
        let late = paint_once(|painter| paint_scan_cut(painter, rect, 0.90, 0x51A7_C0DE));
        let finished =
            paint_once(|painter| paint_scan_cut(painter, rect, SCAN_CUT_SECONDS, 0x51A7_C0DE));
        let baseline = paint_once(|_| {});
        assert!(early.len() > 6, "early shapes {}", early.len());
        assert!(
            flying.len() > 20,
            "expected textured blood drops, got {}",
            flying.len()
        );
        assert!(late.len() > 2, "late shapes {}", late.len());
        assert_eq!(
            finished.len(),
            baseline.len(),
            "effect must stop after SCAN_CUT_SECONDS"
        );
        assert!(baseline.len() <= 2);
    }

    #[test]
    fn card_cut_and_scar_render_across_the_animation() {
        let card = Rect::from_min_size(pos2(30.0, 30.0), vec2(760.0, 92.0));
        let baseline = paint_once(|_| {});
        let mut counts = Vec::new();
        for step in [0_i32, 5, 12, 25, 45, 70, 84] {
            let local = step as f32 / 100.0;
            let timing = review_card_timing_seeded(local * REVIEW_CARD_SECONDS, 0, 1, 0xB10D);
            let shapes = paint_once(|painter| {
                paint_blade_slash_at(
                    painter,
                    card,
                    timing.slash,
                    timing.fade,
                    timing.local,
                    timing.seed,
                );
            });
            if step == 0 {
                assert_eq!(
                    shapes.len(),
                    baseline.len(),
                    "card cut must not start before its time"
                );
            } else if step < 84 {
                assert!(
                    shapes.len() > 3,
                    "step {step} rendered {} shapes",
                    shapes.len()
                );
            }
            counts.push(shapes.len());
        }
        assert!(counts[2] > 10, "blood should fly during early card cut");
    }

    #[test]
    fn system_results_animation_has_four_fading_stages() {
        let mut seen = [false; SYSTEM_STAGE_COUNT];
        for step in 0..280 {
            let elapsed = step as f32 / 100.0;
            let (index, alpha, scale) = system_stage_state(elapsed);
            assert!(index < SYSTEM_STAGE_COUNT, "no stage at {elapsed}");
            assert!((0.0..=1.0).contains(&alpha));
            assert!((0.92..=1.0001).contains(&scale));
            seen[index] = true;
            if step == 0 {
                assert!(alpha < 0.01);
            }
        }
        assert_eq!(seen, [true; SYSTEM_STAGE_COUNT]);
        assert!(
            system_stage_state(0.35).1 > 0.99,
            "stage must be readable at its center"
        );
        assert_eq!(system_stage_state(SYSTEM_RESULTS_SECONDS).1, 0.0);
        assert!((SYSTEM_STAGE_SECONDS * 4.0 - SYSTEM_RESULTS_SECONDS).abs() < 1e-4);
    }

    #[test]
    fn startup_splash_lasts_two_seconds_with_58_second_burst() {
        assert!((STARTUP_SPLASH_SECONDS - 2.0).abs() < f32::EPSILON);
        assert!((STARTUP_SPLASH_FADE_SECONDS - 0.35).abs() < f32::EPSILON);
        assert!((STARTUP_SPLASH_BURST_SECONDS - 0.58).abs() < f32::EPSILON);
        let mut splash = StartupSplash::new();
        assert!(splash.is_pending());
        assert!(!splash.is_active());
        splash.start(10.0);
        assert!(splash.is_active());
        assert_eq!(splash.documents.len(), STARTUP_SPLASH_DOCUMENT_COUNT);
        assert_eq!(splash.shards.len(), STARTUP_SPLASH_SHARD_COUNT);
        assert_eq!(splash.sparks.len(), STARTUP_SPLASH_SPARK_COUNT);
        assert_eq!(splash.fragment_count(), STARTUP_SPLASH_FRAGMENT_COUNT);
        assert_eq!(splash.fragment_count(), 127);
        assert!(splash.documents.len().abs_diff(24) <= 1);
        assert!(splash.shards.len().abs_diff(48) <= 1);
        assert!(splash.sparks.len().abs_diff(55) <= 1);
        assert!(splash.shards.iter().any(|shard| shard.sides == 3));
        assert!(splash.shards.iter().any(|shard| shard.sides == 4));
        assert!(splash.progress(10.0).abs() < 1e-6);

        assert!(splash.advance(11.0), "half-time must still be active");
        assert!((splash.progress(11.0) - 0.5).abs() < 0.001);
        assert!(splash.advance(11.999), "must not finish before 2.0 s");
        assert!(splash.is_active());
        assert!(!splash.advance(12.0), "must finish exactly at 2.0 s");
        assert!(splash.is_done());
        assert!(splash.progress(12.0) > 0.9999);
        assert!(!splash.is_active());
    }

    #[test]
    fn startup_splash_can_be_skipped_early_and_never_restarts() {
        let mut splash = StartupSplash::new();
        splash.skip();
        assert!(splash.is_done());
        splash.start(1.0);
        assert!(!splash.is_active(), "skipped splash must stay hidden");

        let mut running = StartupSplash::new();
        running.start(5.0);
        assert!(running.is_active());
        running.skip();
        assert!(running.is_done());
        assert!(!running.is_active());
        assert!(!running.advance(5.01));
        assert!(running.is_done());
    }

    #[test]
    fn startup_splash_paints_matrix_folder_branding_and_fragments() {
        let mut splash = StartupSplash::new();
        splash.start(0.0);
        let early = paint_once(|painter| {
            splash.paint(
                painter,
                Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0)),
                0.45,
            );
        });
        let burst = paint_once(|painter| {
            splash.paint(
                painter,
                Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0)),
                0.78,
            );
        });
        let has_text = |shapes: &[ClippedShape], needle: &str| {
            shapes.iter().any(|clipped| {
                matches!(
                    &clipped.shape,
                    Shape::Text(text) if text.galley.text().contains(needle)
                )
            })
        };
        assert!(early.len() > 100, "matrix and folder must be dense");
        assert!(
            has_text(&early, "DUP // 0xFA"),
            "folder marking must be painted"
        );
        assert!(
            has_text(&early, "VOID_CLEANER"),
            "logo must be painted before the cut"
        );
        assert!(has_text(&early, "0"), "matrix hex glyphs must be painted");
        assert!(
            burst.len() > STARTUP_SPLASH_FRAGMENT_COUNT,
            "burst must draw all three debris layers"
        );
    }
}
