//! Интерактивные подсказки по интерфейсу, запускаемые только вручную из
//! окна «⚙ НАСТРОЙКИ», и встроенное руководство пользователя.

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, Order, Pos2, Rect, RichText,
    Sense, Stroke, Ui, Vec2, pos2, vec2,
};

use super::{
    ACCENT, BG, CARD, CARD_BORDER, MUTED, RIGHT_INSPECTOR_WIDTH, TEXT, WHITE, cut_button,
    cut_button_full, draw_hrule, outline_button, settings_section_heading,
};

/// Фирменный красный цвет подсказок: `#ff4757`.
const ONBOARDING_RED: Color32 = Color32::from_rgb(0xff, 0x47, 0x57);
const CARD_WIDTH: f32 = 420.0;
const CARD_MARGIN: f32 = 16.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Help,
}

/// Раздел, который тур должен показать на текущем шаге.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TourPage {
    Duplicates,
    System,
    Sort,
}

/// Рантайм-состояние подсказок: текущий шаг и признак открытого оверлея.
/// Никогда не сериализуется: подсказки открываются только вручную.
#[derive(Debug, Default)]
pub struct OnboardingState {
    step: usize,
    active: bool,
}

impl OnboardingState {
    /// Открывает оверлей заново с первого шага (1/7).
    pub fn start(&mut self) {
        self.step = 0;
        self.active = true;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Раздел, который интерфейс должен показать, чтобы подсвеченная зона
    /// была настоящей зоной текущего экрана, а не пустым местом.
    pub fn requested_page(&self) -> TourPage {
        match self.current() {
            4 => TourPage::System,
            5 => TourPage::Sort,
            _ => TourPage::Duplicates,
        }
    }

    fn finish(&mut self) {
        self.step = 0;
        self.active = false;
    }

    fn current(&self) -> usize {
        self.step.min(STEPS.len() - 1)
    }
}

/// Прямоугольники реальных зон интерфейса, снятые в текущем кадре.
///
/// Главные вкладки, полоса подвкладок и правый кластер шапки приходят
/// напрямую из `egui` (`Rect` реальных виджетов). Боковые панели, центр и
/// нижняя полоса собираются в `gui.rs` из точных размеров раскладки.
#[derive(Debug, Clone, Copy, Default)]
pub struct OnboardingZones {
    pub main_tabs_rect: Option<Rect>,
    pub left_sidebar_rect: Option<Rect>,
    pub subtabs_rect: Option<Rect>,
    pub center_workspace_rect: Option<Rect>,
    pub right_inspector_rect: Option<Rect>,
    pub bottom_action_bar_rect: Option<Rect>,
    pub header_tools_rect: Option<Rect>,
}

impl OnboardingZones {
    /// Прямоугольник, который подсвечивает конкретный шаг.
    fn for_spotlight(&self, spotlight: Spotlight) -> Option<Rect> {
        match spotlight {
            Spotlight::MainTabs => self.main_tabs_rect,
            Spotlight::Sidebar => self.left_sidebar_rect,
            Spotlight::Subtabs => self.subtabs_rect,
            Spotlight::Inspector => self.right_inspector_rect,
            Spotlight::SystemWorkspace | Spotlight::SortWorkspace => self.center_workspace_rect,
            Spotlight::BottomBar => self.bottom_action_bar_rect,
        }
    }
}

#[derive(Clone, Copy)]
enum Spotlight {
    MainTabs,
    Sidebar,
    Subtabs,
    Inspector,
    SystemWorkspace,
    SortWorkspace,
    BottomBar,
}

#[derive(Clone, Copy)]
struct Step {
    title: &'static str,
    text: &'static str,
    spotlight: Spotlight,
}

const STEPS: [Step; 7] = [
    Step {
        title: "Главные разделы программы",
        text: "Три рабочих пространства: «Поиск дубликатов файлов», «Очистка системы» и \
               «Сортировка». Тур сам откроет нужный раздел, чтобы показать его в работе.",
        spotlight: Spotlight::MainTabs,
    },
    Step {
        title: "Режим поиска и выбор источников",
        text: "Слева выберите «Глубокий» или «Быстрый» режим, отметьте диски и папки. \
               Папку можно просто перетащить в окно — она сразу попадёт в источники.",
        spotlight: Spotlight::Sidebar,
    },
    Step {
        title: "Поиск дубликатов: Видео, Фото, Музыка, Документы",
        text: "Вкладки находят точные копии по BLAKE3 и похожие файлы через dHash. \
               Лучшая копия автоматически защищена замком и не попадёт под удаление.",
        spotlight: Spotlight::Subtabs,
    },
    Step {
        title: "Инспектор, Сравнение 1:1 и Проводник",
        text: "Справа — превью и метаданные выбранного файла. Откройте «Сравнение 1:1», \
               чтобы сопоставить копии, или покажите файл в Проводнике с подсветкой.",
        spotlight: Spotlight::Inspector,
    },
    Step {
        title: "Очистка системы: пять инструментов",
        text: "«Уборка хвостов», «Битые файлы», «Анализ места», «Очистка мусора» и \
               безопасный карантин для «Призраков AppData». Системные каталоги защищены.",
        spotlight: Spotlight::SystemWorkspace,
    },
    Step {
        title: "Сортировка и Пакетный ренеймер",
        text: "«По целевым папкам» переносит файлы по вашим правилам, «Умная раскладка» — \
               по типу, дате и тегам. В «Пакетном ренеймере» — живой предпросмотр «Было → Стало».",
        spotlight: Spotlight::SortWorkspace,
    },
    Step {
        title: "Безопасность, Корзина и откат Undo",
        text: "Удаление идёт в Корзину Windows (FOF_ALLOWUNDO). Карантин и сортировка \
               отменяются одной кнопкой Undo, а история операций — в «Настройках → Журнал операций».",
        spotlight: Spotlight::BottomBar,
    },
];

/// Сторона, с которой карточка ставится относительно подсвеченной зоны.
#[derive(Clone, Copy)]
enum CardSide {
    Below,
    Above,
    Right,
    Left,
    RightStrip,
}

fn card_side(spotlight: Spotlight) -> CardSide {
    match spotlight {
        Spotlight::MainTabs | Spotlight::Subtabs => CardSide::Below,
        Spotlight::Sidebar => CardSide::Right,
        Spotlight::Inspector => CardSide::Left,
        Spotlight::SystemWorkspace | Spotlight::SortWorkspace => CardSide::RightStrip,
        Spotlight::BottomBar => CardSide::Above,
    }
}

fn card_width(spotlight: Spotlight, screen_width: f32) -> f32 {
    let preferred = match spotlight {
        // Для шагов с центром слева/справа остаётся только узкая свободная
        // полоса инспектора — карточка сужается, чтобы не накрыть подсветку.
        Spotlight::SystemWorkspace | Spotlight::SortWorkspace => RIGHT_INSPECTOR_WIDTH - 32.0,
        _ => CARD_WIDTH,
    };
    preferred.min((screen_width - 2.0 * CARD_MARGIN).max(220.0))
}

/// Высота карточки по реальным метрикам шрифта плюс запас на отступы.
fn card_size(ctx: &egui::Context, step: &Step, width: f32) -> Vec2 {
    let wrap = (width - 32.0).max(120.0);
    let title_height = ctx.fonts(|fonts| {
        fonts
            .layout(
                step.title.to_owned(),
                FontId::proportional(17.0),
                WHITE,
                wrap,
            )
            .size()
            .y
    });
    let text_height = ctx.fonts(|fonts| {
        fonts
            .layout(step.text.to_owned(), FontId::proportional(12.5), TEXT, wrap)
            .size()
            .y
    });
    // 32 — внутренние поля, 18 — шапка, 3 — индикатор, 40 — кнопки,
    // 30 — явные add_space, 48 — запас на вертикальные item_spacing.
    let height = 32.0 + 18.0 + 3.0 + 40.0 + 30.0 + 48.0 + title_height + text_height;
    vec2(width, height)
}

fn raw_card_pos(screen: Rect, highlight: Rect, size: Vec2, side: CardSide, gap: f32) -> Pos2 {
    match side {
        CardSide::Below => pos2(
            highlight.center().x - size.x / 2.0,
            highlight.bottom() + gap,
        ),
        CardSide::Above => pos2(
            highlight.center().x - size.x / 2.0,
            highlight.top() - gap - size.y,
        ),
        CardSide::Right => pos2(highlight.right() + gap, highlight.center().y - size.y / 2.0),
        CardSide::Left => pos2(
            highlight.left() - gap - size.x,
            highlight.center().y - size.y / 2.0,
        ),
        CardSide::RightStrip => pos2(
            screen.right() - CARD_MARGIN - size.x,
            highlight.center().y - size.y / 2.0,
        ),
    }
}

fn clamp_card_pos(screen: Rect, pos: Pos2, size: Vec2, margin: f32) -> Pos2 {
    let min_x = screen.left() + margin;
    let max_x = (screen.right() - margin - size.x).max(min_x);
    let min_y = screen.top() + margin;
    let max_y = (screen.bottom() - margin - size.y).max(min_y);
    pos2(pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y))
}

