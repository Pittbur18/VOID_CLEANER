//! Вкладка «СОРТИРОВКА → ПАКЕТНЫЙ РЕНЕЙМЕР»: три колонки HUD, живой
//! предпросмотр «Было → Стало», безопасное применение и Undo.

use std::path::PathBuf;

use super::*;
use crate::batch_rename::{self, RenameRules};

pub(super) struct BatchRenameTabState {
    pub folder: Option<PathBuf>,
    pub rules: RenameRules,
    pub plan: Option<batch_rename::RenamePlan>,
    /// Ключ (папка + правила), для которого уже запрошен предпросмотр.
    preview_key: Option<(PathBuf, RenameRules)>,
    preview_id: u64,
    pub scanning: bool,
    pub applying: bool,
    pub undo_busy: bool,
    pub undo_available: bool,
    pub inspected: Option<usize>,
    pub status: Option<(String, bool)>,
}

impl BatchRenameTabState {
    pub(super) fn new() -> Self {
        Self {
            folder: None,
            rules: RenameRules::default(),
            plan: None,
            preview_key: None,
            preview_id: 0,
            scanning: false,
            applying: false,
            undo_busy: false,
            undo_available: batch_rename::has_rename_journal(),
            inspected: None,
            status: None,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.scanning || self.applying || self.undo_busy
    }
}

/// Обработчик результата фонового предпросмотра.
pub(super) fn handle_preview_finished(
    app: &mut VideoDupesApp,
    id: u64,
    plan: batch_rename::RenamePlan,
    ctx: &egui::Context,
) {
    let state = &mut app.batch_rename;
    if id != state.preview_id {
        return;
    }
    state.scanning = false;
    let valid = state
        .inspected
        .is_some_and(|index| index < plan.items.len());
    if !valid {
        state.inspected = None;
    }
    if let Some(error) = plan.errors.first() {
        state.status = Some((format!("Предпросмотр: {error}"), true));
    }
    state.plan = Some(plan);
    ctx.request_repaint();
}

/// Обработчик результата применения плана.
pub(super) fn handle_apply_finished(
    app: &mut VideoDupesApp,
    outcome: batch_rename::RenameOutcome,
    ctx: &egui::Context,
) {
    let state = &mut app.batch_rename;
    state.applying = false;
    state.plan = None;
    state.preview_key = None;
    state.inspected = None;
    state.undo_available = batch_rename::has_rename_journal();
    let message = if outcome.errors.is_empty() {
        format!(
            "Переименовано файлов: {}. Откат доступен кнопкой Undo.",
            outcome.renamed
        )
    } else {
        format!(
            "Переименовано файлов: {}; ошибок: {}. {}",
            outcome.renamed,
            outcome.errors.len(),
            outcome.errors.first().cloned().unwrap_or_default()
        )
    };
    let warning = !outcome.errors.is_empty();
    state.status = Some((message.clone(), warning));
    ctx.request_repaint();
}

/// Обработчик результата Undo пакетного ренеймера.
pub(super) fn handle_undo_finished(
    app: &mut VideoDupesApp,
    outcome: batch_rename::RenameUndoOutcome,
    ctx: &egui::Context,
) {
    let state = &mut app.batch_rename;
    state.undo_busy = false;
    state.plan = None;
    state.preview_key = None;
    state.inspected = None;
    state.undo_available = batch_rename::has_rename_journal();
    let message = if !outcome.had_transaction {
        "Активный Undo-журнал пакетного ренеймера пуст.".to_string()
    } else if outcome.errors.is_empty() {
        format!(
            "Отмена выполнена: возвращено исходных имён: {}. Осталось транзакций: {}.",
            outcome.restored, outcome.remaining_transactions
        )
    } else {
        format!(
            "Отмена: восстановлено {}{}; ошибок: {}.",
            outcome.restored,
            if outcome.remaining_transactions > 0 {
                " (не всё удалось, запись сохранена для повтора)"
            } else {
                ""
            },
            outcome.errors.len()
        )
    };
    let warning = !outcome.errors.is_empty();
    state.status = Some((message.clone(), warning));
    ctx.request_repaint();
}

pub(super) fn show_batch_rename_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut choose_folder = false;
    let mut apply_clicked = false;
    let mut undo_clicked = false;

