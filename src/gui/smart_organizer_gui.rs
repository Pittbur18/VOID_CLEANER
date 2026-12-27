//! Вкладка «СОРТИРОВКА → УМНАЯ РАСКЛАДКА»: полностью независимый интерфейс
//! «Умного сортировщика папок». Не использует состояние и настройки старой
//! сортировки «ПО ЦЕЛЕВЫМ ПАПКАМ».

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use crate::media::MediaKind;
use crate::smart_organizer::{
    self, ScanDepth, SmartLayout, SmartMode, SmartMoveOutcome, SmartOptions, SmartOrganizerConfig,
    SmartPlan, UndoOutcome,
};

pub(super) struct SmartOrganizerTabState {
    pub sources: Vec<PathBuf>,
    /// Видео, фото, музыка (совместимые фильтры-подсказки для пользователя).
    pub include: [bool; 3],
    pub mode: SmartMode,
    pub depth: ScanDepth,
    pub min_files_threshold: usize,
    pub cooldown_minutes: u64,
    pub auto_sort_enabled: bool,
    pub autostart_enabled: bool,
    pub plan: Option<SmartPlan>,
    pub scanning: bool,
    pub scan_cancel: Option<Arc<AtomicBool>>,
    /// Приёмник результата именно этого запуска Dry-Run. Отдельный канал
    /// позволяет заметить `Disconnected`, если фоновый поток паниковал.
    pub scan_rx: Option<std::sync::mpsc::Receiver<(u64, SmartPlan)>>,
    /// Живой счётчик просмотренных файлов для строки статуса.
    pub scan_progress: Option<Arc<AtomicU64>>,
    pub moving: bool,
    pub trash_busy: bool,
    pub undo_busy: bool,
    pub undo_available: bool,
    pub vacuum_ack: bool,
    pub scan_id: u64,
    pub scanned: u64,
    pub errors: u64,
    pub status: Option<(String, bool)>,
}

impl SmartOrganizerTabState {
    pub(super) fn new(config: &SmartOrganizerConfig) -> Self {
        Self {
            sources: config.sources.clone(),
            include: [
                config.include_video,
                config.include_photo,
                config.include_music,
            ],
            mode: config.mode,
            depth: config.depth,
            min_files_threshold: config.min_files_threshold.max(1),
            cooldown_minutes: config.cooldown_minutes,
            auto_sort_enabled: config.auto_sort_enabled,
            autostart_enabled: smart_organizer::autostart_enabled(),
            plan: None,
            scanning: false,
            scan_cancel: None,
            scan_rx: None,
            scan_progress: None,
            moving: false,
            trash_busy: false,
            undo_busy: false,
            undo_available: smart_organizer::has_undo_journal(&smart_organizer::undo_journal_path()),
            vacuum_ack: false,
            scan_id: 0,
            scanned: 0,
            errors: 0,
            status: None,
        }
    }

