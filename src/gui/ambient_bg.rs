//! Ambient-фон рабочей области: три слоя параллакса, векторные HUD-мотивы по
//! темам подвкладок и рассеивающийся след курсора из hex-токенов.
//!
//! Модуль только рисует. Он вызывается до виджетов панели, поэтому карточки,
//! таблицы и текст всегда остаются поверх фона; бизнес-логика не затрагивается.

use super::*;
use crate::fx::TabKind;
use egui::{FontId, Painter, Pos2, Rect, Shape, Stroke, Vec2, pos2, vec2};

fn stroke(width: f32, color: Color32) -> Stroke {
    Stroke::new(width, color)
}

const TAU: f32 = std::f32::consts::TAU;
/// Количество компактных мотивов среднего слоя.
const MOTIF_COUNT: u32 = 6;
/// Ёмкость кольцевого буфера следа курсора.
const TRAIL_CAP: usize = 20;
/// Время жизни одной hex-частицы, секунды.
const TRAIL_LIFE: f32 = 0.65;
/// Кегль hex-токенов следа.
const TRAIL_FONT_PX: f32 = 9.0;
/// Максимальная прозрачность hex-токена у момента рождения.
const TRAIL_ALPHA: f32 = 32.0;
/// Радиус мягкой подсветки мотивов рядом с курсором.
const PROXIMITY_RADIUS: f32 = 150.0;
/// Hex-символы в духе BLAKE3 и радарной HUD-эстетики.
const HEX_TOKENS: [&str; 6] = ["0x", "AF", "1C", "8E", "B4", "00"];
/// Минимальное расстояние между центрами мотивов среднего слоя.
const MIN_MOTIF_SEPARATION: f32 = 240.0;
/// Размер компактного мотива относительно прежнего крупного силуэта.
const MOTIF_SCALE: f32 = 0.60;
/// Дополнительное приглушение мотивов в центральной зоне заголовков.
const TITLE_ZONE_ATTENUATION: f32 = 0.55;

/// Частица следа курсора. Одна запись кольцевого буфера.
#[derive(Clone, Copy)]
struct HexParticle {
    pos: Pos2,
    vel: Vec2,
    born: f32,
    token: u8,
    curve: f32,
}

impl Default for HexParticle {
    fn default() -> Self {
        Self {
            pos: pos2(0.0, 0.0),
            vel: Vec2::ZERO,
            born: f32::NEG_INFINITY,
            token: 0,
            curve: 0.0,
        }
    }
}

/// Лёгкое состояние фона: часы, кольцевой буфер частиц и позиция последнего
/// спавна. Хранится в temp-data `egui::Context`, поэтому не аллоцирует каждый кадр.
#[derive(Clone, Copy)]
struct AmbientState {
    elapsed: f32,
    last_time: f64,
    has_time: bool,
    last_spawn: Pos2,
    last_spawn_at: f32,
    spawn_counter: u32,
    particles: [HexParticle; TRAIL_CAP],
    write: usize,
}

impl Default for AmbientState {
    fn default() -> Self {
        Self {
            elapsed: 0.0,
            last_time: 0.0,
            has_time: false,
            last_spawn: pos2(-10_000.0, -10_000.0),
            last_spawn_at: -1.0,
            spawn_counter: 0,
            particles: [HexParticle::default(); TRAIL_CAP],
            write: 0,
        }
    }
}

/// Краска мотива: один цвет и одна альфа. Внешние свечения не используются —
/// каждый мотив рисуется одиночным ультратонким штрихом.
#[derive(Clone, Copy)]
struct Ink {
    inner_rgb: (u8, u8, u8),
    inner_alpha: f32,
}

impl Ink {
    fn inner(self) -> Color32 {
        rgba(self.inner_rgb, self.inner_alpha)
    }

    fn inner_scaled(self, factor: f32) -> Color32 {
        rgba(self.inner_rgb, self.inner_alpha * factor)
    }

    fn inner_with_alpha(self, alpha: f32) -> Color32 {
        rgba(self.inner_rgb, alpha)
    }
}

fn rgba(rgb: (u8, u8, u8), alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(rgb.0, rgb.1, rgb.2, alpha.round().clamp(0.0, 255.0) as u8)
}