    egui::SidePanel::left("vd_batch_rename_settings_panel")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            ui.set_width(ui.available_width());
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_batch_rename_settings_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    // Резерв под полосу прокрутки: карточки и кнопки не заходят
                    // под ползунок.
                    ui.set_width((ui.available_width() - 10.0).max(120.0));
                    show_left_panel(
                        ui,
                        app,
                        &mut choose_folder,
                        &mut apply_clicked,
                        &mut undo_clicked,
                    );
                });
        });

    egui::SidePanel::right("vd_batch_rename_inspector_panel")
        .exact_width(RIGHT_INSPECTOR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(10, 10)),
        )
        .show(ctx, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            show_inspector(ui, app, width);
        });

    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 18,
            right: 18,
            top: 0,
            bottom: 16,
        }))
        .show(ctx, |ui| {
            ui.set_max_width(ui.available_width());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            render_center_subtab_bar(app, ui, ctx);
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("СОРТИРОВКА // ПАКЕТНЫЙ РЕНЕЙМЕР")
                            .size(18.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "ПРАВИЛА ИМЁН  //  ЖИВОЙ ПРЕДПРОСМОТР  //  БЕЗ ПЕРЕЗАПИСИ  //  UNDO-ЖУРНАЛ",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            show_preview_table(ui, app);
        });

    if choose_folder {
        let drives = app.drives.clone();
        let picked = pick_folder_for_drive(
            "Выберите папку для пакетного переименования",
            &drives,
            drives.first().map(PathBuf::as_path),
            &[],
        );
        if let Some(folder) = picked {
            let state = &mut app.batch_rename;
            state.folder = Some(folder);
            state.plan = None;
            state.inspected = None;
            state.preview_key = None;
            state.preview_id = state.preview_id.wrapping_add(1);
            state.scanning = false;
            state.status = None;
        }
    }
    if apply_clicked {
        start_apply(app, ctx);
    }
    if undo_clicked {
        start_undo(app, ctx);
    }
    schedule_preview(app, ctx);
}