/// Подбирает положение карточки в свободной зоне окна. Если выбранная
/// сторона после прижима к краям пересекает подсветку, пробуются остальные.
fn place_card(screen: Rect, highlight: Rect, size: Vec2, side: CardSide) -> Pos2 {
    let gap = 18.0;
    let candidates = [
        side,
        CardSide::Below,
        CardSide::Above,
        CardSide::Right,
        CardSide::Left,
        CardSide::RightStrip,
    ];
    let mut fallback = None;
    for candidate in candidates {
        let raw = raw_card_pos(screen, highlight, size, candidate, gap);
        let clamped = clamp_card_pos(screen, raw, size, CARD_MARGIN);
        let rect = Rect::from_min_size(clamped, size);
        if !rect.intersects(highlight) {
            return clamped;
        }
        fallback.get_or_insert(clamped);
    }
    fallback.unwrap_or_else(|| clamp_card_pos(screen, screen.min, size, CARD_MARGIN))
}

/// Показывает текущую карточку-подсказку, пока состояние активно. По «Готово»
/// или «Пропустить» оверлей закрывается; в конфиг ничего не записывается.
pub fn show_onboarding(ctx: &egui::Context, state: &mut OnboardingState, zones: &OnboardingZones) {
    let screen = ctx.screen_rect();
    if screen.width() < 2.0 || screen.height() < 2.0 {
        return;
    }
    let index = state.current();
    let step = STEPS[index];
    let highlight = zones
        .for_spotlight(step.spotlight)
        .map(|rect| rect.intersect(screen))
        .filter(|rect| rect.is_positive());
    let dim = Color32::from_black_alpha(155);

    // Затемнение всего окна, кроме подсвеченной области, и красная рамка.
    // Полноэкранная область с `Sense::click` не пропускает клики к интерфейсу.
    let _ = egui::Area::new(Id::new("vd_onboarding_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (full, _response) = ui.allocate_exact_size(screen.size(), Sense::click());
            if let Some(visible) = highlight {
                let painter = ui.painter();
                painter.rect_filled(
                    Rect::from_min_max(full.min, pos2(full.right(), visible.top())),
                    CornerRadius::ZERO,
                    dim,
                );
                painter.rect_filled(
                    Rect::from_min_max(pos2(full.left(), visible.bottom()), full.max),
                    CornerRadius::ZERO,
                    dim,
                );
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(full.left(), visible.top()),
                        pos2(visible.left(), visible.bottom()),
                    ),
                    CornerRadius::ZERO,
                    dim,
                );
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(visible.right(), visible.top()),
                        pos2(full.right(), visible.bottom()),
                    ),
                    CornerRadius::ZERO,
                    dim,
                );
                // Рамка рисуется внутри экрана и внутри своей геометрии,
                // поэтому не обрезается у краёв окна.
                let outline = visible.expand(3.0).intersect(screen);
                painter.rect_stroke(
                    outline,
                    CornerRadius::same(6),
                    Stroke::new(2.0_f32, ONBOARDING_RED),
                    egui::StrokeKind::Inside,
                );
            } else {
                ui.painter().rect_filled(full, CornerRadius::ZERO, dim);
            }
        });

    let width = card_width(step.spotlight, screen.width());
    let size = card_size(ctx, &step, width);
    let pos = match highlight {
        Some(rect) => place_card(screen, rect, size, card_side(step.spotlight)),
        None => clamp_card_pos(
            screen,
            pos2(
                screen.center().x - size.x / 2.0,
                screen.center().y - size.y / 2.0,
            ),
            size,
            CARD_MARGIN,
        ),
    };

    let mut advance = false;
    let mut skip = false;
    let _ = egui::Area::new(Id::new("vd_onboarding_card"))
        .order(Order::Tooltip)
        .fixed_pos(pos)
        .constrain_to(screen.shrink(CARD_MARGIN))
        .show(ctx, |ui| {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.5_f32, ONBOARDING_RED))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width((width - 32.0).max(120.0));
                    ui.horizontal(|ui| {
                        let (marker, _) = ui.allocate_exact_size(vec2(6.0, 18.0), Sense::hover());
                        ui.painter()
                            .rect_filled(marker, CornerRadius::same(1), ONBOARDING_RED);
                        ui.label(RichText::new("ПОДСКАЗКА").size(10.0).color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{}/{}", index + 1, STEPS.len()))
                                    .size(12.0)
                                    .color(ONBOARDING_RED)
                                    .strong(),
                            );
                        });
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(step.title).size(17.0).color(WHITE).strong(),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(RichText::new(step.text).size(12.5).color(TEXT)).wrap(),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        for dot in 0..STEPS.len() {
                            let (bar, _) = ui.allocate_exact_size(vec2(30.0, 3.0), Sense::hover());
                            ui.painter().rect_filled(
                                bar,
                                CornerRadius::ZERO,
                                if dot <= index {
                                    ONBOARDING_RED
                                } else {
                                    Color32::from_rgb(54, 54, 64)
                                },
                            );
                        }
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if outline_button(ui, "Пропустить").clicked() {
                            skip = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let label = if index + 1 == STEPS.len() {
                                "Готово"
                            } else {
                                "Далее"
                            };
                            if cut_button(ui, label, ACCENT, WHITE, true, true).clicked() {
                                advance = true;
                            }
                        });
                    });
                });
        });

    if skip {
        state.finish();
        return;
    }
    if advance {
        if index + 1 >= STEPS.len() {
            state.finish();
            return;
        }
        state.step = index + 1;
    }
}