/// Детерминированный хэш 0…1: даёт стабильную раскладку без аллокаций и RNG.
fn hash01(mut n: u32) -> f32 {
    n ^= n >> 16;
    n = n.wrapping_mul(0x7feb_352d);
    n ^= n >> 15;
    n = n.wrapping_mul(0x846c_a68b);
    n ^= n >> 16;
    (n & 0xFFFF) as f32 / 65535.0
}

fn at(center: Pos2, x: f32, y: f32, rot: f32) -> Pos2 {
    let (sin, cos) = rot.sin_cos();
    center + vec2(x * cos - y * sin, x * sin + y * cos)
}

fn polar(center: Pos2, radius: f32, angle: f32) -> Pos2 {
    center + vec2(angle.cos(), angle.sin()) * radius
}

fn arc_points(center: Pos2, radius: f32, from: f32, to: f32, segments: u32) -> Vec<Pos2> {
    let n = segments.max(2);
    (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            polar(center, radius, from + (to - from) * t)
        })
        .collect()
}

/// Точка на ломаной по нормированному параметру 0…1.
fn polyline_point(points: &[Pos2], t: f32) -> Pos2 {
    if points.is_empty() {
        return Pos2::ZERO;
    }
    let segments = points.len() - 1;
    if segments == 0 {
        return points[0];
    }
    let scaled = t.clamp(0.0, 0.999_999) * segments as f32;
    let index = scaled.floor() as usize;
    let frac = scaled - index as f32;
    let delta = points[index + 1] - points[index];
    points[index] + delta * frac
}

// ---------------------------------------------------------------------------
// Одиночные ультратонкие штрихи 1.0 px — без внешнего свечения.
// ---------------------------------------------------------------------------

fn ring(painter: &Painter, center: Pos2, radius: f32, ink: Ink) {
    painter.circle_stroke(center, radius, stroke(1.0, ink.inner()));
}

fn line_pair(painter: &Painter, from: Pos2, to: Pos2, ink: Ink) {
    painter.line_segment([from, to], stroke(1.0, ink.inner()));
}

fn path_pair(painter: &Painter, points: &[Pos2], closed: bool, ink: Ink) {
    if points.len() < 2 {
        return;
    }
    let mut path = points.to_vec();
    if closed {
        path.push(points[0]);
    }
    painter.add(Shape::line(path, stroke(1.0, ink.inner())));
}

fn fill_quad(painter: &Painter, corners: [Pos2; 4], color: Color32) {
    painter.add(Shape::convex_polygon(corners.to_vec(), color, Stroke::NONE));
}

fn rect_corners(center: Pos2, cx: f32, cy: f32, hw: f32, hh: f32, rot: f32) -> [Pos2; 4] {
    [
        at(center, cx - hw, cy - hh, rot),
        at(center, cx + hw, cy - hh, rot),
        at(center, cx + hw, cy + hh, rot),
        at(center, cx - hw, cy + hh, rot),
    ]
}

// ---------------------------------------------------------------------------
// Векторные мотивы (средний слой).
// ---------------------------------------------------------------------------

/// ВИДЕО: кинокадры с перфорацией, уголками видоискателя, пульсирующим REC и
/// микро-тиками таймкода.
fn paint_film(painter: &Painter, center: Pos2, s: f32, rot: f32, time: f32, ink: Ink) {
    let w = s * 1.45;
    let h = s * 0.95;
    // Два наложенных кадра плёнки.
    for (shift_x, shift_y) in [(0.0_f32, 0.0_f32), (s * 0.16, s * 0.13)] {
        let origin = at(center, shift_x, shift_y, rot);
        let frame = rect_corners(origin, 0.0, 0.0, w, h, rot);
        path_pair(painter, &frame, true, ink);
        let window = rect_corners(origin, 0.0, 0.0, w * 0.62, h * 0.68, rot);
        path_pair(painter, &window, true, ink);
        // Перфорация слева и справа.
        for side in [-1.0_f32, 1.0] {
            for i in 0..5 {
                let y = -h + (i as f32 + 0.5) * (2.0 * h / 5.0);
                let hole = rect_corners(origin, side * w * 0.80, y, w * 0.055, h * 0.07, rot);
                fill_quad(painter, hole, ink.inner());
            }
        }
    }
    // Уголки видоискателя.
    for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let bx = sx * w * 1.14;
        let by = sy * h * 1.14;
        let arm = s * 0.24;
        line_pair(
            painter,
            at(center, bx, by, rot),
            at(center, bx - sx * arm, by, rot),
            ink,
        );
        line_pair(
            painter,
            at(center, bx, by, rot),
            at(center, bx, by - sy * arm, rot),
            ink,
        );
    }
    // Пульсирующий REC.
    let pulse = 0.5 + 0.5 * (time * 1.04).sin();
    let rec = at(center, -w * 0.88, -h * 1.32, rot);
    painter.circle_filled(
        rec,
        2.4,
        ink.inner_with_alpha(ink.inner_alpha + 6.0 * pulse),
    );
    painter.text(
        at(center, -w * 0.62, -h * 1.32, rot),
        Align2::LEFT_CENTER,
        "REC",
        FontId::monospace(8.0),
        ink.inner_scaled(0.85),
    );
    // Микро-тики таймкода по нижней кромке.
    let ticks = 13;
    for i in 0..ticks {
        let t = i as f32 / (ticks - 1) as f32;
        let x = -w * 0.62 + t * w * 1.24;
        let y = h * 0.93;
        let len = if i % 4 == 0 { s * 0.13 } else { s * 0.07 };
        line_pair(
            painter,
            at(center, x, y, rot),
            at(center, x, y - len, rot),
            ink,
        );
    }
}

