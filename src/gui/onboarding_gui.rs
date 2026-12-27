//! Интерактивные подсказки по интерфейсу, запускаемые только вручную из
//! окна «⚙ НАСТРОЙКИ», и встроенное руководство пользователя.

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, Order, Rect, RichText,
    Sense, Stroke, Ui, pos2, vec2,
};

use super::{
    ACCENT, BG, CARD, CARD_BORDER, MUTED, TEXT, WHITE, cut_button, cut_button_full, draw_hrule,
    outline_button, settings_section_heading,
};

/// Фирменный красный цвет подсказок: `#ff4757`.
const ONBOARDING_RED: Color32 = Color32::from_rgb(0xff, 0x47, 0x57);
const CARD_WIDTH: f32 = 420.0;
const HEADER_HEIGHT: f32 = 74.0;
const BOTTOM_BAR_HEIGHT: f32 = 68.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Help,
}

/// Рантайм-состояние подсказок: текущий шаг 0..4 и признак открытого оверлея.
/// Никогда не сериализуется: подсказки открываются только вручную.
#[derive(Debug, Default)]
pub struct OnboardingState {
    step: usize,
    active: bool,
}

impl OnboardingState {
    /// Открывает оверлей заново с первого шага (1/5).
    pub fn start(&mut self) {
        self.step = 0;
        self.active = true;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn finish(&mut self) {
        self.step = 0;
        self.active = false;
    }

    fn current(&self) -> usize {
        self.step.min(STEPS.len() - 1)
    }
}

#[derive(Clone, Copy)]
enum Spotlight {
    Sources,
    Modes,
    Launch,
    Groups,
    Cleanup,
}

#[derive(Clone, Copy)]
struct Step {
    title: &'static str,
    text: &'static str,
    spotlight: Spotlight,
}

const STEPS: [Step; 5] = [
    Step {
        title: "Источники сканирования",
        text: "Выберите диски или добавьте конкретные папки, которые нужно проверить. \
               Программа сканирует только отмеченные источники.",
        spotlight: Spotlight::Sources,
    },
    Step {
        title: "Режимы работы",
        text: "Переключайтесь между поиском дубликатов (Видео, Фото, Музыка, Документы), \
               очисткой системы и умной сортировкой файлов.",
        spotlight: Spotlight::Modes,
    },
    Step {
        title: "Запуск проверки",
        text: "Нажмите „Запустить сканирование“, чтобы найти дубликаты. \
               Сам поиск полностью безопасен и ничего не удаляет.",
        spotlight: Spotlight::Launch,
    },
    Step {
        title: "Проверка и автовыбор",
        text: "В найденных группах оригинал автоматически защищён от удаления, а лишние копии \
               отмечены. Вы всегда можете изменить выбор вручную.",
        spotlight: Spotlight::Groups,
    },
    Step {
        title: "Безопасное удаление / Сортировка",
        text: "Все удаляемые файлы отправляются в Корзину Windows, а действия сортировки можно \
               отменить в один клик через журнал отката.",
        spotlight: Spotlight::Cleanup,
    },
];

fn spotlight_rect(screen: Rect, spotlight: Spotlight) -> Rect {
    let w = screen.width();
    let h = screen.height();
    let (x0, y0, x1, y1) = match spotlight {
        Spotlight::Sources => (0.0, HEADER_HEIGHT, 350.0_f32.min(w), h),
        Spotlight::Modes => (
            260.0_f32.min(w),
            6.0,
            (w - 340.0).max(560.0).min(w),
            (HEADER_HEIGHT - 6.0).min(h),
        ),
        Spotlight::Launch => (
            350.0_f32.min(w),
            (h - BOTTOM_BAR_HEIGHT).max(0.0),
            (w - 520.0).max(720.0).min(w),
            h,
        ),
        Spotlight::Groups => (
            350.0_f32.min(w),
            HEADER_HEIGHT + 2.0,
            (w - 520.0).max(520.0).min(w),
            (h - BOTTOM_BAR_HEIGHT - 2.0).max(HEADER_HEIGHT + 2.0),
        ),
        Spotlight::Cleanup => (
            (w - 540.0).max(350.0).min(w),
            (h - 330.0).max(HEADER_HEIGHT).min(h),
            w,
            h,
        ),
    };
    Rect::from_min_max(
        pos2(screen.left() + x0.min(x1), screen.top() + y0.min(y1)),
        pos2(screen.left() + x0.max(x1), screen.top() + y0.max(y1)),
    )
}

/// Показывает текущую карточку-подсказку, пока состояние активно. По «Готово»
/// или «Пропустить» оверлей закрывается; в конфиг ничего не записывается.
pub fn show_onboarding(ctx: &egui::Context, state: &mut OnboardingState) {
    let screen = ctx.screen_rect();
    if screen.width() < 2.0 || screen.height() < 2.0 {
        return;
    }
    let index = state.current();
    let step = STEPS[index];
    let highlight = spotlight_rect(screen, step.spotlight);
    let dim = Color32::from_black_alpha(155);

    // Затемнение всего окна, кроме подсвеченной области, и красная рамка.
    // Полноэкранная область с `Sense::click` не пропускает клики к интерфейсу.
    let _ = egui::Area::new(Id::new("vd_onboarding_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (full, _response) = ui.allocate_exact_size(screen.size(), Sense::click());
            let visible = highlight.intersect(full);
            if visible.is_positive() {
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
                painter.rect_stroke(
                    visible.expand(5.0),
                    CornerRadius::same(6),
                    Stroke::new(2.0_f32, ONBOARDING_RED),
                    egui::StrokeKind::Outside,
                );
            } else {
                ui.painter().rect_filled(full, CornerRadius::ZERO, dim);
            }
        });

    let (align, offset) = match step.spotlight {
        Spotlight::Sources => (Align2::LEFT_CENTER, vec2(378.0, 0.0)),
        Spotlight::Modes => (Align2::CENTER_TOP, vec2(0.0, 96.0)),
        Spotlight::Launch => (Align2::CENTER_BOTTOM, vec2(0.0, -92.0)),
        Spotlight::Groups => (Align2::CENTER_BOTTOM, vec2(0.0, -112.0)),
        Spotlight::Cleanup => (Align2::RIGHT_BOTTOM, vec2(-24.0, -24.0)),
    };
    let mut advance = false;
    let mut skip = false;
    let _ = egui::Area::new(Id::new("vd_onboarding_card"))
        .order(Order::Tooltip)
        .anchor(align, offset)
        .show(ctx, |ui| {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.5_f32, ONBOARDING_RED))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width(CARD_WIDTH);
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
                    ui.label(RichText::new(step.title).size(17.0).color(WHITE).strong());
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
/// повтора интерактивных подсказок.
pub fn show_help(ui: &mut Ui) -> bool {
    let mut replay = false;
    ui.label(
        RichText::new("📖  СПРАВКА И РУКОВОДСТВО")
            .size(16.0)
            .color(WHITE)
            .strong(),
    );
    ui.label(
        RichText::new("Основные действия, механизм работы и преимущества VOID_CLEANER")
            .size(10.5)
            .color(MUTED),
    );
    ui.add_space(6.0);
    if cut_button_full(
        ui,
        "🎓 Запустить интерактивные подсказки по интерфейсу",
        ACCENT,
        WHITE,
        true,
        true,
    )
    .clicked()
    {
        replay = true;
    }
    ui.add_space(8.0);
    draw_hrule(ui);
    ui.add_space(8.0);
    egui::ScrollArea::vertical()
        .id_salt("vd_help_scroll")
        .auto_shrink([false, true])
        .max_height(340.0)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            settings_section_heading(ui, "01", "ОСНОВНЫЕ ДЕЙСТВИЯ — КАК ПОЛЬЗОВАТЬСЯ");
            ui.add_space(6.0);
            help_card(
                ui,
                "Поиск дубликатов",
                "Вкладки «Видео», «Фото», «Музыка» и «Документы» находят точные копии по \
                 содержимому, а для фото и видео доступен поиск визуально похожих файлов. \
                 Отметьте источники слева, выберите режим сверху и нажмите «Запустить сканирование».",
            );
            help_card(
                ui,
                "Очистка системы",
                "Раздел «Очистка системы» находит временные файлы и кэши, «Анализ места» показывает, \
                 что занимает место на диске, а «Уборка хвостов» помогает убрать пустые папки, \
                 файлы нулевого размера и битые ярлыки. Операции идут по безопасным белым спискам.",
            );
            help_card(
                ui,
                "Сортировка",
                "«Умная раскладка» автоматически распределяет файлы по категориям: фото — по дате, \
                 музыка — по исполнителю и альбому, документы — по типу. «По целевым папкам» переносит \
                 файлы в ваши папки с морфологическим подбором по ключевым словам и синонимам. \
                 Перед переносом показывается предпросмотр.",
            );
            help_card(
                ui,
                "Горячие клавиши",
                "Tab / Shift+Tab — переход по элементам; Пробел — переключить чекбокс или нажать \
                 кнопку в фокусе; ← / → или ↑ / ↓ — изменить значение слайдера; Esc — закрыть \
                 модальное окно настроек или ревью. Колесо мыши прокручивает списки и руководство.",
            );
            help_card(
                ui,
                "Отмена действий (Undo)",
                "До подтверждения удаления закройте окно ревью — файлы останутся на месте. После \
                 удаления файлы можно восстановить из Корзины Windows. Переносы сортировки отменяются \
                 кнопками «↩ ОТМЕНИТЬ ПОСЛЕДНИЙ ПЕРЕНОС» и «↩ ОТМЕНИТЬ ПОСЛЕДНЮЮ СОРТИРОВКУ (UNDO)»: \
                 журнал отката хранится в JSON.",
            );
            settings_section_heading(ui, "02", "МЕХАНИЗМ РАБОТЫ И ПРЕИМУЩЕСТВА ПРОГРАММЫ");
            ui.add_space(6.0);
            help_card(
                ui,
                "Многоступенчатый конвейер сравнения",
                "Фильтр размера → быстрый префиксный хеш → полный криптографический BLAKE3. \
                 Для медиа дополнительно применяется перцептивный dHash (фото и кадры видео). \
                 До полного чтения доходят только реальные кандидаты, поэтому диск не нагружается \
                 лишней работой, а результаты кэшируются.",
            );
            help_card(
                ui,
                "100% портативность",
                "Один .exe: программа не требует установки и не засоряет реестр Windows. Для переноса \
                 на другой ПК включите портативный режим в этом окне — config.json и кэш будут лежать \
                 рядом с программой (маркер portable.flag).",
            );
            help_card(
                ui,
                "Максимальная безопасность данных",
                "Удаление по умолчанию выполняется только в Корзину Windows; последняя копия в группе \
                 защищена, а перед операцией файлы повторно проверяются. Журнал отката сортировки \
                 хранится в JSON. Системные папки и жёсткие ссылки защищены; безвозвратное удаление — \
                 только при явном выборе.",
            );
        });
    replay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_onboarding_steps_have_titles_and_texts() {
        assert_eq!(STEPS.len(), 5);
        for (index, step) in STEPS.iter().enumerate() {
            assert!(!step.title.is_empty(), "step {index} title");
            assert!(step.text.len() > 40, "step {index} text");
        }
        assert_eq!(STEPS[0].title, "Источники сканирования");
        assert_eq!(STEPS[4].title, "Безопасное удаление / Сортировка");
    }

    #[test]
    fn onboarding_state_is_runtime_only_and_starts_from_first_step() {
        let mut state = OnboardingState::default();
        assert!(!state.is_active());
        state.step = 4;
        state.start();
        assert!(state.is_active());
        assert_eq!(state.step, 0);
        assert_eq!(state.current(), 0);

        state.step = 4;
        state.finish();
        assert!(!state.is_active());
        assert_eq!(state.step, 0);

        // Повторный ручной запуск снова открывает подсказки с шага 1/5.
        state.start();
        assert!(state.is_active());
        assert_eq!(state.current(), 0);
    }
}