fn show_left_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    choose_folder: &mut bool,
    apply_clicked: &mut bool,
    undo_clicked: &mut bool,
) {
    let state = &mut app.batch_rename;
    let busy = state.is_busy();
    let mut rules = state.rules.clone();
    ui.spacing_mut().item_spacing = vec2(0.0, 7.0);

    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 4.0).max(120.0));
            ui.label(
                RichText::new("ИСХОДНАЯ ПАПКА")
                    .size(11.5)
                    .color(MUTED)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        state
                            .folder
                            .as_ref()
                            .map(|folder| folder.display().to_string())
                            .unwrap_or_else(|| "Папка не выбрана".to_string()),
                    )
                    .size(11.5)
                    .color(TEXT),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            if cut_button_sized(
                ui,
                "ВЫБРАТЬ ПАПКУ",
                Some(ui.available_width().max(100.0)),
                Color32::from_rgb(70, 16, 22),
                WHITE,
                true,
                !busy,
            )
            .clicked()
            {
                *choose_folder = true;
            }
        });

    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 4.0).max(120.0));
            ui.label(
                RichText::new("ПРАВИЛА ПЕРЕИМЕНОВАНИЯ")
                    .size(11.5)
                    .color(MUTED)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.add_enabled_ui(!busy, |ui| {
                ui.checkbox(
                    &mut rules.clean_junk,
                    RichText::new("Убирать теги и скобки ([...], 1080p, _final)").size(11.5),
                );
                ui.checkbox(
                    &mut rules.replace_underscores,
                    RichText::new("Заменять _ на пробелы и схлопывать пробелы").size(11.5),
                );
                ui.add_space(4.0);
                ui.label(RichText::new("НАЙТИ").size(10.5).color(MUTED).strong());
                ui.add(
                    egui::TextEdit::singleline(&mut rules.find)
                        .hint_text("текст для поиска")
                        .desired_width(f32::INFINITY),
                );
                ui.label(
                    RichText::new("ЗАМЕНИТЬ НА")
                        .size(10.5)
                        .color(MUTED)
                        .strong(),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut rules.replace)
                        .hint_text("на что заменить")
                        .desired_width(f32::INFINITY),
                );
                ui.checkbox(
                    &mut rules.case_insensitive,
                    RichText::new("Без учёта регистра").size(11.5),
                );
                ui.add_space(4.0);
                ui.checkbox(
                    &mut rules.prepend_date,
                    RichText::new("Добавлять дату файла (ГГГГ-ММ-ДД_)").size(11.5),
                );
                ui.checkbox(
                    &mut rules.numbering,
                    RichText::new("Последовательная нумерация (Префикс_001)").size(11.5),
                );
                ui.add_enabled_ui(rules.numbering, |ui| {
                    ui.label(RichText::new("ПРЕФИКС").size(10.5).color(MUTED).strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut rules.number_prefix)
                            .hint_text("пусто — имя файла")
                            .desired_width(f32::INFINITY),
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("НАЧАТЬ С").size(10.5).color(MUTED).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut start = rules.number_start.min(u32::MAX as u64) as u32;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut start)
                                        .speed(1.0)
                                        .range(0..=u32::MAX),
                                )
                                .changed()
                            {
                                rules.number_start = u64::from(start);
                            }
                        });
                    });
                });
            });
        });

    if rules != state.rules {
        state.rules = rules;
    }

    let changed = state.plan.as_ref().map_or(0, |plan| plan.changed_count);
    let can_apply = !busy && state.plan.is_some() && changed > 0;
    ui.add_space(2.0);
    if cut_button_sized(
        ui,
        &format!("ПЕРЕИМЕНОВАТЬ ({changed})"),
        Some(ui.available_width().max(100.0)),
        ACCENT,
        WHITE,
        true,
        can_apply,
    )
    .clicked()
    {
        *apply_clicked = true;
    }
    if cut_button_sized(
        ui,
        "ОТМЕНИТЬ (UNDO)",
        Some(ui.available_width().max(100.0)),
        Color32::from_rgb(38, 38, 46),
        TEXT,
        true,
        state.undo_available && !busy,
    )
    .clicked()
    {
        *undo_clicked = true;
    }
    if let Some((message, error)) = state.status.as_ref() {
        ui.add(
            egui::Label::new(RichText::new(message).size(11.0).color(if *error {
                Color32::from_rgb(225, 42, 58)
            } else {
                TEXT
            }))
            .wrap(),
        );
    }
    ui.add(
        egui::Label::new(
            RichText::new(
                "Изменяются только имена файлов верхнего уровня выбранной папки. Расширения и содержимое не затрагиваются. Коллизии автоматически получают суффикс (1), (2), …",
            )
            .size(10.5)
            .color(MUTED),
        )
        .wrap(),
    );
}