/// ФОТО: лепестки диафрагмы, тики фокус-кольца и дуга блика линзы.
fn paint_aperture(painter: &Painter, center: Pos2, s: f32, rot: f32, blades: u32, ink: Ink) {
    let blades = blades.clamp(6, 8);
    let step = TAU / blades as f32;
    let outer = s * 0.95;
    ring(painter, center, outer, ink);
    ring(painter, center, outer * 0.90, ink);
    ring(painter, center, s * 0.62, ink);
    // Тики кольца фокусировки.
    let ticks = 28;
    for i in 0..ticks {
        let a = rot * 0.35 + i as f32 * TAU / ticks as f32;
        let inner = if i % 4 == 0 {
            outer * 0.90
        } else {
            outer * 0.95
        };
        line_pair(
            painter,
            polar(center, outer, a),
            polar(center, inner, a),
            ink,
        );
    }
    // Лепестки ирисовой диафрагмы.
    let r_out = s * 0.76;
    let r_in = s * 0.34;
    for i in 0..blades {
        let a0 = rot + i as f32 * step;
        let a1 = a0 + step * 0.98;
        line_pair(
            painter,
            polar(center, r_out, a0),
            polar(center, r_in, a1),
            ink,
        );
    }
    let opening: Vec<Pos2> = (0..blades)
        .map(|i| polar(center, r_in, rot + i as f32 * step + step * 0.5))
        .collect();
    path_pair(painter, &opening, true, ink);
    // Дуга блика линзы.
    let glint = arc_points(center, s * 0.84, -2.35, -1.35, 14);
    painter.add(Shape::line(glint, stroke(1.0, ink.inner())));
    painter.circle_filled(center, s * 0.045, ink.inner());
}

/// МУЗЫКА: концентрические бороздки винила, блик и пульсирующие 5-полосные
/// эквалайзеры.
fn paint_vinyl(painter: &Painter, center: Pos2, s: f32, rot: f32, time: f32, index: u32, ink: Ink) {
    ring(painter, center, s, ink);
    for i in 1..7 {
        let r = s * (0.42 + i as f32 * 0.085);
        painter.circle_stroke(center, r, stroke(1.0, ink.inner_scaled(0.82)));
    }
    ring(painter, center, s * 0.36, ink);
    ring(painter, center, s * 0.14, ink);
    painter.circle_filled(center, s * 0.035, ink.inner());
    // Радиальные насечки бороздок.
    let ticks = 18;
    for i in 0..ticks {
        let a = rot + i as f32 * TAU / ticks as f32;
        line_pair(
            painter,
            polar(center, s * 0.90, a),
            polar(center, s * 0.96, a),
            ink,
        );
    }
    // Зеркальная дуга.
    painter.add(Shape::line(
        arc_points(center, s * 0.86, -2.0, -1.05, 16),
        stroke(1.0, ink.inner()),
    ));
    // Два кластера по 5 полос гармонического эквалайзера.
    for cluster in [-1.0_f32, 1.0] {
        for bar in 0..5 {
            let phase =
                time * (0.88 + bar as f32 * 0.14) + index as f32 * 0.9 + bar as f32 * 0.8 + cluster;
            let amp = 0.35 + 0.65 * (0.5 + 0.5 * phase.sin());
            let height = s * (0.10 + 0.42 * amp);
            let x = cluster * s * 1.30 + (bar as f32 - 2.0) * s * 0.13;
            let base_y = s * 0.95;
            painter.line_segment(
                [
                    at(center, x, base_y, 0.0),
                    at(center, x, base_y - height, 0.0),
                ],
                stroke(1.0, ink.inner()),
            );
        }
    }
}