    pub(super) fn to_config(&self) -> SmartOrganizerConfig {
        SmartOrganizerConfig {
            sources: self.sources.clone(),
            include_video: self.include[0],
            include_photo: self.include[1],
            include_music: self.include[2],
            mode: self.mode,
            depth: self.depth,
            min_files_threshold: self.min_files_threshold.max(1),
            cooldown_minutes: self.cooldown_minutes,
            auto_sort_enabled: self.auto_sort_enabled,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.scanning || self.moving || self.trash_busy || self.undo_busy
    }

    pub(super) fn is_scan_cancelling(&self) -> bool {
        self.scanning
            && self
                .scan_cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub(super) fn cancel_scan(&mut self) {
        if let Some(flag) = &self.scan_cancel {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn layout(&self) -> SmartLayout {
        SmartLayout {
            mode: self.mode,
            depth: self.depth,
        }
    }

    fn options(&self) -> SmartOptions {
        SmartOptions {
            depth: self.depth,
            min_files_threshold: self.min_files_threshold.max(1),
            cooldown_minutes: self.cooldown_minutes,
        }
    }

    fn reset_results_after_layout_change(&mut self) {
        self.plan = None;
        self.vacuum_ack = false;
        self.scanned = 0;
        self.errors = 0;
    }
}

pub(super) fn start_smart_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    if state.sources.is_empty() {
        state.status = Some((
            "Добавьте хотя бы одну исходную папку для «Умной раскладки».".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if state.depth.is_vacuum() {
        let blocked: Vec<String> = state
            .sources
            .iter()
            .filter_map(|source| smart_organizer::vacuum_guard(source).err())
            .collect();
        if !blocked.is_empty() {
            state.status = Some((blocked.join(" "), true));
            app.play_sound(SoundEvent::Warning);
            return;
        }
    }
    state.scan_id += 1;
    let id = state.scan_id;
    state.scanning = true;
    state.plan = None;
    state.vacuum_ack = false;
    state.scanned = 0;
    state.errors = 0;
    state.status = Some((
        "Построение Dry-Run плана… Просмотрено файлов: 0".to_string(),
        false,
    ));
    let sources = state.sources.clone();
    let layout = state.layout();
    let options = state.options();
    let cancel = Arc::new(AtomicBool::new(false));
    state.scan_cancel = Some(cancel.clone());
    let progress = Arc::new(AtomicU64::new(0));
    state.scan_progress = Some(progress.clone());
    let (tx, rx) = std::sync::mpsc::channel::<(u64, SmartPlan)>();
    state.scan_rx = Some(rx);
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    let spawn = std::thread::Builder::new()
        .name("vd-smart-dry-run".to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                smart_organizer::smart_sort_plan_with_progress(
                    &sources,
                    layout,
                    options,
                    Some(cancel.as_ref()),
                    Some(progress.as_ref()),
                )
            }));
            if let Ok(plan) = result {
                let _ = tx.send((id, plan));
            }
            // При панике `tx` закрывается, не отправив результат: UI увидит
            // `TryRecvError::Disconnected` и сбросит ожидание.
            ctx2.request_repaint();
        });
    if let Err(error) = spawn {
        state.scanning = false;
        state.scan_cancel = None;
        state.scan_progress = None;
        state.scan_rx = None;
        state.status = Some((
            format!("Не удалось запустить фоновую задачу построения плана: {error}"),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
    }
}

/// Опрашивает канал построения Dry-Run плана. Вызывается из `update()` в
/// каждом кадре, независимо от активной вкладки и режима анимаций.
pub(super) fn poll_smart_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let Some(rx) = app.smart_organizer.scan_rx.take() else {
        return;
    };
    let (received, disconnected) = match rx.try_recv() {
        Ok(message) => (Some(message), false),
        Err(std::sync::mpsc::TryRecvError::Empty) => (None, false),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => (None, true),
    };
    if let Some((id, plan)) = received {
        handle_smart_scan_finished(app, id, plan, ctx);
    } else if disconnected {
        handle_smart_scan_disconnected(app, ctx);
    } else {
        if let Some(progress) = app.smart_organizer.scan_progress.as_ref() {
            let seen = progress.load(Ordering::Relaxed);
            app.smart_organizer.scanned = seen;
            if app.smart_organizer.scanning && !app.smart_organizer.is_scan_cancelling() {
                app.smart_organizer.status = Some((
                    format!("Построение Dry-Run плана… Просмотрено файлов: {seen}"),
                    false,
                ));
            }
        }
        app.smart_organizer.scan_rx = Some(rx);
    }
    if app.smart_organizer.scanning {
        // Гарантированный кадр даже при AnimationMode::Off: обновляем прогресс.
        ctx.request_repaint();
    }
}

fn handle_smart_scan_disconnected(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    state.scanning = false;
    state.scan_cancel = None;
    state.scan_progress = None;
    state.scan_rx = None;
    state.plan = None;
    state.status = Some((
        "Фоновая задача построения Dry-Run плана неожиданно завершилась. План не построен — проверьте доступ к папкам и запустите сканирование ещё раз.".to_string(),
        true,
    ));
    app.set_status(
        "Построение Dry-Run плана прервано: фоновый поток завершился с ошибкой.".to_string(),
        true,
    );
    app.play_sound(SoundEvent::Warning);
    ctx.request_repaint();
}

fn start_smart_move(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    let Some(plan) = state.plan.clone() else {
        state.status = Some((
            "Сначала постройте Dry-Run план кнопкой «СОБРАТЬ DRY-RUN ПЛАН».".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    };
    if plan.depth.is_vacuum() && !state.vacuum_ack {
        state.status = Some((
            "Подтвердите чекбоксом, что понимаете изменение структуры подпапок.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if plan.selected_move_count() == 0 {
        state.status = Some(("Нет отмеченных файлов для переноса.".to_string(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.moving = true;
    state.status = Some((
        format!("Перенос по плану: {} файл(ов)…", plan.selected_move_count()),
        false,
    ));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut outcome = smart_organizer::execute_smart_plan(&plan);
        if let Err(error) = smart_organizer::record_undo_transaction(&outcome.transaction) {
            outcome
                .errors
                .push(format!("не удалось записать Undo-журнал: {error}"));
        }
        let _ = tx.send(UiMessage::SmartOrganizerMoveFinished(Box::new(outcome)));
        ctx2.request_repaint();
    });
}

fn start_smart_duplicates_trash(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    let Some(plan) = state.plan.clone() else {
        return;
    };
    let selection = plan.effective_selection();
    let duplicates: Vec<smart_organizer::SmartItem> = plan
        .items
        .iter()
        .zip(selection)
        .filter(|(item, selected)| *selected && !item.is_dir && item.duplicate_of.is_some())
        .map(|(item, _)| item.clone())
        .collect();
    if duplicates.is_empty() {
        state.status = Some((
            "Нет отмеченных дублей для удаления в корзину.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.trash_busy = true;
    state.status = Some((
        format!(
            "Перемещение дублей в корзину: {} файл(ов)…",
            duplicates.len()
        ),
        false,
    ));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut trashed = 0_usize;
        let mut errors = Vec::new();
        for item in duplicates {
            let metadata = match std::fs::metadata(&item.source) {
                Ok(metadata) => metadata,
                Err(error) => {
                    errors.push(format!("{}: {error}", item.source.display()));
                    continue;
                }
            };
            let Ok(modified) = metadata.modified() else {
                errors.push(format!(
                    "{}: не удалось получить время изменения",
                    item.source.display()
                ));
                continue;
            };
            let info = FileInfo {
                path: item.source.clone(),
                size: metadata.len(),
                modified,
            };
            match remove_scanned_file_detailed(&info, RemovalMode::Trash, false) {
                Ok(_) => trashed += 1,
                Err(failure) => errors.push(failure.message),
            }
        }
        let _ = tx.send(UiMessage::SmartOrganizerDuplicatesFinished { trashed, errors });
        ctx2.request_repaint();
    });
}

fn start_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    if !state.undo_available {
        state.status = Some((
            "Отменять нечего: в журнале нет транзакций «Умной раскладки».".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.undo_busy = true;
    state.status = Some(("Откат последней сортировки из журнала…".to_string(), false));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let journal = smart_organizer::undo_last_transaction();
        let outcome = UndoOutcome {
            restored: journal.outcome.restored,
            errors: journal.outcome.errors.clone(),
            failed_records: journal.outcome.failed_records.clone(),
        };
        let _ = tx.send(UiMessage::SmartOrganizerUndoFinished {
            outcome: Box::new(outcome),
            had_transaction: journal.had_transaction,
        });
        let _ = journal.remaining_transactions;
        ctx2.request_repaint();
    });
}

pub(super) fn handle_smart_scan_finished(
    app: &mut VideoDupesApp,
    id: u64,
    plan: SmartPlan,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    if id != state.scan_id {
        return;
    }
    state.scanning = false;
    state.scan_rx = None;
    state.scan_progress = None;
    let cancelled = state
        .scan_cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled {
        state.status = Some(("Построение плана отменено.".to_string(), false));
        ctx.request_repaint();
        return;
    }
    state.scanned = plan.scanned;
    state.errors = plan.errors.len() as u64;
    let (dirs, files, protected) = plan.summary();
    let summary = format!(
        "Dry-Run: будет создано папок — {dirs}; перемещено файлов — {files}; защищено папок проектов/программ — {protected}. Пропущено: свежих — {}; заблокированных — {}; дублей — {}; помех — {}.",
        plan.skipped_cooldown, plan.skipped_locked, plan.skipped_duplicates, plan.skipped_junk
    );
    state.vacuum_ack = false;
    state.depth = plan.depth;
    state.plan = Some(plan);
    state.status = Some((summary, false));
    app.play_sound(SoundEvent::ScanComplete);
    ctx.request_repaint();
}

pub(super) fn handle_smart_move_finished(
    app: &mut VideoDupesApp,
    outcome: SmartMoveOutcome,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.moving = false;
    state.undo_available = true;
    let errors = outcome.errors.len();
    let summary = format!(
        "Сортировка завершена: перенесено {}; дублей в цели — {}; переименовано — {}; ошибок — {}.",
        outcome.moved,
        outcome.duplicates.len(),
        outcome.renamed,
        errors
    );
    state.plan = None;
    state.vacuum_ack = false;
    state.status = Some((summary.clone(), errors > 0));
    let moved_any = outcome.moved > 0 || !outcome.duplicates.is_empty() || outcome.renamed > 0;
    let rescan = state.depth == ScanDepth::Vacuum || state.mode == SmartMode::Extensions;
    app.set_status(summary, errors > 0);
    app.play_sound(if errors > 0 || !moved_any {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    if rescan {
        start_smart_scan(app, ctx);
    }
    ctx.request_repaint();
}

pub(super) fn handle_smart_duplicates_finished(
    app: &mut VideoDupesApp,
    trashed: usize,
    errors: Vec<String>,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.trash_busy = false;
    let text = format!(
        "Дубли-источники (BLAKE3): перемещено в корзину — {}; ошибок — {}.",
        trashed,
        errors.len()
    );
    if !errors.is_empty() {
        state.status = Some((format!("{text} {}", errors[0]), true));
    } else {
        state.status = Some((text.clone(), false));
    }
    state.plan = None;
    let is_error = !errors.is_empty();
    app.set_status(text, is_error);
    app.play_sound(if is_error || trashed == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    start_smart_scan(app, ctx);
    ctx.request_repaint();
}

pub(super) fn handle_smart_undo_finished(
    app: &mut VideoDupesApp,
    outcome: UndoOutcome,
    had_transaction: bool,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.undo_busy = false;
    state.undo_available = smart_organizer::has_undo_journal(&smart_organizer::undo_journal_path());
    let failed = outcome.failed_records.len();
    let text = if had_transaction {
        format!(
            "Отмена «Умной раскладки»: возвращено файлов — {}; не удалось вернуть — {}.",
            outcome.restored, failed
        )
    } else {
        "Отмена: активный Undo-журнал пуст.".to_string()
    };
    state.status = Some((text.clone(), failed > 0 || !had_transaction));
    app.set_status(text, failed > 0 || !had_transaction);
    app.play_sound(if !had_transaction || failed > 0 || outcome.restored == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    if outcome.restored > 0 {
        start_smart_scan(app, ctx);
    }
    ctx.request_repaint();
}

fn smart_left_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    add_source: &mut bool,
    start_scan_clicked: &mut bool,
    cancel_clicked: &mut bool,
    start_move_clicked: &mut bool,
    remove_source: &mut Option<usize>,
) {
    let busy = app.smart_organizer.is_busy();
    let selected = app
        .smart_organizer
        .plan
        .as_ref()
        .map_or(0, SmartPlan::selected_move_count);
    let confirmed = !app.smart_organizer.depth.is_vacuum() || app.smart_organizer.vacuum_ack;
    let can_scan = !busy && !app.smart_organizer.sources.is_empty();
    let cancelling = app.smart_organizer.is_scan_cancelling();
    let scanning = app.smart_organizer.scanning;
    let scanned = app.smart_organizer.scanned;

    settings_shell(
        ui,
        "УМНАЯ РАСКЛАДКА",
        "DRY-RUN · ПРЕДОХРАНИТЕЛИ · РАСШИРЕННЫЙ UNDO",
        "vd_smart_left",
        |ui| {
            config_card_icon(
                ui,
                Some(CardIcon::Filters),
                "РЕЖИМ, ГЛУБИНА И ПОРОГ",
                |ui| {
                    let mut mode = app.smart_organizer.mode;
                    let mut depth = app.smart_organizer.depth;
                    let mut threshold = app.smart_organizer.min_files_threshold as u32;
                    let mut cooldown = app.smart_organizer.cooldown_minutes as u32;
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.label(RichText::new("РЕЖИМ").size(9.0).color(MUTED).strong());
                        egui::ComboBox::from_id_salt("vd_smart_mode")
                            .selected_text(RichText::new(mode.label()).size(10.2).color(TEXT))
                            .width(ui.available_width().max(120.0))
                            .show_ui(ui, |ui| {
                                for option in SmartMode::ALL {
                                    ui.selectable_value(&mut mode, option, option.label());
                                }
                            });
                        ui.label(RichText::new(mode.hint()).size(9.0).color(MUTED));
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new("ГЛУБИНА СКАНИРОВАНИЯ")
                                .size(9.0)
                                .color(MUTED)
                                .strong(),
                        );
                        egui::ComboBox::from_id_salt("vd_smart_depth")
                            .selected_text(RichText::new(depth.label()).size(10.0).color(TEXT))
                            .width(ui.available_width().max(120.0))
                            .show_ui(ui, |ui| {
                                for option in ScanDepth::ALL {
                                    ui.selectable_value(&mut depth, option, option.label());
                                }
                            });
                        ui.label(
                            RichText::new(depth.hint()).size(9.0).color(if depth.is_vacuum() {
                                ACCENT_BRIGHT
                            } else {
                                MUTED
                            }),
                        );
                        ui.add_space(5.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("ПОРОГ ФАЙЛОВ ≥")
                                    .size(9.0)
                                    .color(MUTED)
                                    .strong(),
                            );
                            ui.add(
                                egui::DragValue::new(&mut threshold)
                                    .speed(0.2)
                                    .range(1..=100_000),
                            );
                            ui.label(
                                RichText::new("СВЕЖИЕ, МИН")
                                    .size(9.0)
                                    .color(MUTED)
                                    .strong(),
                            );
                            ui.add(
                                egui::DragValue::new(&mut cooldown)
                                    .speed(1.0)
                                    .range(0..=100_000),
                            );
                        });
                        ui.label(
                            RichText::new(
                                "Категория создаётся при наличии ≥ N файлов; иначе файлы уходят в «Прочее». Файлы моложе буфера, недокачки, скрытые/системные и заблокированные не трогаются. Пары html+_files и видео+субтитры переносятся вместе.",
                            )
                            .size(9.0)
                            .color(MUTED),
                        );
                    });
                    if mode != app.smart_organizer.mode
                        || depth != app.smart_organizer.depth
                        || threshold as usize != app.smart_organizer.min_files_threshold
                        || cooldown as u64 != app.smart_organizer.cooldown_minutes
                    {
                        app.smart_organizer.mode = mode;
                        app.smart_organizer.depth = depth;
                        app.smart_organizer.min_files_threshold = (threshold as usize).max(1);
                        app.smart_organizer.cooldown_minutes = cooldown as u64;
                        app.config_dirty = true;
                        if !busy {
                            app.smart_organizer.reset_results_after_layout_change();
                        }
                    }
                },
            );

            config_card_icon(
                ui,
                Some(CardIcon::Sources),
                "ШАГ 1: ОТКУДА БРАТЬ ФАЙЛЫ",
                |ui| {
                    let drives = app.drives.clone();
                    let mut edited_sources = app.smart_organizer.sources.clone();
                    let grid_changed =
                        drive_chip_grid(ui, "vd_smart_drive_chips", &drives, &mut edited_sources);
                    if grid_changed && !busy {
                        app.smart_organizer.sources = edited_sources;
                        app.config_dirty = true;
                    }
                    let extras: Vec<(usize, PathBuf)> = app
                        .smart_organizer
                        .sources
                        .iter()
                        .enumerate()
                        .filter(|(_, source)| !config::is_drive_root(source))
                        .map(|(index, source)| (index, source.clone()))
                        .collect();
                    for (index, source) in extras {
                        if folder_row(
                            ui,
                            ("vd_smart_source", index),
                            &source,
                            "Убрать папку-источник",
                        ) {
                            *remove_source = Some(index);
                        }
                    }
                    if cut_button_full(ui, "＋ ДОБАВИТЬ ПАПКУ-ИСТОЧНИК", ACCENT, WHITE, true, !busy)
                        .clicked()
                    {
                        *add_source = true;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("ТИПЫ ФАЙЛОВ")
                            .size(10.0)
                            .color(MUTED)
                            .strong(),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                        for (index, kind) in MediaKind::ALL.iter().enumerate() {
                            let label = format!("[ {} ]", kind.label());
                            let active = app.smart_organizer.include[index];
                            let response = egui::Button::new(
                                RichText::new(label)
                                    .size(10.8)
                                    .color(if active { WHITE } else { TEXT })
                                    .strong(),
                            )
                            .fill(if active {
                                Color32::from_rgb(64, 14, 20)
                            } else {
                                Color32::from_rgb(20, 18, 22)
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if active { ACCENT_BRIGHT } else { BORDER },
                            ))
                            .corner_radius(CornerRadius::same(2))
                            .min_size(vec2(0.0, 32.0));
                            if ui.add_enabled(!busy, response).clicked() {
                                app.smart_organizer.include[index] = !active;
                                app.config_dirty = true;
                            }
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Режим «Умная раскладка» сам определяет категории по расширению; вложенные папки проектов, игр и программ защищены предохранителями.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
                },
            );

            config_card_icon(
                ui,
                Some(CardIcon::Filters),
                "ШАГ 2: DRY-RUN ЗАПУСК",
                |ui| {
                    let (label, enabled) = if scanning {
                        if cancelling {
                            ("ОСТАНОВКА…", false)
                        } else {
                            ("■ ОСТАНОВИТЬ ПОСТРОЕНИЕ", true)
                        }
                    } else {
                        ("СОБРАТЬ DRY-RUN ПЛАН", can_scan)
                    };
                    if cut_button_full(ui, label, ACCENT, WHITE, true, enabled).clicked() {
                        if scanning {
                            *cancel_clicked = true;
                        } else {
                            *start_scan_clicked = true;
                        }
                    }
                    if scanning {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(12.0));
                            ui.label(
                                RichText::new(if cancelling {
                                    "ОСТАНОВКА ПОСТРОЕНИЯ…".to_string()
                                } else {
                                    format!("ИДЁТ ПОСТРОЕНИЕ DRY-RUN ПЛАНА… ПРОСМОТРЕНО: {scanned}")
                                })
                                .size(9.8)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                            );
                        });
                    } else if app.smart_organizer.moving || app.smart_organizer.trash_busy {
                        ui.label(
                            RichText::new("ИДЁТ ОПЕРАЦИЯ С ФАЙЛАМИ…")
                                .size(9.8)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                    }
                    if let Some((text, error)) = app.smart_organizer.status.clone() {
                        ui.label(RichText::new(text).size(9.6).color(if error {
                            Color32::from_rgb(222, 150, 130)
                        } else {
                            TEXT
                        }));
                    }
                    ui.label(
                        RichText::new(
                            "Dry-Run ничего не меняет на диске: сначала план и сводка, затем перенос только отмеченных файлов.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
                },
            );

            config_card_icon(
                ui,
                Some(CardIcon::Filters),
                "СИСТЕМА: АВТОЗАПУСК И РАСПИСАНИЕ",
                |ui| {
                    let mut auto_sort = app.smart_organizer.auto_sort_enabled;
                    if ui
                        .add_enabled(
                            !busy,
                            egui::Checkbox::new(
                                &mut auto_sort,
                                RichText::new("Ежедневная тихая автосортировка в трее")
                                    .size(9.8)
                                    .color(TEXT),
                            ),
                        )
                        .changed()
                    {
                        app.smart_organizer.auto_sort_enabled = auto_sort;
                        app.config_dirty = true;
                    }
                    ui.label(
                        RichText::new(
                            "В автоматическом режиме «Пылесос» запрещён: только верхний уровень или локальная рекурсия. Пропущенный после сна ПК запуск выполняется при первом пробуждении; результат — тихое Toast-уведомление, откат — через Undo.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
                    let mut autostart = app.smart_organizer.autostart_enabled;
                    if ui
                        .add_enabled(
                            !busy,
                            egui::Checkbox::new(
                                &mut autostart,
                                RichText::new(
                                    "Запускать с системой (ярлык в Startup, --minimized)",
                                )
                                .size(9.8)
                                .color(TEXT),
                            ),
                        )
                        .changed()
                    {
                        match smart_organizer::set_autostart(autostart) {
                            Ok(()) => {
                                app.smart_organizer.autostart_enabled = autostart;
                                app.smart_organizer.status = Some((
                                    if autostart {
                                        "Автозапуск включён: ярлык .lnk создан в папке Startup."
                                            .to_string()
                                    } else {
                                        "Автозапуск выключен: ярлык .lnk удалён из Startup."
                                            .to_string()
                                    },
                                    false,
                                ));
                            }
                            Err(error) => {
                                app.smart_organizer.status = Some((error, true));
                            }
                        }
                    }
                    ui.label(
                        RichText::new(
                            "Ярлык .lnk создаётся через IShellLinkW в пользовательской папке Startup с аргументом --minimized; реестр не используется.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
                },
            );
        },
        |ui| {
            if cut_button_full(
                ui,
                &format!("ПЕРЕМЕСТИТЬ ПО DRY-RUN ПЛАНУ ({selected})"),
                ACCENT_BRIGHT,
                WHITE,
                true,
                !busy && selected > 0 && confirmed,
            )
            .clicked()
            {
                *start_move_clicked = true;
            }
        },
    );
}

pub(super) fn show_smart_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut add_source = false;
    let mut start_scan_clicked = false;
    let mut start_move_clicked = false;
    let mut start_undo_clicked = false;
    let mut cancel_clicked = false;
    let mut remove_source: Option<usize> = None;

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(16, 14)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("СОРТИРОВКА // УМНАЯ РАСКЛАДКА")
                            .size(18.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("УМНЫЙ СОРТИРОВЩИК ПАПОК  //  DRY-RUN  //  ПРЕДОХРАНИТЕЛИ  //  РАСШИРЕННЫЙ UNDO")
                            .size(9.6)
                            .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("ОТДЕЛЬНЫЙ РАЗДЕЛ · НЕЗАВИСИМЫЕ НАСТРОЙКИ")
                            .size(8.8)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);

            let full = vec2(ui.available_width(), ui.available_height());
            let side_w = 370.0_f32.min((full.x * 0.31).max(310.0));
            let center_w = (full.x - side_w - 14.0).max(300.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                ui.allocate_ui_with_layout(
                    vec2(side_w, full.y),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_size(vec2(side_w, full.y));
                        ui.set_max_size(vec2(side_w, full.y));
                        smart_left_panel(
                            ui,
                            app,
                            &mut add_source,
                            &mut start_scan_clicked,
                            &mut cancel_clicked,
                            &mut start_move_clicked,
                            &mut remove_source,
                        );
                    },
                );
                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    vec2(center_w, full.y),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(center_w);
                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                        // Подвкладки и плашка-описание — внутри рабочей колонки,
                        // справа от левой панели настроек.
                        app.show_workspace_tabs(ui, ctx);
                        show_smart_preview(
                            ui,
                            app,
                            ctx,
                            center_w,
                            &mut start_undo_clicked,
                        );
                    },
                );
            });
        });

    let editing_allowed = !app.smart_organizer.is_busy();
    if add_source && editing_allowed {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Выберите исходную папку для «Умной раскладки»")
            .pick_folder()
        {
            let key = folder.to_string_lossy().to_lowercase();
            if !app
                .smart_organizer
                .sources
                .iter()
                .any(|source| source.to_string_lossy().to_lowercase() == key)
            {
                app.smart_organizer.sources.push(folder);
                app.config_dirty = true;
            }
        }
    }
    if let Some(index) = remove_source.filter(|_| editing_allowed) {
        if index < app.smart_organizer.sources.len() {
            app.smart_organizer.sources.remove(index);
            app.config_dirty = true;
        }
    }
    if start_scan_clicked {
        app.config_dirty = true;
        start_smart_scan(app, ctx);
    }
    if cancel_clicked {
        app.smart_organizer.cancel_scan();
    }
    if start_move_clicked {
        start_smart_move(app, ctx);
    }
    if start_undo_clicked {
        start_undo(app, ctx);
    }
}

/// Интерактивное дерево Dry-Run для «Умного сортировщика»: сводка, красная
/// плашка «Пылесоса» с отдельным подтверждением, галочки категорий/файлов,
/// кнопки выполнения переноса и Undo.
fn show_smart_preview(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    width: f32,
    start_undo_clicked: &mut bool,
) {
    let busy = app.smart_organizer.is_busy();
    let undo_available = app.smart_organizer.undo_available;
    let depth = app.smart_organizer.depth;
    let mut ack = app.smart_organizer.vacuum_ack;

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("DRY-RUN ПРЕДПРОСМОТР: ДЕРЕВО КАТЕГОРИЙ")
                .size(15.0)
                .color(WHITE)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("ПРОСМОТРЕНО: {}", app.smart_organizer.scanned))
                    .size(9.6)
                    .color(MUTED),
            );
        });
    });
    ui.add_space(6.0);

    if depth.is_vacuum() {
        Frame::new()
            .fill(Color32::from_rgb(0xB8, 0x1D, 0x24))
            .stroke(Stroke::new(1.5_f32, Color32::from_rgb(0xE5, 0x09, 0x14)))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width((width - 26.0).max(120.0));
                ui.label(
                    RichText::new(
                        "⚠ ВНИМАНИЕ: Режим „Пылесос“ разрушит текущую вложенную структуру папок (все файлы из подпапок будут собраны в корень). Не используйте его для папок с проектами, играми и установленными программами. Откат доступен через кнопку Undo",
                    )
                    .size(10.2)
                    .color(WHITE)
                    .strong(),
                );
                ui.add_space(4.0);
                ui.add_enabled(
                    !busy,
                    egui::Checkbox::new(
                        &mut ack,
                        RichText::new("Я понимаю, что структура подпапок будет изменена")
                            .size(10.2)
                            .color(WHITE)
                            .strong(),
                    ),
                );
            });
        ui.add_space(8.0);
    }

    let mut move_clicked = false;
    let mut undo_clicked = false;
    let mut trash_clicked = false;
    let mut category_toggles: Vec<(PathBuf, String, bool)> = Vec::new();
    let mut bundle_toggles: Vec<(PathBuf, u32, bool)> = Vec::new();
    let mut item_toggles: Vec<(usize, bool)> = Vec::new();

    if let Some(plan) = app.smart_organizer.plan.as_mut() {
        let (dirs, files, protected) = plan.summary();
        ui.label(
            RichText::new(format!(
                "Будет создано папок: {dirs}; перемещено файлов: {files}; защищено папок проектов/программ: {protected}."
            ))
            .size(11.0)
            .color(WHITE)
            .strong(),
        );
        ui.label(
            RichText::new(format!(
                "Пропущено: свежих файлов — {}; заблокированных — {}; дублей (BLAKE3) — {}; скрытых/системных и недокачек — {}.",
                plan.skipped_cooldown, plan.skipped_locked, plan.skipped_duplicates, plan.skipped_junk
            ))
            .size(9.2)
            .color(MUTED),
        );
        if !plan.errors.is_empty() {
            for error in plan.errors.iter().take(4) {
                ui.label(
                    RichText::new(format!("⚠ {error}"))
                        .size(9.2)
                        .color(Color32::from_rgb(222, 150, 130)),
                );
            }
        }
        ui.add_space(6.0);
        let confirm = !depth.is_vacuum() || ack;
        let duplicate_count = plan
            .items
            .iter()
            .zip(plan.effective_selection())
            .filter(|(item, selected)| *selected && !item.is_dir && item.duplicate_of.is_some())
            .count();
        ui.horizontal(|ui| {
            let move_width = (width * 0.58).max(220.0);
            if cut_button_sized(
                ui,
                &format!("▶ ВЫПОЛНИТЬ ПЕРЕНОС ПО ПЛАНУ ({files})"),
                Some(move_width),
                ACCENT_BRIGHT,
                WHITE,
                true,
                !busy && files > 0 && confirm,
            )
            .clicked()
            {
                move_clicked = true;
            }
            if undo_available
                && cut_button_sized(
                    ui,
                    "↩ ОТМЕНИТЬ ПОСЛЕДНЮЮ СОРТИРОВКУ (UNDO)",
                    Some((width - move_width - 18.0).max(180.0)),
                    Color32::from_rgb(56, 22, 26),
                    WHITE,
                    false,
                    !busy,
                )
                .clicked()
            {
                undo_clicked = true;
            }
        });
        if depth.is_vacuum() && !ack {
            ui.label(
                RichText::new(
                    "Кнопка переноса заблокирована до подтверждения чекбоксом под предупреждением.",
                )
                .size(9.2)
                .color(ACCENT_BRIGHT),
            );
        }
        ui.add_space(6.0);
        if duplicate_count > 0 {
            ui.add_space(6.0);
            if cut_button_sized(
                ui,
                &format!("🗑 УДАЛИТЬ ДУБЛИ-ИСТОЧНИКИ В КОРЗИНУ ({duplicate_count})"),
                Some(width.min(520.0)),
                Color32::from_rgb(30, 24, 28),
                WHITE,
                false,
                !busy,
            )
            .clicked()
            {
                trash_clicked = true;
            }
            ui.label(
                RichText::new(
                    "Идентичные по BLAKE3 файлы в цели не перезаписываются; дубль-источник предлагается убрать в корзину Windows.",
                )
                .size(9.0)
                .color(MUTED),
            );
        }
        ui.add_space(6.0);
        draw_hrule(ui);
        ui.add_space(4.0);

        if plan.items.is_empty() {
            ui.label(
                RichText::new(
                    "План пуст: подходящих файлов нет (или все отфильтрованы предохранителями).",
                )
                .size(10.5)
                .color(MUTED),
            );
        } else {
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_org_smart_plan")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                    let keys = plan.category_keys();
                    for (root, category) in keys {
                        let state = plan.category_selection(&root, &category);
                        let mut checked = state != smart_organizer::CategorySelection::None;
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!busy, egui::Checkbox::new(&mut checked, ""))
                                .changed()
                            {
                                // Из частично отмеченной категории клик включает всё.
                                let target =
                                    state != smart_organizer::CategorySelection::All;
                                category_toggles.push((root.clone(), category.clone(), target));
                            }
                            let count = plan
                                .items
                                .iter()
                                .filter(|item| item.root == root && item.category == category)
                                .count();
                            let root_label = root
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| root.display().to_string());
                            ui.label(
                                RichText::new(format!(
                                    "{category}  ({count})  →  {root_label}\\{category}"
                                ))
                                .size(10.6)
                                .color(if state == smart_organizer::CategorySelection::None {
                                    MUTED
                                } else {
                                    ACCENT_BRIGHT
                                })
                                .strong(),
                            );
                        });
                        for (index, item) in plan.items.iter().enumerate() {
                            if item.root != root || item.category != category {
                                continue;
                            }
                            let mut selected = item.selected;
                            ui.horizontal(|ui| {
                                ui.add_space(22.0);
                                if ui
                                    .add_enabled(!busy, egui::Checkbox::new(&mut selected, ""))
                                    .changed()
                                {
                                    if let Some(bundle) = item.bundle {
                                        bundle_toggles.push((
                                            item.root.clone(),
                                            bundle,
                                            selected,
                                        ));
                                    } else {
                                        item_toggles.push((index, selected));
                                    }
                                }
                                let name = item
                                    .source
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| item.source.display().to_string());
                                ui.label(
                                    RichText::new(if item.is_dir {
                                        format!("📁 {name}")
                                    } else {
                                        name
                                    })
                                    .size(9.8)
                                    .color(if item.duplicate_of.is_some() {
                                        MUTED
                                    } else {
                                        TEXT
                                    }),
                                );
                                if item.bundle.is_some() {
                                    ui.label(
                                        RichText::new("СВЯЗКА")
                                            .size(8.4)
                                            .color(ACCENT_BRIGHT),
                                    );
                                }
                                if let Some(existing) = &item.duplicate_of {
                                    let existing_name = existing
                                        .file_name()
                                        .map(|name| name.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    ui.label(
                                        RichText::new(format!(
                                            "ДУБЛИКАТ BLAKE3 — предлагается в корзину ({existing_name})"
                                        ))
                                        .size(8.4)
                                        .color(Color32::from_rgb(222, 150, 130)),
                                    );
                                }
                                if let Some(parent) = item.destination.parent() {
                                    let destination = parent
                                        .strip_prefix(&root)
                                        .unwrap_or(parent)
                                        .display()
                                        .to_string();
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(destination)
                                                .size(8.6)
                                                .color(MUTED),
                                        );
                                    });
                                }
                            });
                        }
                        ui.add_space(5.0);
                    }
                });
        }
    } else {
        ui.label(
            RichText::new(
                "Dry-Run план ещё не построен. Нажмите «СОБРАТЬ DRY-RUN ПЛАН» слева — до этого на диске ничего не изменится.",
            )
            .size(11.0)
            .color(MUTED),
        );
        if undo_available {
            ui.add_space(8.0);
            if cut_button_sized(
                ui,
                "↩ ОТМЕНИТЬ ПОСЛЕДНЮЮ СОРТИРОВКУ (UNDO)",
                Some(width.min(460.0)),
                Color32::from_rgb(56, 22, 26),
                WHITE,
                false,
                !busy,
            )
            .clicked()
            {
                undo_clicked = true;
            }
        }
    }

    app.smart_organizer.vacuum_ack = ack;
    if let Some(plan) = app.smart_organizer.plan.as_mut() {
        for (root, category, selected) in category_toggles {
            plan.set_category_selected(&root, &category, selected);
        }
        for (root, bundle, selected) in bundle_toggles {
            plan.set_bundle_selected(&root, bundle, selected);
        }
        for (index, selected) in item_toggles {
            if let Some(item) = plan.items.get_mut(index) {
                item.selected = selected;
            }
        }
    }
    if move_clicked {
        start_smart_move(app, ctx);
    }
    if trash_clicked {
        start_smart_duplicates_trash(app, ctx);
    }
    if undo_clicked {
        *start_undo_clicked = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> VideoDupesApp {
        super::super::demo_app()
    }

    #[test]
    fn smart_dry_run_background_full_cycle_finishes_with_plan() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("organizer_test_tmp")
            .join(format!(
                "vd_smart_bg_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("in");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("photo.jpg"), b"jpeg-bytes").unwrap();
        std::fs::write(source.join("note.txt"), b"text-bytes").unwrap();

        app.smart_organizer.sources = vec![source];
        app.smart_organizer.mode = SmartMode::SemanticCategories;
        app.smart_organizer.depth = ScanDepth::TopLevel;
        app.smart_organizer.min_files_threshold = 1;
        app.smart_organizer.cooldown_minutes = 0;
        start_smart_scan(&mut app, &ctx);
        assert!(app.smart_organizer.scanning);
        assert!(app.smart_organizer.scan_rx.is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.smart_organizer.scanning && std::time::Instant::now() < deadline {
            app.receive_messages(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !app.smart_organizer.scanning,
            "фоновый Dry-Run не завершился за 10 секунд"
        );
        let plan = app
            .smart_organizer
            .plan
            .as_ref()
            .expect("завершённый Dry-Run должен сохранить план");
        assert_eq!(plan.items.len(), 2, "{:?}", plan.items);
        assert_eq!(plan.scanned, 2);
        assert!(app.smart_organizer.scan_rx.is_none());
        assert!(app.smart_organizer.scan_progress.is_none());
        let (_, is_error) = app.smart_organizer.status.clone().expect("статус построен");
        assert!(!is_error, "успешный Dry-Run не должен показывать ошибку");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_dry_run_disconnected_channel_resets_spinner() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        let (tx, rx) = std::sync::mpsc::channel::<(u64, SmartPlan)>();
        drop(tx);
        app.smart_organizer.scan_id = 7;
        app.smart_organizer.scanning = true;
        app.smart_organizer.scan_rx = Some(rx);
        app.smart_organizer.scan_progress = Some(Arc::new(AtomicU64::new(42)));
        app.smart_organizer.scan_cancel = Some(Arc::new(AtomicBool::new(false)));
        app.smart_organizer.status = Some(("Построение Dry-Run плана…".to_string(), false));

        app.receive_messages(&ctx);

        assert!(!app.smart_organizer.scanning, "ожидание должно сброситься");
        assert!(app.smart_organizer.scan_rx.is_none());
        assert!(app.smart_organizer.scan_progress.is_none());
        assert!(app.smart_organizer.scan_cancel.is_none());
        assert!(app.smart_organizer.plan.is_none());
        let (text, is_error) = app.smart_organizer.status.clone().unwrap();
        assert!(is_error);
        assert!(text.contains("неожиданно завершилась"), "{text}");
        assert!(
            app.status
                .as_ref()
                .is_some_and(|status| status.error && status.text.contains("прервано")),
            "глобальный статус должен объяснить причину"
        );
        // Следующий кадр не должен повторно запускать спиннер или менять текст.
        app.receive_messages(&ctx);
        assert!(!app.smart_organizer.scanning);
        assert_eq!(app.smart_organizer.status.as_ref().unwrap().0, text);
    }
}