/// Небольшая вкладка в шапке окна настроек.
pub fn settings_tab_button(ui: &mut Ui, selected: bool, label: &str) -> bool {
    let text_color = if selected { WHITE } else { TEXT };
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(11.5), text_color);
    let (rect, response) =
        ui.allocate_exact_size(vec2(galley.size().x + 26.0, 32.0), Sense::click());
    let hovered = response.hovered();
    let (fill, stroke) = if selected {
        (Color32::from_rgb(39, 17, 22), ONBOARDING_RED)
    } else if hovered {
        (Color32::from_rgb(24, 24, 31), ONBOARDING_RED)
    } else {
        (Color32::from_rgb(16, 16, 21), CARD_BORDER)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
    if selected {
        painter.rect_filled(
            Rect::from_min_max(
                pos2(rect.left() + 8.0, rect.bottom() - 3.0),
                pos2(rect.right() - 8.0, rect.bottom()),
            ),
            CornerRadius::ZERO,
            ONBOARDING_RED,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}

fn help_card(ui: &mut Ui, title: &str, body: &str) {
    Frame::new()
        .fill(BG)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(title).size(12.5).color(TEXT).strong());
            ui.add_space(2.0);
            ui.add(egui::Label::new(RichText::new(body).size(11.5).color(MUTED)).wrap());
        });
    ui.add_space(7.0);
}