fn show_preview_table(ui: &mut Ui, app: &mut VideoDupesApp) {
    let state = &app.batch_rename;
    let plan = state.plan.clone();
    let mut new_inspected: Option<usize> = None;

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ПРЕДПРОСМОТР ПЕРЕИМЕНОВАНИЯ")
                .size(14.5)
                .color(WHITE)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (files, changed) = plan
                .as_ref()
                .map_or((0, 0), |plan| (plan.items.len(), plan.changed_count));
            ui.label(
                RichText::new(format!("ФАЙЛОВ: {files}   //   ИЗМЕНИТСЯ: {changed}"))
                    .size(12.0)
                    .color(if changed > 0 { ACCENT_BRIGHT } else { MUTED })
                    .strong(),
            );
        });
    });
    ui.add_space(8.0);

    if state.scanning && plan.is_none() {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(14.0));
            ui.label(
                RichText::new("СТРОИМ ПРЕДПРОСМОТР…")
                    .size(12.0)
                    .color(ACCENT_BRIGHT)
                    .strong(),
            );
        });
        return;
    }
    if state.folder.is_none() {
        empty_hint(
            ui,
            "Выберите папку слева. Предпросмотр «Было → Стало» появится здесь и будет обновляться при изменении правил.",
        );
        return;
    }
    let Some(plan) = plan else {
        empty_hint(
            ui,
            "Предпросмотр ещё не готов. Измените правило или дождитесь фонового расчёта.",
        );
        return;
    };
    if plan.items.is_empty() {
        empty_hint(
            ui,
            "В выбранной папке нет файлов верхнего уровня для переименования (подпапки не затрагиваются).",
        );
        return;
    }

    let width = ui.available_width().max(200.0);
    let col_w = ((width - 26.0) / 2.0).max(80.0);
    let row_h = 26.0;
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new("БЫЛО").size(10.5).color(MUTED).strong());
        ui.add_space(col_w - 30.0);
        ui.label(RichText::new("СТАЛО").size(10.5).color(MUTED).strong());
    });
    ui.add_space(3.0);
    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_batch_rename_table")
        .auto_shrink([false, false])
        .show_rows(ui, row_h, plan.items.len(), |ui, range| {
            for index in range {
                let item = &plan.items[index];
                let selected = state.inspected == Some(index);
                let (rect, response) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
                let painter = ui.painter().clone();
                let fill = if selected {
                    Color32::from_rgb(46, 16, 22)
                } else if index % 2 == 0 {
                    Color32::from_rgb(18, 18, 22)
                } else {
                    Color32::from_rgb(15, 15, 19)
                };
                painter.rect_filled(rect, CornerRadius::ZERO, fill);
                if item.changed {
                    painter.rect_filled(
                        Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                        CornerRadius::ZERO,
                        ACCENT_BRIGHT,
                    );
                }
                let center_y = rect.center().y;
                let left_rect =
                    Rect::from_min_max(rect.min, pos2(rect.left() + col_w, rect.bottom()));
                let right_rect =
                    Rect::from_min_max(pos2(rect.left() + col_w, rect.top()), rect.max);
                painter.with_clip_rect(left_rect).text(
                    pos2(rect.left() + 9.0, center_y),
                    Align2::LEFT_CENTER,
                    if item.changed {
                        format!("● {}", item.original_name)
                    } else {
                        item.original_name.clone()
                    },
                    FontId::proportional(12.0),
                    if item.changed { TEXT } else { MUTED },
                );
                painter.with_clip_rect(right_rect).text(
                    pos2(rect.left() + col_w + 8.0, center_y),
                    Align2::LEFT_CENTER,
                    format!("→ {}", item.new_name),
                    FontId::proportional(12.0),
                    if item.changed {
                        if selected { WHITE } else { ACCENT_BRIGHT }
                    } else {
                        MUTED
                    },
                );
                if response.clicked() {
                    new_inspected = Some(index);
                }
                if response.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            }
        });
    if let Some(index) = new_inspected {
        app.batch_rename.inspected = Some(index);
    }
}

fn empty_hint(ui: &mut Ui, text: &str) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(MUTED)).wrap());
        });
}

fn show_inspector(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    let state = &app.batch_rename;
    let plan = state.plan.as_ref();
    let selected = state
        .inspected
        .filter(|index| plan.is_some_and(|plan| *index < plan.items.len()));
    let has_selection = selected.is_some();
    let files = plan.map_or(0, |plan| plan.items.len());
    let changed = plan.map_or(0, |plan| plan.changed_count);
    let active_rules = active_rule_summary(&state.rules);
    let telemetry = vec![
        (
            "ВЫБРАННАЯ ПАПКА",
            state
                .folder
                .as_ref()
                .map(|folder| folder.display().to_string())
                .unwrap_or_else(|| "—".to_string()),
            false,
        ),
        ("ФАЙЛОВ В ПАПКЕ", files.to_string(), false),
        ("БУДЕТ ИЗМЕНЕНО", changed.to_string(), true),
        ("АКТИВНЫЕ ПРАВИЛА", active_rules, false),
        (
            "СОСТОЯНИЕ",
            if state.applying {
                "ПЕРЕИМЕНОВАНИЕ"
            } else if state.undo_busy {
                "ОТКАТ"
            } else if state.scanning {
                "ПРЕДПРОСМОТР"
            } else if plan.is_some() {
                "ПЛАН ГОТОВ"
            } else {
                "ОЖИДАНИЕ"
            }
            .to_string(),
            true,
        ),
        (
            "UNDO-ЖУРНАЛ",
            if state.undo_available {
                "ДОСТУПЕН"
            } else {
                "ПУСТ"
            }
            .to_string(),
            state.undo_available,
        ),
    ];
    let spec = SharedInspectorSpec {
        badge: if has_selection {
            "● СТРОКА ВЫБРАНА"
        } else {
            "○ ФАЙЛ НЕ ВЫБРАН"
        },
        selected: has_selection,
        monitor_mode: "ПАКЕТНЫЙ РЕНЕЙМЕР",
        cache_present: plan.is_some(),
        is_scanning: state.scanning,
        scroll_id: "vd_batch_rename_inspector_scroll",
        telemetry: &telemetry,
        help_title: "Как работает пакетный ренеймер",
        help_body: "Правила применяются к основе имени последовательно: чистка тегов и скобок, замена подчёркиваний, поиск и замена, дата файла, нумерация. Расширение всегда сохраняется. План показывает «Было → Стало» и заранее разрешает коллизии суффиксом (1), (2), … Перезапись существующих файлов запрещена. Каждое успешное переименование записывается в отдельный Undo-журнал void_cleaner_data и откатывается кнопкой «ОТМЕНИТЬ (UNDO)».",
    };
    shared_inspector_panel(ui, width, &spec, |ui| {
        let Some(index) = selected else {
            return;
        };
        let Some(item) = plan.and_then(|plan| plan.items.get(index)) else {
            return;
        };
        ui.add_space(4.0);
        ui.label(
            RichText::new("ВЫБРАННЫЙ ФАЙЛ")
                .size(11.0)
                .color(MUTED)
                .strong(),
        );
        ui.label(
            RichText::new(&item.original_name)
                .size(12.0)
                .color(WHITE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.label(RichText::new("БЫЛО").size(10.5).color(MUTED).strong());
        ui.add(egui::Label::new(RichText::new(&item.original_name).size(11.5).color(TEXT)).wrap());
        ui.label(RichText::new("СТАЛО").size(10.5).color(MUTED).strong());
        ui.add(
            egui::Label::new(
                RichText::new(&item.new_name)
                    .size(11.5)
                    .color(if item.changed { ACCENT_BRIGHT } else { MUTED }),
            )
            .wrap(),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "СТАТУС: {}",
                if item.changed {
                    "БУДЕТ ПЕРЕИМЕНОВАН"
                } else {
                    "БЕЗ ИЗМЕНЕНИЙ"
                }
            ))
            .size(10.5)
            .color(if item.changed { ACCENT_BRIGHT } else { MUTED })
            .strong(),
        );
    });
}