/// ДОКУМЕНТЫ: листы с загнутым углом, разлинованный текст и штамп BLAKE3/HASH.
fn paint_document(painter: &Painter, center: Pos2, s: f32, rot: f32, hash_label: &str, ink: Ink) {
    let w = s * 0.72;
    let h = s * 0.98;
    let fold = s * 0.30;
    // Задний лист стопки.
    let back = rect_corners(at(center, s * 0.20, -s * 0.14, rot), 0.0, 0.0, w, h, rot);
    path_pair(painter, &back, true, ink);
    // Основной лист с загнутым углом.
    let sheet = [
        at(center, -w, -h, rot),
        at(center, w - fold, -h, rot),
        at(center, w, -h + fold, rot),
        at(center, w, h, rot),
        at(center, -w, h, rot),
    ];
    path_pair(painter, &sheet, true, ink);
    line_pair(
        painter,
        at(center, w - fold, -h, rot),
        at(center, w - fold, -h + fold, rot),
        ink,
    );
    line_pair(
        painter,
        at(center, w - fold, -h + fold, rot),
        at(center, w, -h + fold, rot),
        ink,
    );
    // Разлинованный текст.
    for i in 0..5 {
        let y = -h * 0.45 + i as f32 * h * 0.24;
        let right = if i == 4 { w * 0.46 } else { w * 0.70 };
        painter.line_segment(
            [at(center, -w * 0.72, y, rot), at(center, right, y, rot)],
            stroke(1.0, ink.inner_scaled(0.85)),
        );
    }
    // Штамп хэша в правом нижнем углу.
    let stamp = rect_corners(
        at(center, w * 0.46, h * 0.74, rot),
        0.0,
        0.0,
        w * 0.40,
        h * 0.14,
        rot,
    );
    path_pair(painter, &stamp, true, ink);
    painter.text(
        at(center, w * 0.46, h * 0.74, rot),
        Align2::CENTER_CENTER,
        hash_label,
        FontId::monospace(7.5),
        ink.inner(),
    );
}

/// ОЧИСТКА / БИТЫЕ ФАЙЛЫ / АНАЛИЗ МЕСТА / ХВОСТЫ / APPDATA: шестерни с
/// зубьями, спицами и хабом, расходящиеся кольца сонара и растворяющиеся
/// пиксель-квадраты кэша.
fn paint_gears(painter: &Painter, center: Pos2, s: f32, rot: f32, time: f32, index: u32, ink: Ink) {
    let teeth = 12u32;
    let r_out = s * 0.92;
    let r_root = s * 0.76;
    let step = TAU / teeth as f32;
    let mut gear = Vec::with_capacity((teeth * 4) as usize);
    for i in 0..teeth {
        let a = rot + i as f32 * step;
        gear.push(polar(center, r_out, a));
        gear.push(polar(center, r_out, a + step * 0.45));
        gear.push(polar(center, r_root, a + step * 0.52));
        gear.push(polar(center, r_root, a + step * 0.96));
    }
    path_pair(painter, &gear, true, ink);
    ring(painter, center, r_root, ink);
    ring(painter, center, r_root * 0.72, ink);
    ring(painter, center, r_root * 0.24, ink);
    painter.circle_filled(center, r_root * 0.09, ink.inner());
    let spokes = if index % 2 == 0 { 4u32 } else { 6u32 };
    for i in 0..spokes {
        let a = rot + i as f32 * TAU / spokes as f32;
        line_pair(
            painter,
            polar(center, r_root * 0.30, a),
            polar(center, r_root * 0.70, a),
            ink,
        );
    }
    // Расходящиеся кольца сонара.
    let phase = (time * 0.088 + index as f32 * 0.31).fract();
    for k in 0..3 {
        let ph = (phase + k as f32 / 3.0).fract();
        let radius = s * (1.02 + 0.42 * ph);
        let alpha = ink.inner_alpha * (1.0 - ph) * 0.8;
        painter.circle_stroke(center, radius, stroke(1.0, rgba(ink.inner_rgb, alpha)));
    }
    // Растворяющиеся пиксель-квадраты кэша.
    for k in 0..4u32 {
        let hx = hash01(index * 97 + k * 13 + 3);
        let hy = hash01(index * 53 + k * 29 + 7);
        let ph = (time * 0.064 + hx).fract();
        let angle = hy * TAU;
        let distance = s * (0.25 + 0.95 * ph);
        let pos = center + vec2(angle.cos(), angle.sin()) * distance;
        let size = s * (0.035 + 0.03 * hy) * (1.0 - ph * 0.6);
        let alpha = ink.inner_alpha * (1.0 - ph) * 0.9;
        painter.rect_filled(
            Rect::from_center_size(pos, vec2(size, size)),
            CornerRadius::ZERO,
            rgba(ink.inner_rgb, alpha),
        );
    }
}