/// Вкладка «📖 Справка и руководство». Возвращает `true`, если нажата кнопка
/// запуска интерактивного тура.
pub fn show_help(ui: &mut Ui) -> bool {
    let mut replay = false;
    ui.label(
        RichText::new("📖  СПРАВКА И РУКОВОДСТВО")
            .size(16.0)
            .color(WHITE)
            .strong(),
    );
    ui.label(
        RichText::new("Три раздела программы, безопасность и откат операций — коротко о главном")
            .size(10.5)
            .color(MUTED),
    );
    ui.add_space(6.0);
    if cut_button_full(
        ui,
        "🎓 ЗАПУСТИТЬ ИНТЕРАКТИВНЫЙ ТУР (7 ШАГОВ)",
        ACCENT,
        WHITE,
        true,
        true,
    )
    .clicked()
    {
        replay = true;
    }
    ui.add_space(4.0);
    ui.label(
        RichText::new("Тур проведёт по всем разделам и сам откроет нужную вкладку на каждом шаге.")
            .size(10.5)
            .color(MUTED),
    );
    ui.add_space(8.0);
    draw_hrule(ui);
    ui.add_space(8.0);
    settings_section_heading(ui, "01", "ТРИ ОСНОВНЫХ РАЗДЕЛА");
    ui.add_space(6.0);
    help_card(
        ui,
        "Поиск дубликатов файлов — Видео, Фото, Музыка, Документы",
        "Точные копии по BLAKE3 и похожие файлы через dHash. Лучшая копия в группе защищена \
         замком, а превью, «Сравнение 1:1» и показ файла в Проводнике — в инспекторе справа.",
    );
    help_card(
        ui,
        "Очистка системы — пять инструментов",
        "«Уборка хвостов», «Битые файлы», «Анализ места», «Очистка мусора» и «Призраки AppData». \
         Системные каталоги исключены, а находки AppData сначала попадают в карантин.",
    );
    help_card(
        ui,
        "Сортировка — порядок без ручной раскладки",
        "«По целевым папкам» переносит файлы по вашим правилам, «Умная раскладка» — по типу, \
         дате и тегам, «Пакетный ренеймер» показывает живой предпросмотр «Было → Стало».",
    );
    ui.add_space(6.0);
    settings_section_heading(ui, "02", "БЕЗОПАСНОСТЬ И ОТКАТ");
    ui.add_space(6.0);
    help_card(
        ui,
        "Корзина Windows — по умолчанию",
        "Удаление выполняется только в Корзину Windows (FOF_ALLOWUNDO), без безвозвратного \
         стирания. Последняя копия в группе защищена, а перед операцией файлы проверяются повторно.",
    );
    help_card(
        ui,
        "Карантин и Undo в один клик",
        "Битые файлы и «Призраки AppData» перемещаются в карантин, а сортировка и карантин \
         отменяются штатными кнопками Undo. Журнал отката хранится в JSON.",
    );
    help_card(
        ui,
        "Полная история операций",
        "Каждое действие попадает в «Настройки → Журнал операций»: дата, раздел, количество и \
         объём. Там же — общий счётчик освобождённого места.",
    );
    replay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_onboarding_steps_have_titles_and_texts() {
        assert_eq!(STEPS.len(), 7);
        for (index, step) in STEPS.iter().enumerate() {
            assert!(!step.title.is_empty(), "step {index} title");
            assert!(step.text.len() > 40, "step {index} text");
        }
        assert_eq!(STEPS[0].title, "Главные разделы программы");
        assert_eq!(STEPS[3].title, "Инспектор, Сравнение 1:1 и Проводник");
        assert_eq!(STEPS[6].title, "Безопасность, Корзина и откат Undo");
    }

    #[test]
    fn onboarding_state_is_runtime_only_and_starts_from_first_step() {
        let mut state = OnboardingState::default();
        assert!(!state.is_active());
        state.step = 6;
        state.start();
        assert!(state.is_active());
        assert_eq!(state.step, 0);
        assert_eq!(state.current(), 0);

        state.step = 6;
        state.finish();
        assert!(!state.is_active());
        assert_eq!(state.step, 0);

        // Повторный ручной запуск снова открывает подсказки с шага 1/7.
        state.start();
        assert!(state.is_active());
        assert_eq!(state.current(), 0);
    }

    #[test]
    fn tour_requests_the_section_shown_on_each_step() {
        let mut state = OnboardingState::default();
        state.start();
        for step in 0..STEPS.len() {
            state.step = step;
            let expected = match step {
                4 => TourPage::System,
                5 => TourPage::Sort,
                _ => TourPage::Duplicates,
            };
            assert_eq!(state.requested_page(), expected, "step {step}");
        }
    }
}