fn active_rule_summary(rules: &RenameRules) -> String {
    let mut active: Vec<&str> = Vec::new();
    if rules.clean_junk {
        active.push("чистка тегов");
    }
    if rules.replace_underscores {
        active.push("пробелы");
    }
    if !rules.find.is_empty() {
        active.push("поиск/замена");
    }
    if rules.prepend_date {
        active.push("дата");
    }
    if rules.numbering {
        active.push("нумерация");
    }
    if active.is_empty() {
        "нет".to_string()
    } else {
        active.join(", ")
    }
}

fn schedule_preview(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.batch_rename;
    if state.applying || state.undo_busy {
        return;
    }
    let Some(folder) = state.folder.clone() else {
        return;
    };
    let key = (folder.clone(), state.rules.clone());
    if state.preview_key.as_ref() == Some(&key) {
        return;
    }
    state.preview_key = Some(key);
    state.preview_id = state.preview_id.wrapping_add(1);
    let id = state.preview_id;
    state.scanning = true;
    let rules = state.rules.clone();
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let plan = batch_rename::build_plan(&folder, &rules);
        let _ = tx.send(UiMessage::BatchRenamePreviewReady {
            id,
            plan: Box::new(plan),
        });
        ctx.request_repaint();
    });
}

fn start_apply(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.batch_rename;
    if state.is_busy() {
        return;
    }
    let Some(plan) = state.plan.clone() else {
        state.status = Some((
            "Сначала дождитесь построения предпросмотра.".to_string(),
            true,
        ));
        return;
    };
    if plan.changed_count == 0 {
        state.status = Some(("Нет строк, которые нужно переименовать.".to_string(), true));
        return;
    }
    state.applying = true;
    state.status = Some((
        format!("Переименование файлов: {}…", plan.changed_count),
        false,
    ));
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome = batch_rename::execute_plan(&plan);
        let _ = tx.send(UiMessage::BatchRenameApplyFinished(Box::new(outcome)));
        ctx.request_repaint();
    });
}

fn start_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.batch_rename;
    if state.is_busy() || !state.undo_available {
        return;
    }
    state.undo_busy = true;
    state.status = Some(("Откат пакетного переименования…".to_string(), false));
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome = batch_rename::undo_last_rename();
        let _ = tx.send(UiMessage::BatchRenameUndoFinished(Box::new(outcome)));
        ctx.request_repaint();
    });
}