fn paint_folder_node(painter: &Painter, center: Pos2, s: f32, rot: f32, ink: Ink) {
    let body = rect_corners(center, 0.0, s * 0.04, s * 0.28, s * 0.16, rot);
    path_pair(painter, &body, true, ink);
    let tab = rect_corners(
        at(center, -s * 0.17, -s * 0.17, rot),
        0.0,
        0.0,
        s * 0.11,
        s * 0.055,
        rot,
    );
    path_pair(painter, &tab, true, ink);
    painter.line_segment(
        [
            at(center, -s * 0.16, s * 0.04, rot),
            at(center, s * 0.16, s * 0.04, rot),
        ],
        stroke(1.0, ink.inner_scaled(0.85)),
    );
}

/// СОРТИРОВКА: тактические маршруты между мини-папками и бегущие по линиям
/// импульсы-пакеты данных.
fn paint_routing(
    painter: &Painter,
    center: Pos2,
    s: f32,
    rot: f32,
    time: f32,
    index: u32,
    ink: Ink,
) {
    let start = at(center, -s * 1.28, 0.0, rot);
    paint_folder_node(painter, start, s, rot, ink);
    let targets = [-s * 0.70_f32, 0.0, s * 0.70];
    for (k, ty) in targets.iter().enumerate() {
        let target = at(center, s * 1.12, *ty, rot);
        // Маршрут: от источника к шине, затем ортогональный поворот к цели.
        let mut route = vec![start];
        if ty.abs() > 0.01 {
            route.push(at(center, -s * 0.48, 0.0, rot));
            route.push(at(center, -s * 0.48, *ty, rot));
        }
        route.push(target);
        path_pair(painter, &route, false, ink);
        paint_folder_node(painter, target, s, rot, ink);
        // Импульс пакета данных, скользящий по маршруту.
        let t = (time * 0.152 + k as f32 * 0.37 + index as f32 * 0.21).fract();
        let pulse = polyline_point(&route, t);
        let trail = polyline_point(&route, (t - 0.035).max(0.0));
        painter.line_segment([trail, pulse], stroke(1.0, ink.inner()));
        painter.circle_filled(pulse, 2.6, ink.inner_with_alpha(ink.inner_alpha + 4.0));
        painter.circle_filled(pulse, 1.2, ink.inner_with_alpha(ink.inner_alpha + 8.0));
    }
}

/// Раскладка мотивов по секторам: 3×2 или 2×3 с лёгким шахматным сдвигом
/// колонок. Возвращает только позиции, гарантированно разнесённые минимум на
/// `MIN_MOTIF_SEPARATION`; в слишком малой области мотивы не рисуются вовсе —
/// лучше пусто, чем наложение.
fn motif_centers(rect: Rect) -> Vec<Pos2> {
    const MARGIN: f32 = 64.0;
    let inner = Rect::from_min_max(
        rect.min + vec2(MARGIN, MARGIN + 24.0),
        rect.max - vec2(MARGIN, MARGIN),
    );
    if inner.width() < MIN_MOTIF_SEPARATION || inner.height() < MIN_MOTIF_SEPARATION {
        return Vec::new();
    }
    for (cols, rows) in [(3usize, 2usize), (2usize, 3usize)] {
        let step_x = inner.width() / (cols - 1) as f32;
        let step_y = inner.height() / (rows - 1) as f32;
        if step_x < MIN_MOTIF_SEPARATION || step_y < MIN_MOTIF_SEPARATION {
            continue;
        }
        // Сдвиг ограничен запасом сверх минимальной дистанции, поэтому
        // соседние по вертикали центры всё равно остаются не ближе 240 px.
        let shift = ((step_y - MIN_MOTIF_SEPARATION) * 0.35).min(18.0);
        let mut centers = Vec::with_capacity(cols * rows);
        for row in 0..rows {
            for col in 0..cols {
                let mut center = pos2(
                    inner.left() + step_x * col as f32,
                    inner.top() + step_y * row as f32,
                );
                if col % 2 == 1 {
                    center.y += if row % 2 == 0 { shift } else { -shift };
                }
                centers.push(center);
            }
        }
        let separated = centers.iter().enumerate().all(|(i, a)| {
            centers
                .iter()
                .skip(i + 1)
                .all(|b| a.distance(*b) >= MIN_MOTIF_SEPARATION)
        });
        if separated {
            return centers;
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Публичная точка входа.
// ---------------------------------------------------------------------------

/// Рисует ambient-фон под содержимым рабочей области.
///
/// * `Full` / `BackgroundOnly` — плавный параллакс, пульсация мотивов и след;
/// * `Off` — статичная композиция без следа курсора и прокрутки фаз.
///
/// Вызывается до виджетов панели, поэтому не перекрывает карточки и текст.
pub(super) fn draw(ui: &Ui, tab_kind: TabKind, anim_mode: AnimationMode) {
    let rect = ui.max_rect().intersect(ui.clip_rect());
    if rect.width() < 120.0 || rect.height() < 100.0 {
        return;
    }
    // Прежний painter из `fx.rs` заменён этим модулем, но его код остаётся в
    // проекте нетронутым: ссылка на функцию держит старые помощники
    // достижимыми для dead-code анализа и при этом ничего не рисует.
    let _legacy_watermark: fn(&Ui, TabKind, AnimationMode) = fx::draw_tab_watermark_bg;
    let animated = anim_mode != AnimationMode::Off;
    let ctx = ui.ctx();
    let now = ui.input(|input| input.time);
    let state_id = egui::Id::new("vd_ambient_parallax_state");
    let mut state = ctx.data(|data| data.get_temp::<AmbientState>(state_id).unwrap_or_default());

    // Часы обновляются всегда, чтобы переключение режима не сбрасывало фазу.
    let dt = if state.has_time {
        ((now - state.last_time) as f32).clamp(0.0, 0.1)
    } else {
        0.0
    };
    state.elapsed = (state.elapsed + dt).max(0.0);
    state.last_time = now;
    state.has_time = true;
    let elapsed = state.elapsed;
    let time = if animated { elapsed } else { 0.0 };
    let pointer = ui
        .input(|input| input.pointer.hover_pos())
        .filter(|pos| rect.contains(*pos));

    // Спавн hex-частиц: только при движении внутри центральной области.
    if animated {
        if let Some(pos) = pointer {
            let moved = state.last_spawn.distance(pos);
            let cooldown = state.last_spawn_at < 0.0 || elapsed - state.last_spawn_at >= 0.035;
            if moved > 7.0 && cooldown {
                let n = state.spawn_counter;
                state.spawn_counter = n.wrapping_add(1);
                let angle = hash01(n.wrapping_mul(3).wrapping_add(11)) * TAU;
                let speed = 20.0 + 38.0 * hash01(n.wrapping_mul(5).wrapping_add(29));
                let vel = vec2(angle.cos(), angle.sin() - 0.35) * speed;
                let token =
                    ((n as usize).wrapping_mul(5) + (pos.x as usize / 37)) % HEX_TOKENS.len();
                state.particles[state.write] = HexParticle {
                    pos,
                    vel,
                    born: elapsed,
                    token: token as u8,
                    curve: (hash01(n.wrapping_mul(7).wrapping_add(3)) - 0.5) * 1.2,
                };
                state.write = (state.write + 1) % TRAIL_CAP;
                state.last_spawn = pos;
                state.last_spawn_at = elapsed;
            }
        }
    }

    let painter = ui.painter().with_clip_rect(rect);
    let pointer_tilt = pointer.map_or(0.0, |pos| if pos.x < rect.center().x { -1.0 } else { 1.0 });

    // -----------------------------------------------------------------------
    // Слой 1 (дальний): тактические перекрестия и микро-точки. Дрейф медленный.
    // -----------------------------------------------------------------------
    let far_rgb = (110, 114, 132);
    let far_shift = if animated {
        vec2((time * 0.018).sin() * 8.0, (time * 0.013).cos() * 6.0)
    } else {
        Vec2::ZERO
    };
    let cols = ((rect.width() / 150.0).ceil() as u32).clamp(3, 12);
    let rows = ((rect.height() / 136.0).ceil() as u32).clamp(3, 10);
    for gy in 0..rows {
        for gx in 0..cols {
            let n = gx * 131 + gy * 977 + 17;
            let jx = hash01(n) - 0.5;
            let jy = hash01(n * 3 + 5) - 0.5;
            let base_x = rect.left() + (gx as f32 + 0.5 + jx * 0.7) * rect.width() / cols as f32;
            let base_y = rect.top() + (gy as f32 + 0.5 + jy * 0.7) * rect.height() / rows as f32;
            let bob = if animated {
                vec2(
                    (time * 0.044 + jx * 6.0).sin() * 4.0,
                    (time * 0.033 + jy * 5.0).cos() * 3.0,
                )
            } else {
                Vec2::ZERO
            };
            let pos = pos2(base_x, base_y) + far_shift + bob;
            let alpha = 5.0 + 5.0 * hash01(n * 7 + 5);
            let color = rgba(far_rgb, alpha);
            if (gx + gy) % 2 == 0 {
                // Перекрестие «+».
                let arm = 3.5 + 2.0 * hash01(n * 11 + 1);
                painter.line_segment(
                    [pos - vec2(arm, 0.0), pos + vec2(arm, 0.0)],
                    stroke(1.0, color),
                );
                painter.line_segment(
                    [pos - vec2(0.0, arm), pos + vec2(0.0, arm)],
                    stroke(1.0, color),
                );
            } else {
                // Группа микро-точек.
                painter.circle_filled(pos, 1.0 + 0.6 * hash01(n * 13 + 2), color);
                let dx = 7.0 + 5.0 * hash01(n * 17 + 3);
                let dy = 4.0 + 4.0 * hash01(n * 19 + 4);
                painter.circle_filled(pos + vec2(dx, -dy), 0.9, color);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Слой 2 (средний): 5–6 компактных тематических мотивов. Центры разнесены
    // минимум на 240 px; дрейф и вращение замедлены в 2.5 раза.
    // -----------------------------------------------------------------------
    let centers = motif_centers(rect);
    let title_zone = Rect::from_center_size(
        rect.center(),
        vec2(
            (rect.width() * 0.70).min(760.0),
            (rect.height() * 0.50).min(420.0),
        ),
    );
    for (index, base_center) in centers.iter().enumerate().take(MOTIF_COUNT as usize) {
        let index = index as u32;
        let drift_phase = time * 0.044 + index as f32 * 0.9;
        let drift = if animated {
            vec2(
                (drift_phase * 0.8).sin() * 8.0,
                (drift_phase * 0.6).cos() * 6.0,
            )
        } else {
            Vec2::ZERO
        };
        let center = *base_center + drift;
        let size = (54.0 + ((index * 19) % 5) as f32 * 14.0) * MOTIF_SCALE;
        let base_alpha = if animated {
            12.0 + 3.0 * (time * (0.088 + (index % 5) as f32 * 0.012) + index as f32 * 0.61).sin()
        } else {
            12.0
        };
        let proximity = pointer.map_or(0.0, |pos| {
            (1.0 - pos.distance(center) / PROXIMITY_RADIUS).clamp(0.0, 1.0)
        });
        // Вне зоны заголовков — 9–15 базово и до +6 рядом с курсором; в
        // центральной зоне заголовок дополнительно приглушается до 5–8.
        let inner_alpha = if title_zone.contains(center) {
            (base_alpha * TITLE_ZONE_ATTENUATION + proximity * 2.0).clamp(5.0, 8.0)
        } else {
            (base_alpha + proximity * 6.0).clamp(9.0, 21.0)
        };
        let ink = Ink {
            inner_rgb: if index % 3 == 0 {
                (176, 34, 44)
            } else {
                (112, 114, 132)
            },
            inner_alpha,
        };
        let rotation = if animated {
            time * (0.04 + (index % 3) as f32 * 0.005) + index as f32 * 0.37
        } else {
            index as f32 * 0.37
        } + proximity * 0.04 * pointer_tilt;

        match tab_kind {
            TabKind::Video => paint_film(&painter, center, size, rotation * 0.4, time, ink),
            TabKind::Photo => {
                paint_aperture(&painter, center, size, rotation, 6 + index % 3, ink);
            }
            TabKind::Music => {
                paint_vinyl(&painter, center, size, rotation, time, index, ink);
            }
            TabKind::Documents => {
                let hash_label = if index % 2 == 0 { "BLAKE3" } else { "HASH" };
                paint_document(&painter, center, size, rotation * 0.3, hash_label, ink);
            }
            TabKind::System | TabKind::BrokenFiles | TabKind::Space | TabKind::Tails => {
                paint_gears(&painter, center, size, rotation, time, index, ink);
            }
            TabKind::SortTargets | TabKind::SortSmart => {
                paint_routing(&painter, center, size, rotation * 0.25, time, index, ink);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Слой 3 (ближний): не более 14 микро-мотов и рисок с альфой 5–10.
    // Дрейф быстрее среднего слоя — за счёт этого возникает ощущение глубины.
    // -----------------------------------------------------------------------
    let near_shift = if animated {
        vec2((time * 0.116).sin() * 14.0, (time * 0.084).cos() * 10.0)
    } else {
        Vec2::ZERO
    };
    let motes = 14u32;
    for i in 0..motes {
        let n = i * 37 + 5;
        let fx = hash01(n);
        let fy = hash01(n + 1);
        let speed = 0.5 + hash01(n + 2) * 0.8;
        let u = if animated {
            (fx + time * 0.0048 * speed).fract()
        } else {
            fx
        };
        let v = if animated {
            (fy + time * 0.0028 * speed).fract()
        } else {
            fy
        };
        let edge = (u * 10.0)
            .min((1.0 - u) * 10.0)
            .min(v * 10.0)
            .min((1.0 - v) * 10.0)
            .clamp(0.0, 1.0);
        let pos = pos2(
            rect.left() + u * rect.width(),
            rect.top() + v * rect.height(),
        ) + near_shift * 0.5;
        let alpha = (5.0 + 5.0 * hash01(n + 3)) * edge;
        let color = rgba((150, 36, 46), alpha);
        if i % 3 == 0 {
            // Микро-риска.
            let len = 3.0 + 3.0 * hash01(n + 4);
            let ang = hash01(n + 5) * TAU;
            let half = vec2(ang.cos(), ang.sin()) * (len * 0.5);
            painter.line_segment([pos - half, pos + half], stroke(1.0, color));
        } else {
            painter.circle_filled(pos, 0.7 + 0.8 * hash01(n + 4), color);
        }
    }

    // -----------------------------------------------------------------------
    // След курсора: рассеивающиеся hex-токены, плавно гаснущие за ~0.65 с.
    // -----------------------------------------------------------------------
    if animated {
        for particle in &state.particles {
            let age = elapsed - particle.born;
            if age < 0.0 || age >= TRAIL_LIFE {
                continue;
            }
            let t = (age / TRAIL_LIFE).clamp(0.0, 1.0);
            // Мягкая дуга: перпендикулярный скорости изгиб растёт со временем.
            let arc = vec2(-particle.vel.y, particle.vel.x) * (particle.curve * age * age);
            let pos = particle.pos + particle.vel * age + arc;
            let alpha = (1.0 - t).powf(1.4) * TRAIL_ALPHA;
            let red = 158.0 + (61.0 - 158.0) * t;
            let green = 27.0 + (11.0 - 27.0) * t;
            let blue = 40.0 + (17.0 - 40.0) * t;
            let color = Color32::from_rgba_unmultiplied(
                red.round() as u8,
                green.round() as u8,
                blue.round() as u8,
                alpha.round() as u8,
            );
            let token = HEX_TOKENS[particle.token as usize % HEX_TOKENS.len()];
            painter.text(
                pos,
                Align2::CENTER_CENTER,
                token,
                FontId::monospace(TRAIL_FONT_PX),
                color,
            );
        }
    }

    ctx.data_mut(|data| data.insert_temp(state_id, state));
    if animated {
        // Плавный фон на всех подвкладках; в Off приложение не перерисовывается.
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
}
