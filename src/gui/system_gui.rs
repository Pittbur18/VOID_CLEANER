//! Вкладка «СИСТЕМА»: безопасная очистка перечисленных кэшей и временных
//! файлов системного диска, защита данных браузеров, кинематографичная
//! анимация итогов и аналитическая панель результатов.

use super::*;
use crate::system::{
    self, AgeFilter, CleanOptions, CleanReport, DevBuildCandidate, SystemCategory, SystemLocations,
    SystemScan, SystemScanOptions,
};
use std::collections::HashSet;
use std::time::SystemTime;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;

/// Снимок результатов одной очистки: отчёт, состояние тома до/после и время
/// старта анимации итогов.
#[derive(Clone, Copy)]
pub(super) struct CleanOutcome {
    pub report: CleanReport,
    free_before: u64,
    total_before: u64,
    free_after: u64,
    total_after: u64,
    started: f64,
    seed: u32,
}

pub(super) struct SystemTabState {
    pub locations: SystemLocations,
    /// Открыта ли пятая подвкладка «ПРИЗРАКИ APPDATA» вместо «ОЧИСТКА МУСОРА».
    pub(super) appdata_active: bool,
    pub(super) scan: Option<SystemScan>,
    pub selected: [bool; SystemCategory::COUNT],
    pub(super) expanded: [bool; SystemCategory::COUNT],
    /// Поштучно отмеченные пользователем каталоги сборки. Всегда пусто
    /// после нового сканирования: кандидаты по умолчанию не отмечены.
    pub(super) dev_choices: HashSet<PathBuf>,
    /// Временно снятые пользователем элементы категорий (файлы/папки).
    /// Очищается при новом анализе; постоянные исключения хранятся в конфиге.
    pub(super) unchecked_items: HashSet<PathBuf>,
    /// Пользовательские исключения, синхронизированные с конфигом.
    pub(super) persistent_exclusions: Vec<PathBuf>,
    /// Фильтр возраста файлов для волатильных кэшей и TEMP.
    pub(super) age_filter: AgeFilter,
    /// Создать точку восстановления перед очисткой (только администратор).
    pub(super) create_restore_point: bool,
    /// Настройки из конфига уже перенесены в состояние вкладки.
    config_loaded: bool,
    pub scanning: bool,
    pub cleaning: bool,
    pub confirm_open: bool,
    /// Автоматический первый анализ уже запускался (после отмены не повторяем).
    pub(super) auto_scan_started: bool,
    /// Флаг отмены текущего анализа или очистки.
    pub(super) cancel: Option<Arc<AtomicBool>>,
    pub(super) last_report: Option<CleanReport>,
    status: Option<(String, bool)>,
    /// «Не трогать данные браузеров»: по умолчанию включено.
    pub protect_browsers: bool,
    clean_disk_before: Option<(u64, u64)>,
    pub(super) outcome: Option<CleanOutcome>,
    pub(super) show_dashboard: bool,
    pub(super) charts: charts::ChartsState,
    /// Результат безопасного сканирования «ПРИЗРАКОВ APPDATA».
    pub(super) appdata_scan: Option<system::AppDataScan>,
    /// Отмеченные пользователем папки. Всегда пусто после нового сканирования:
    /// по умолчанию ни одна папка не выбрана.
    pub(super) appdata_selected: HashSet<PathBuf>,
    /// Папка, подробности которой показаны в правом Инспекторе.
    pub(super) appdata_inspected: Option<PathBuf>,
    pub(super) appdata_scanning: bool,
    pub(super) appdata_moving: bool,
    pub(super) appdata_undoing: bool,
    pub(super) appdata_cancel: Option<Arc<AtomicBool>>,
    pub(super) appdata_scope_local: bool,
    pub(super) appdata_scope_roaming: bool,
    pub(super) appdata_min_age_days: u64,
    /// Прогресс фонового сканирования: (обработано, всего кандидатов).
    pub(super) appdata_progress: (usize, usize),
    pub(super) appdata_status: Option<(String, bool)>,
    pub(super) appdata_undo_available: bool,
    pub(super) appdata_charts: charts::ChartsState,
}

impl SystemTabState {
    pub fn new() -> Self {
        let mut selected = [false; SystemCategory::COUNT];
        for category in SystemCategory::ALL {
            selected[category.index()] = category.default_selected();
        }
        // Корзину нельзя очищать случайно: после отправки дублей в корзину
        // пользователь должен явно подтвердить её безвозвратную очистку.
        selected[SystemCategory::RecycleBin.index()] = false;
        let locations = SystemLocations::detect();
        let appdata_undo_available = system::appdata_quarantine_available(&locations);
        Self {
            locations,
            appdata_active: false,
            scan: None,
            selected,
            expanded: [false; SystemCategory::COUNT],
            dev_choices: HashSet::new(),
            unchecked_items: HashSet::new(),
            persistent_exclusions: Vec::new(),
            age_filter: AgeFilter::All,
            create_restore_point: false,
            config_loaded: false,
            scanning: false,
            cleaning: false,
            confirm_open: false,
            auto_scan_started: false,
            cancel: None,
            last_report: None,
            status: None,
            protect_browsers: true,
            clean_disk_before: None,
            outcome: None,
            show_dashboard: false,
            charts: charts::ChartsState::default(),
            appdata_scan: None,
            appdata_selected: HashSet::new(),
            appdata_inspected: None,
            appdata_scanning: false,
            appdata_moving: false,
            appdata_undoing: false,
            appdata_cancel: None,
            appdata_scope_local: true,
            appdata_scope_roaming: true,
            appdata_min_age_days: system::APPDATA_DEFAULT_MIN_AGE_DAYS,
            appdata_progress: (0, 0),
            appdata_status: None,
            appdata_undo_available,
            appdata_charts: charts::ChartsState::default(),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.scanning
            || self.cleaning
            || self.appdata_scanning
            || self.appdata_moving
            || self.appdata_undoing
    }

    pub(super) fn is_cancelling(&self) -> bool {
        cancel_flag_set(&self.cancel)
            || (self.is_appdata_busy() && cancel_flag_set(&self.appdata_cancel))
    }

    pub(super) fn is_appdata_busy(&self) -> bool {
        self.appdata_scanning || self.appdata_moving || self.appdata_undoing
    }

    pub(super) fn cancel_work(&mut self) {
        if !self.is_busy() {
            return;
        }
        let flag = if self.is_appdata_busy() {
            self.appdata_cancel.as_ref()
        } else {
            self.cancel.as_ref()
        };
        if let Some(flag) = flag {
            flag.store(true, Ordering::Relaxed);
        }
        self.status = Some((
            if self.cleaning {
                "Остановка очистки…".to_string()
            } else if self.appdata_moving {
                "Остановка переноса в карантин…".to_string()
            } else if self.appdata_undoing {
                "Остановка восстановления…".to_string()
            } else {
                "Остановка анализа…".to_string()
            },
            false,
        ));
    }

    fn selected_build_bytes(&self, scan: &SystemScan) -> u64 {
        if !self.selected[SystemCategory::DevCaches.index()] {
            return 0;
        }
        scan.dev_build_candidates
            .iter()
            .filter(|candidate| self.dev_choices.contains(&candidate.path))
            .map(|candidate| candidate.bytes)
            .fold(0_u64, u64::saturating_add)
    }

    fn selected_build_files(&self, scan: &SystemScan) -> u64 {
        if !self.selected[SystemCategory::DevCaches.index()] {
            return 0;
        }
        scan.dev_build_candidates
            .iter()
            .filter(|candidate| self.dev_choices.contains(&candidate.path))
            .map(|candidate| candidate.files)
            .fold(0_u64, u64::saturating_add)
    }

    /// Элемент снят вручную или навсегда исключён пользователем.
    fn item_blocked(&self, path: &std::path::Path) -> bool {
        self.unchecked_items.contains(path)
            || system::is_excluded_path(&self.persistent_exclusions, path)
    }

    /// Байты категории с учётом снятых/исключённых крупнейших элементов.
    fn category_selected_bytes(&self, scan: &SystemScan, category: SystemCategory) -> u64 {
        if !self.selected[category.index()] {
            return 0;
        }
        let entry = scan.category(category);
        let blocked = entry
            .top_files
            .iter()
            .filter(|item| self.item_blocked(&item.path))
            .map(|item| item.bytes)
            .fold(0_u64, u64::saturating_add);
        entry.bytes.saturating_sub(blocked)
    }

    /// Число файлов категории с учётом снятых/исключённых элементов.
    fn category_selected_files(&self, scan: &SystemScan, category: SystemCategory) -> u64 {
        if !self.selected[category.index()] {
            return 0;
        }
        let entry = scan.category(category);
        let blocked = entry
            .top_files
            .iter()
            .filter(|item| self.item_blocked(&item.path))
            .count() as u64;
        entry.files.saturating_sub(blocked)
    }

    /// Итог по выбранным категориям без поштучно снятых элементов.
    fn selected_scan_bytes(&self, scan: &SystemScan) -> u64 {
        SystemCategory::ALL
            .iter()
            .map(|category| self.category_selected_bytes(scan, *category))
            .fold(0_u64, u64::saturating_add)
    }

    fn selected_scan_files(&self, scan: &SystemScan) -> u64 {
        SystemCategory::ALL
            .iter()
            .map(|category| self.category_selected_files(scan, *category))
            .fold(0_u64, u64::saturating_add)
    }
}

/// Переносит сохранённые фильтр возраста и исключения в состояние вкладки
/// один раз — при первом открытии раздела.
fn sync_system_config(app: &mut VideoDupesApp) {
    if app.system.config_loaded {
        return;
    }
    app.system.age_filter = AgeFilter::from_days(app.config.system_cleanup.min_age_days);
    app.system.persistent_exclusions = app.config.system_cleanup.exclusions.clone();
    app.system.config_loaded = true;
}

/// Сохраняет возрастной фильтр и исключения в `config.json`.
fn persist_system_cleanup(app: &mut VideoDupesApp) {
    app.config.system_cleanup.min_age_days = app.system.age_filter.days() as u8;
    app.config.system_cleanup.exclusions = app.system.persistent_exclusions.clone();
    if let Err(error) = crate::config::save(&app.config) {
        app.system.status = Some((
            format!("Не удалось сохранить настройки очистки: {error}"),
            true,
        ));
    }
}

#[derive(Default)]
struct SystemUiActions {
    start_scan: bool,
    include_orphan_preview: bool,
    open_confirm: bool,
    close_confirm: bool,
    refresh_locations: bool,
    toggle_protection: bool,
    skip_animation: bool,
    back_to_list: bool,
    relaunch_admin: bool,
    cancel_task: bool,
    launch_disk_cleanup: bool,
}

#[derive(Default)]
struct AppDataUiActions {
    start_scan: bool,
    start_quarantine: bool,
    start_undo: bool,
    cancel_task: bool,
    refresh_locations: bool,
    open_selected: Option<PathBuf>,
}

pub(super) fn handle_scan_finished(app: &mut VideoDupesApp, scan: SystemScan) -> bool {
    let cancelled = app
        .system
        .cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    app.system.scanning = false;
    if cancelled {
        app.system.status = Some(("Анализ системы отменён.".to_string(), false));
    } else {
        app.system.scan = Some(scan);
        app.system.dev_choices.clear();
        app.system.unchecked_items.clear();
        app.play_sound(SoundEvent::ScanComplete);
    }
    !cancelled
}

pub(super) fn handle_clean_finished(
    app: &mut VideoDupesApp,
    report: CleanReport,
    ctx: &egui::Context,
) {
    let cancelled = app
        .system
        .cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    app.system.cleaning = false;
    app.system.confirm_open = false;
    if cancelled {
        app.system.status = Some((
            "Очистка отменена. Уже удалённые файлы остались в отчёте.".to_string(),
            false,
        ));
        app.set_status("Очистка отменена.", false);
        ctx.request_repaint();
        return;
    }
    if report.restore_point_failed {
        let text = "Точка восстановления не создана (нужны права администратора и включённая защита системы). Очистка отменена, файлы не тронуты.".to_string();
        app.system.last_report = Some(report);
        app.system.status = Some((text.clone(), true));
        app.set_status(text, true);
        app.play_sound(SoundEvent::Warning);
        start_system_scan(app, ctx, false, false);
        return;
    }
    let freed_bytes = report.freed_bytes;
    let freed_files = report.freed_files;
    app.system.last_report = Some(report);
    let now = ctx.input(|input| input.time);
    let after = system::disk_space(&app.system.locations.system_drive);
    let before = app.system.clean_disk_before.take().unwrap_or(after);
    let total_before = if before.1 > 0 { before.1 } else { after.1 };
    let total_after = if after.1 > 0 { after.1 } else { total_before };
    let free_before = before.0.min(total_before.max(before.0));
    let free_after = if after.1 > 0 {
        after.0
    } else {
        before.0.saturating_add(report.freed_bytes)
    };
    app.system.outcome = Some(CleanOutcome {
        report,
        free_before,
        total_before,
        free_after,
        total_after,
        started: now,
        seed: fx::next_cut_seed(),
    });
    app.system.show_dashboard = app.config.animations != AnimationMode::Full;

    let trash_note = if report.trashed_bytes > 0 {
        format!(
            " В корзину Windows перемещено {} — место освободится после её очистки.",
            format_size(report.trashed_bytes)
        )
    } else {
        String::new()
    };
    let restore_note = if report.restore_point_created {
        " Точка восстановления создана."
    } else {
        ""
    };
    let text = format!(
        "Очистка завершена: убрано с исходного места {} (файлов: {}); пропущено занятых системой: {}; защищено фильтром браузеров: {}; прочих ошибок: {}.{trash_note}{restore_note}",
        format_size(report.freed_bytes),
        report.freed_files,
        report.skipped_locked,
        report.skipped_protected,
        report.skipped_other
    );
    let warning = report.skipped_locked > 0 || report.skipped_other > 0;
    app.system.status = Some((text.clone(), warning));
    app.set_status(text, warning);
    app.play_sound(
        if warning || (report.freed_files == 0 && report.trashed_bytes == 0) {
            SoundEvent::Warning
        } else {
            SoundEvent::ActionSuccess
        },
    );
    app.queue_scan_toast(
        ctx,
        AppTab::System,
        "ОЧИСТКА СИСТЕМЫ ЗАВЕРШЕНА",
        format!(
            "Освобождено: {} · файлов: {}",
            format_size(freed_bytes),
            freed_files
        ),
    );
    // После очистки честно пересчитываем оставшееся в фоне (без разреза).
    start_system_scan(app, ctx, false, false);
}

pub(super) fn start_system_scan(
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    animate: bool,
    include_orphan_preview: bool,
) {
    if app.system.is_busy() {
        return;
    }
    let now = ctx.input(|input| input.time);
    if animate && app.config.animations == AnimationMode::Full {
        app.system_cut_started = Some(now);
        app.system_cut_seed = fx::next_cut_seed();
    }
    app.system.scanning = true;
    app.system.status = None;
    let cancel = Arc::new(AtomicBool::new(false));
    app.system.cancel = Some(cancel.clone());
    // Новый анализ всегда убирает панель итогов прошлой очистки.
    // Фоновый пересчёт после очистки (animate == false) обязан сохранить
    // outcome: именно по нему рисуются «Матрица» и графики итогов.
    if animate {
        app.system.last_report = None;
        app.system.outcome = None;
        app.system.show_dashboard = false;
    }
    let locations = app.system.locations.clone();
    let options = SystemScanOptions {
        age_filter: app.system.age_filter,
        exclusions: app.system.persistent_exclusions.clone(),
        detect_windows_old: true,
        include_orphan_preview,
    };
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let scan = system::scan_system_with_options(&locations, cancel, &options);
        let _ = tx.send(UiMessage::SystemScanFinished(Box::new(scan)));
        ctx.request_repaint();
    });
}

fn start_system_clean(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.system.is_busy() {
        return;
    }
    let selected = app.system.selected;
    if !selected.iter().any(|value| *value) {
        app.system.status = Some((
            "Выберите хотя бы одну категорию для очистки.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let now = ctx.input(|input| input.time);
    if app.config.animations == AnimationMode::Full {
        app.system_cut_started = Some(now);
        app.system_cut_seed = fx::next_cut_seed();
    }
    app.system.clean_disk_before = Some(
        app.system
            .scan
            .as_ref()
            .filter(|scan| scan.total_bytes > 0)
            .map_or_else(
                || system::disk_space(&app.system.locations.system_drive),
                |scan| (scan.free_bytes, scan.total_bytes),
            ),
    );
    app.system.outcome = None;
    app.system.show_dashboard = false;
    app.system.cleaning = true;
    app.system.confirm_open = false;
    app.system.status = Some((
        "Очистка выбранных категорий… Заблокированные системой файлы пропускаются.".to_string(),
        false,
    ));
    app.system.scanning = false;
    let cancel = Arc::new(AtomicBool::new(false));
    app.system.cancel = Some(cancel.clone());
    let locations = app.system.locations.clone();
    let build_dirs: Vec<PathBuf> = if selected.get(SystemCategory::DevCaches.index()) == Some(&true)
    {
        app.system
            .scan
            .as_ref()
            .map(|scan| {
                scan.dev_build_candidates
                    .iter()
                    .filter(|candidate| app.system.dev_choices.contains(&candidate.path))
                    .map(|candidate| candidate.path.clone())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let options = CleanOptions {
        age_filter: app.system.age_filter,
        exclusions: app.system.persistent_exclusions.clone(),
        excluded_items: app.system.unchecked_items.iter().cloned().collect(),
        build_dirs,
        create_restore_point: app.system.create_restore_point && system::is_elevated(),
    };
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = system::clean_selected_with_options(&locations, &selected, &options, cancel);
        let _ = tx.send(UiMessage::SystemCleanFinished(Box::new(report)));
        ctx.request_repaint();
    });
}

pub(super) fn handle_appdata_scan_finished(
    app: &mut VideoDupesApp,
    scan: system::AppDataScan,
) -> bool {
    app.system.appdata_scanning = false;
    let _ = app.system.appdata_cancel.take();
    app.system.appdata_undo_available = system::appdata_quarantine_available(&app.system.locations);
    if scan.cancelled {
        app.system.appdata_status = Some(("Сканирование APPDATA отменено.".to_string(), false));
        return false;
    }
    let found = scan.folders.len();
    let skipped = scan
        .skipped_protected
        .saturating_add(scan.skipped_installed);
    let errors = scan.errors;
    let bytes = scan.total_bytes();
    app.system.appdata_scan = Some(scan);
    app.system.appdata_selected.clear();
    app.system.appdata_inspected = None;
    app.system.appdata_status = Some((
        format!(
            "Найдено папок: {found} · {}. Защищено белым списком и установленными программами: {skipped}; ошибок чтения: {errors}.",
            format_size(bytes)
        ),
        errors > 0,
    ));
    app.play_sound(SoundEvent::ScanComplete);
    true
}

pub(super) fn handle_appdata_quarantine_finished(
    app: &mut VideoDupesApp,
    report: system::AppDataQuarantineReport,
    ctx: &egui::Context,
) {
    app.system.appdata_moving = false;
    let _ = app.system.appdata_cancel.take();
    app.system.appdata_undo_available = system::appdata_quarantine_available(&app.system.locations);
    for path in &report.moved_paths {
        app.system.appdata_selected.remove(path);
        if app.system.appdata_inspected.as_ref() == Some(path) {
            app.system.appdata_inspected = None;
        }
    }
    if let Some(scan) = app.system.appdata_scan.as_mut() {
        scan.folders
            .retain(|folder| !report.moved_paths.contains(&folder.path));
    }
    let mut message = format!(
        "В карантин перенесено папок: {} ({}); пропущено: {}.",
        report.moved,
        format_size(report.bytes),
        report.skipped
    );
    if report.cancelled {
        message.push_str(" Операция была остановлена.");
    }
    if let Some(first_error) = report.errors.first() {
        message.push_str(&format!(" Первая причина пропуска: {first_error}"));
    }
    let warning = report.skipped > 0 || !report.errors.is_empty();
    app.system.appdata_status = Some((message.clone(), warning));
    app.set_status(message, warning);
    app.play_sound(if warning {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    ctx.request_repaint();
}

pub(super) fn handle_appdata_undo_finished(
    app: &mut VideoDupesApp,
    report: system::AppDataUndoReport,
    ctx: &egui::Context,
) {
    app.system.appdata_undoing = false;
    let _ = app.system.appdata_cancel.take();
    app.system.appdata_undo_available = system::appdata_quarantine_available(&app.system.locations);
    if report.restored > 0 {
        app.system.appdata_scan = None;
        app.system.appdata_selected.clear();
        app.system.appdata_inspected = None;
    }
    let mut message = format!(
        "Восстановлено папок: {} ({}); пропущено: {}; осталось в карантине: {}.",
        report.restored,
        format_size(report.restored_bytes),
        report.skipped,
        report.remaining
    );
    if let Some(first_error) = report.errors.first() {
        message.push_str(&format!(" Первая причина пропуска: {first_error}"));
    }
    let warning = report.skipped > 0 || !report.errors.is_empty();
    app.system.appdata_status = Some((message.clone(), warning));
    app.set_status(message, warning);
    app.play_sound(if warning {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    ctx.request_repaint();
}

fn start_appdata_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.system.is_busy() {
        return;
    }
    if !app.system.appdata_scope_local && !app.system.appdata_scope_roaming {
        app.system.appdata_status = Some((
            "Выберите хотя бы одну область: %LOCALAPPDATA% или %APPDATA%.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    app.system.appdata_scanning = true;
    app.system.appdata_scan = None;
    app.system.appdata_selected.clear();
    app.system.appdata_inspected = None;
    app.system.appdata_progress = (0, 0);
    app.system.appdata_status = Some((
        "Фоновое сканирование AppData: сверка с установленными программами…".to_string(),
        false,
    ));
    let cancel = Arc::new(AtomicBool::new(false));
    app.system.appdata_cancel = Some(cancel.clone());
    let locations = app.system.locations.clone();
    let options = system::AppDataScanOptions {
        include_local: app.system.appdata_scope_local,
        include_roaming: app.system.appdata_scope_roaming,
        min_age_days: app.system.appdata_min_age_days,
    };
    let tx = app.tx.clone();
    let progress_tx = tx.clone();
    let ctx = ctx.clone();
    let progress_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut progress = |done: usize, total: usize| {
            let _ = progress_tx.send(UiMessage::AppDataScanProgress { done, total });
            progress_ctx.request_repaint();
        };
        let scan = system::scan_appdata_orphans(&locations, &options, cancel, &mut progress);
        let _ = tx.send(UiMessage::AppDataScanFinished(Box::new(scan)));
        ctx.request_repaint();
    });
}

fn start_appdata_quarantine(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.system.is_busy() {
        return;
    }
    let requests: Vec<system::AppDataQuarantineRequest> = app
        .system
        .appdata_scan
        .as_ref()
        .map(|scan| {
            scan.folders
                .iter()
                .filter(|folder| app.system.appdata_selected.contains(&folder.path))
                .map(system::AppDataQuarantineRequest::from)
                .collect()
        })
        .unwrap_or_default();
    if requests.is_empty() {
        app.system.appdata_status = Some((
            "Отметьте хотя бы одну папку для переноса в карантин.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    app.system.appdata_moving = true;
    app.system.appdata_status = Some((
        "Перенос отмеченных папок в _VOID_APPDATA_QUARANTINE…".to_string(),
        false,
    ));
    let cancel = Arc::new(AtomicBool::new(false));
    app.system.appdata_cancel = Some(cancel.clone());
    let locations = app.system.locations.clone();
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = system::quarantine_appdata_folders(&locations, &requests, cancel);
        let _ = tx.send(UiMessage::AppDataQuarantineFinished(Box::new(report)));
        ctx.request_repaint();
    });
}

fn start_appdata_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.system.is_busy() {
        return;
    }
    app.system.appdata_undoing = true;
    app.system.appdata_status = Some((
        "Восстановление последнего карантина на исходные места…".to_string(),
        false,
    ));
    let locations = app.system.locations.clone();
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = system::undo_last_appdata_quarantine(&locations);
        let _ = tx.send(UiMessage::AppDataUndoFinished(Box::new(report)));
        ctx.request_repaint();
    });
}

// ---------------------------------------------------------------------------
// «ПРИЗРАКИ APPDATA»: сканирование, карантин и 1-click Undo
// ---------------------------------------------------------------------------

pub(super) fn show_appdata_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut actions = AppDataUiActions::default();
    let now = ctx.input(|input| input.time);

    egui::SidePanel::left("vd_appdata_settings")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            show_appdata_sidebar(ui, app, &mut actions);
        });

    egui::SidePanel::right("vd_appdata_inspector")
        .exact_width(RIGHT_INSPECTOR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 10,
            right: 14,
            top: 12,
            bottom: 12,
        }))
        .show(ctx, |ui| {
            show_appdata_inspector(ui, app, &mut actions);
        });

    egui::TopBottomPanel::bottom("vd_appdata_actions")
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .inner_margin(Margin::symmetric(18, 8)),
        )
        .show(ctx, |ui| {
            show_appdata_action_bar(ui, app, &mut actions);
        });

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 16,
                }),
        )
        .show(ctx, |ui| {
            render_center_subtab_bar(app, ui, ctx);
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("ПРИЗРАКИ APPDATA")
                            .size(18.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("ОСИРОТЕВШИЕ ДАННЫЕ ПРИЛОЖЕНИЙ  //  КАРАНТИН БЕЗ УДАЛЕНИЯ  //  ОТКАТ В ОДИН КЛИК")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if outline_button(ui, "ОБНОВИТЬ ПУТИ").clicked() {
                        actions.refresh_locations = true;
                    }
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            show_appdata_charts(ui, app, now);

            if app.system.appdata_scanning
                || app.system.appdata_moving
                || app.system.appdata_undoing
            {
                show_appdata_progress(ui, app, &mut actions);
                ui.add_space(10.0);
            }
            let scanning = app.system.appdata_scanning;
            if let Some(scan) = app.system.appdata_scan.clone() {
                show_appdata_list(ui, app, &scan);
            } else if !scanning && !app.system.appdata_moving && !app.system.appdata_undoing {
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(16, 16))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("СКАНИРОВАНИЕ APPDATA ЕЩЁ НЕ ВЫПОЛНЯЛОСЬ")
                                .size(13.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(
                                "В левой панели выберите области, минимальную неактивность и нажмите «СКАНИРОВАТЬ APPDATA». Приложение сверит папки с установленными программами и покажет только давно неактивные кандидаты. По умолчанию ни одна папка не отмечена.",
                            )
                            .size(12.0)
                            .color(MUTED),
                        );
                    });
            }
        });

    if actions.refresh_locations {
        let mut refreshed = SystemLocations::detect();
        refreshed.dev_roots = std::mem::take(&mut app.system.locations.dev_roots);
        app.system.locations = refreshed;
        app.system.appdata_scan = None;
        app.system.appdata_selected.clear();
        app.system.appdata_inspected = None;
        app.system.appdata_undo_available =
            system::appdata_quarantine_available(&app.system.locations);
        app.system.appdata_status = Some((
            "Пути %LOCALAPPDATA% / %APPDATA% перечитаны из окружения.".to_string(),
            false,
        ));
    }
    if actions.cancel_task {
        app.system.cancel_work();
        if app.system.appdata_scanning {
            app.system.appdata_status = Some(("Остановка сканирования…".to_string(), false));
        } else if app.system.appdata_moving {
            app.system.appdata_status = Some(("Остановка переноса…".to_string(), false));
        }
    }
    if actions.start_scan {
        start_appdata_scan(app, ctx);
    }
    if actions.start_quarantine {
        start_appdata_quarantine(app, ctx);
    }
    if actions.start_undo {
        start_appdata_undo(app, ctx);
    }
    if let Some(path) = actions.open_selected.take() {
        if let Err(error) = system::reveal_in_explorer(&path) {
            app.system.appdata_status = Some((error, true));
        }
    }
}

fn appdata_config_heading(ui: &mut Ui, title: &str) {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(vec2(3.0, 18.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        ui.add_space(6.0);
        ui.label(RichText::new(title).size(13.5).color(WHITE).strong());
    });
}

fn show_appdata_sidebar(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut AppDataUiActions) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_appdata_sidebar_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            restore_content_visuals(ui);
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let busy = app.system.is_busy();
            let mut changed = false;

            appdata_config_heading(ui, "КОНФИГУРАЦИЯ");
            ui.add_space(8.0);
            config_card(ui, "ОБЛАСТЬ СКАНИРОВАНИЯ", |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                ui.add_enabled_ui(!busy, |ui| {
                    if tactical_checkbox(
                        ui,
                        &mut app.system.appdata_scope_local,
                        "%LOCALAPPDATA%",
                    )
                    .changed()
                    {
                        changed = true;
                    }
                    if tactical_checkbox(ui, &mut app.system.appdata_scope_roaming, "%APPDATA%")
                        .changed()
                    {
                        changed = true;
                    }
                });
                ui.label(
                    RichText::new("Локальные и роуминг-данные приложений и игр.")
                        .size(11.0)
                        .color(MUTED),
                );
            });
            ui.add_space(8.0);
            config_card(ui, "МИНИМАЛЬНАЯ НЕАКТИВНОСТЬ", |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                ui.horizontal(|ui| {
                    for (days, label) in [(14_u64, "14 дн."), (30, "30 дн."), (90, "90 дн.")] {
                        if preset_chip(ui, label, app.system.appdata_min_age_days == days).clicked()
                            && !busy
                            && app.system.appdata_min_age_days != days
                        {
                            app.system.appdata_min_age_days = days;
                            changed = true;
                        }
                    }
                });
                ui.label(
                    RichText::new("Папки моложе порога не попадают в список.")
                        .size(11.0)
                        .color(MUTED),
                );
            });
            if changed {
                app.system.appdata_scan = None;
                app.system.appdata_selected.clear();
                app.system.appdata_inspected = None;
                app.system.appdata_status = Some((
                    "Параметры сканирования изменены. Запустите сканирование заново."
                        .to_string(),
                    false,
                ));
            }
            ui.add_space(8.0);
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("СТРОГИЙ БЕЛЫЙ СПИСОК")
                            .size(10.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("Никогда не попадают: Microsoft, Windows, Packages, Temp, ConnectedDevicesPlatform, D3DSCache, Publishers, NVIDIA, AMD, Intel; браузеры, мессенджеры и лаунчеры (Google, Mozilla, Yandex, Brave, Opera, Telegram, Discord, Steam, Epic Games, GOG, Battle.net), а также папки, совпадающие с установленными программами из Program Files и реестра Uninstall.")
                            .size(11.0)
                            .color(Color32::from_rgb(214, 170, 140)),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("Ничего не удаляется безвозвратно: только перенос в _VOID_APPDATA_QUARANTINE с откатом.")
                            .size(11.0)
                            .color(MUTED),
                    );
                });
            ui.add_space(10.0);

            let can_scan = !busy
                && (app.system.appdata_scope_local || app.system.appdata_scope_roaming);
            if cut_button_full(
                ui,
                "СКАНИРОВАТЬ APPDATA",
                Color32::from_rgb(168, 24, 32),
                WHITE,
                true,
                can_scan,
            )
            .clicked()
            {
                actions.start_scan = true;
            }
            ui.add_space(7.0);
            if app.system.appdata_scanning {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("ИДЁТ ФОНОВОЕ СКАНИРОВАНИЕ…")
                            .size(11.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                });
            } else if app.system.appdata_moving {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("ИДЁТ ПЕРЕНОС В КАРАНТИН…")
                            .size(11.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                });
            } else if app.system.appdata_undoing {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("ИДЁТ ВОССТАНОВЛЕНИЕ…")
                            .size(11.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                });
            }
            if let Some((text, error)) = app.system.appdata_status.as_ref() {
                ui.add_space(5.0);
                ui.label(
                    RichText::new(text).size(11.5).color(if *error {
                        Color32::from_rgb(222, 150, 130)
                    } else {
                        TEXT
                    }),
                );
            }
            if app.system.appdata_undo_available {
                ui.add_space(5.0);
                ui.label(
                    RichText::new("↩ Доступен откат последнего карантина.")
                        .size(11.5)
                        .color(Color32::from_rgb(128, 208, 160)),
                );
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("Сканирование выполняется в фоновом потоке и не блокирует интерфейс. Ссылки и точки повторной обработки не обходятся.")
                    .size(11.0)
                    .color(Color32::from_rgb(100, 100, 112)),
            );
        });
}

fn show_appdata_progress(ui: &mut Ui, app: &VideoDupesApp, actions: &mut AppDataUiActions) {
    let cancelling = app.system.is_cancelling();
    let (done, total) = app.system.appdata_progress;
    let title = if app.system.appdata_moving {
        "ПЕРЕНОС В КАРАНТИН"
    } else if app.system.appdata_undoing {
        "ВОССТАНОВЛЕНИЕ ИЗ КАРАНТИНА"
    } else {
        "ФОНОВОЕ СКАНИРОВАНИЕ APPDATA"
    };
    let subtitle = if app.system.appdata_scanning {
        if total > 0 {
            format!(
                "Проверено папок: {done} из {total}. Поиск идёт только по верхнему уровню AppData."
            )
        } else {
            "Сверка с установленными программами и чтение верхнего уровня AppData…".to_string()
        }
    } else if app.system.appdata_moving {
        "Повторная проверка снимка и безопасный перенос выбранных папок.".to_string()
    } else {
        "Возврат последнего пакета на исходные места без перезаписи.".to_string()
    };
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(RichText::new(title).size(14.0).color(WHITE).strong());
                    ui.label(RichText::new(subtitle).size(11.5).color(MUTED));
                });
                if !app.system.appdata_undoing {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if cancelling {
                            "ОСТАНОВКА…"
                        } else {
                            "■ ОСТАНОВИТЬ"
                        };
                        if cut_button_sized(
                            ui,
                            label,
                            Some(170.0_f32.min(ui.available_width())),
                            ACCENT,
                            WHITE,
                            true,
                            !cancelling,
                        )
                        .clicked()
                        {
                            actions.cancel_task = true;
                        }
                    });
                }
            });
            if app.system.appdata_scanning {
                ui.add_space(6.0);
                let fraction = if total > 0 {
                    (done as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (track, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 12.0), Sense::hover());
                let line = Rect::from_min_max(
                    pos2(track.left(), track.center().y - 2.5),
                    pos2(track.right(), track.center().y + 2.5),
                );
                ui.painter()
                    .rect_filled(line, CornerRadius::ZERO, Color32::from_rgb(30, 30, 38));
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        line.min,
                        pos2(line.left() + line.width() * fraction, line.max.y),
                    ),
                    CornerRadius::ZERO,
                    ACCENT_BRIGHT,
                );
            }
        });
}

fn show_appdata_charts(ui: &mut Ui, app: &mut VideoDupesApp, now: f64) {
    let animate = app.config.animations == AnimationMode::Full;
    let visible = app.system.appdata_charts.factor(now, animate) > 0.002;
    let scan = app.system.appdata_scan.clone();
    if scan.is_none() {
        if visible {
            render_charts_empty_state(ui, "ПРИЗРАКИ APPDATA");
            ui.add_space(9.0);
        }
        return;
    }
    let Some(scan) = scan else {
        return;
    };
    let selected = app.system.appdata_selected.clone();
    let height = 226.0;
    let result = charts::panel(
        ui,
        &app.system.appdata_charts,
        now,
        animate,
        height,
        |ui, grow| {
            let mut clicked = None;
            charts::card(ui, |ui| {
                ui.set_width(ui.available_width());
                charts::caption(ui, "КАНДИДАТЫ В КАРАНТИН // КЛИК ПО СТОЛБЦУ ОТМЕЧАЕТ ПАПКУ");
                let data: Vec<charts::BarDatum> = scan
                    .folders
                    .iter()
                    .take(15)
                    .map(|folder| charts::BarDatum {
                        label: folder
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        value: folder.bytes as f64,
                        value_text: format_size(folder.bytes),
                        details: vec![
                            format!("Область: {}", folder.scope.label()),
                            format!("Неактивность: {} дн.", folder.age_days),
                            format!("Файлов: {}", group_digits(folder.files)),
                        ],
                        active: selected.contains(&folder.path),
                    })
                    .collect();
                if let Some(index) = charts::bars(ui, "appdata_folders", &data, 112.0, grow) {
                    clicked = Some(index);
                }
                ui.add_space(2.0);
                charts::caption(
                    ui,
                    &format!(
                        "НАЙДЕНО ПАПОК: {}  //  ОБЩИЙ ОБЪЁМ: {}  //  ВЫБРАНО: {}",
                        scan.folders.len(),
                        format_size(scan.total_bytes()),
                        selected.len()
                    ),
                );
            });
            clicked
        },
    );
    if let Some(Some(index)) = result {
        if let Some(folder) = scan.folders.get(index) {
            if app.system.appdata_selected.contains(&folder.path) {
                app.system.appdata_selected.remove(&folder.path);
            } else {
                app.system.appdata_selected.insert(folder.path.clone());
            }
            app.system.appdata_inspected = Some(folder.path.clone());
        }
    }
    if visible {
        ui.add_space(9.0);
    }
}

fn show_appdata_list(ui: &mut Ui, app: &mut VideoDupesApp, scan: &system::AppDataScan) {
    let busy = app.system.is_busy();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("НАЙДЕНО ПАПОК: {}", scan.folders.len()))
                        .size(11.5)
                        .color(TEXT)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  {} ФАЙЛОВ",
                            format_size(scan.total_bytes()),
                            group_digits(scan.folders.iter().map(|f| f.files).sum())
                        ))
                        .size(11.5)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                    );
                });
            });
            ui.add_space(3.0);
            if scan.folders.is_empty() {
                ui.label(
                    RichText::new("Подходящих папок нет: всё защищено белым списком, установленными программами или свежей активностью. Уменьшите порог неактивности и повторите сканирование.")
                        .size(12.0)
                        .color(MUTED),
                );
                return;
            }
            ui.horizontal(|ui| {
                ui.add_space(26.0);
                ui.label(
                    RichText::new("ПАПКА")
                        .size(10.5)
                        .color(INSPECTOR_LABEL)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("РАЗМЕР")
                            .size(10.5)
                            .color(INSPECTOR_LABEL)
                            .strong(),
                    );
                    ui.add_space(58.0);
                    ui.label(
                        RichText::new("НЕАКТИВНОСТЬ")
                            .size(10.5)
                            .color(INSPECTOR_LABEL)
                            .strong(),
                    );
                    ui.add_space(58.0);
                    ui.label(
                        RichText::new("ОБЛАСТЬ")
                            .size(10.5)
                            .color(INSPECTOR_LABEL)
                            .strong(),
                    );
                });
            });
            ui.add_space(2.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_appdata_results")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                    for folder in &scan.folders {
                        let path = folder.path.clone();
                        let inspected = app.system.appdata_inspected.as_ref() == Some(&path);
                        let mut checked = app.system.appdata_selected.contains(&path);
                        let row_fill = if inspected {
                            Color32::from_rgb(36, 16, 22)
                        } else {
                            Color32::from_rgb(20, 20, 25)
                        };
                        let row_stroke = if inspected {
                            Stroke::new(1.0_f32, ACCENT)
                        } else {
                            Stroke::new(1.0_f32, CARD_BORDER)
                        };
                        Frame::new()
                            .fill(row_fill)
                            .stroke(row_stroke)
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let checkbox = ui.add_enabled(
                                        !busy,
                                        egui::Checkbox::new(&mut checked, ""),
                                    );
                                    if checkbox.changed() {
                                        if checked {
                                            app.system.appdata_selected.insert(path.clone());
                                        } else {
                                            app.system.appdata_selected.remove(&path);
                                        }
                                    }
                                    let name = path
                                        .file_name()
                                        .map(|name| name.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    let name_width = (ui.available_width() - 218.0).max(90.0);
                                    let name_response = ui.add_sized(
                                        [name_width, 20.0],
                                        egui::Label::new(
                                            RichText::new(name.clone())
                                                .size(12.5)
                                                .color(if inspected { WHITE } else { TEXT })
                                                .strong(),
                                        )
                                        .truncate()
                                        .sense(Sense::click()),
                                    );
                                    if name_response.clicked() {
                                        app.system.appdata_inspected = Some(path.clone());
                                    }
                                    if name_response.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let (scope_color, scope_fill) = match folder.scope {
                                        system::AppDataScope::Local => (
                                            Color32::from_rgb(232, 150, 90),
                                            Color32::from_rgb(46, 28, 18),
                                        ),
                                        system::AppDataScope::Roaming => (
                                            Color32::from_rgb(160, 180, 232),
                                            Color32::from_rgb(24, 30, 48),
                                        ),
                                    };
                                    ui.allocate_ui_with_layout(
                                        vec2(58.0, 20.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            Frame::new()
                                                .fill(scope_fill)
                                                .corner_radius(CornerRadius::same(2))
                                                .inner_margin(Margin::symmetric(5, 2))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(folder.scope.label())
                                                            .size(10.5)
                                                            .color(scope_color)
                                                            .strong(),
                                                    );
                                                });
                                        },
                                    );
                                    ui.add_sized(
                                        [56.0, 20.0],
                                        egui::Label::new(
                                            RichText::new(format!("{} дн.", folder.age_days))
                                                .size(11.5)
                                                .color(MUTED),
                                        ),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format_size(folder.bytes))
                                                .size(12.5)
                                                .color(ACCENT_BRIGHT)
                                                .strong(),
                                        );
                                    });
                                });
                            })
                            .response
                            .on_hover_text(folder.reason.clone());
                    }
                });
        });
}

fn show_appdata_action_bar(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut AppDataUiActions) {
    let busy = app.system.is_busy();
    let selected_count = app.system.appdata_selected.len();
    let selected_bytes = app
        .system
        .appdata_scan
        .as_ref()
        .map(|scan| {
            scan.folders
                .iter()
                .filter(|folder| app.system.appdata_selected.contains(&folder.path))
                .map(|folder| folder.bytes)
                .fold(0_u64, u64::saturating_add)
        })
        .unwrap_or(0);
    ui.set_min_height(38.0);
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            ui.label(
                RichText::new(format!("ВЫБРАНО: {selected_count}"))
                    .size(12.0)
                    .color(if selected_count > 0 { WHITE } else { MUTED })
                    .strong(),
            );
            ui.label(
                RichText::new(format_size(selected_bytes))
                    .size(11.5)
                    .color(ACCENT_BRIGHT),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let quarantine_label = format!("В КАРАНТИН ({selected_count})");
            if cut_button_sized(
                ui,
                &quarantine_label,
                Some(160.0),
                Color32::from_rgb(168, 24, 32),
                WHITE,
                true,
                selected_count > 0 && !busy,
            )
            .clicked()
            {
                actions.start_quarantine = true;
            }
            if app.system.appdata_undo_available {
                ui.add_space(4.0);
                if cut_button_sized(
                    ui,
                    "ОТМЕНИТЬ ПОСЛЕДНИЙ КАРАНТИН (UNDO)",
                    Some(280.0),
                    Color32::from_rgb(48, 20, 26),
                    WHITE,
                    false,
                    !busy,
                )
                .clicked()
                {
                    actions.start_undo = true;
                }
            }
        });
    });
}

fn appdata_inspector_row(ui: &mut Ui, label: &str, value: &str) {
    ui.label(
        RichText::new(label)
            .size(10.5)
            .color(ACCENT_BRIGHT)
            .strong(),
    );
    ui.add(egui::Label::new(RichText::new(value).size(11.5).color(TEXT)).wrap());
    ui.add_space(2.0);
}

fn show_appdata_inspector(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut AppDataUiActions) {
    style_thin_scroll(ui);
    let selected = app
        .system
        .appdata_inspected
        .as_ref()
        .and_then(|path| {
            app.system
                .appdata_scan
                .as_ref()
                .and_then(|scan| scan.folders.iter().find(|folder| &folder.path == path))
        })
        .cloned();
    let found = app
        .system
        .appdata_scan
        .as_ref()
        .map_or(0, |scan| scan.folders.len());
    let total_bytes = app
        .system
        .appdata_scan
        .as_ref()
        .map_or(0, |scan| scan.total_bytes());
    let is_scanning = app.system.appdata_scanning || app.system.appdata_moving;
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(10, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            egui::ScrollArea::vertical()
                .id_salt("vd_appdata_inspector_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
                    let radar = selected
                        .is_none()
                        .then_some(("APPDATA / КАРАНТИН", app.system.appdata_undo_available, is_scanning));
                    render_inspector_top_radar(
                        ui,
                        if selected.is_some() {
                            "● ПАПКА ВЫБРАНА"
                        } else {
                            "○ ПАПКА НЕ ВЫБРАНА"
                        },
                        selected.is_some(),
                        radar,
                    );
                    if let Some(folder) = &selected {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    folder
                                        .path
                                        .file_name()
                                        .map(|name| name.to_string_lossy().to_string())
                                        .unwrap_or_default(),
                                )
                                .size(13.0)
                                .color(WHITE)
                                .strong(),
                            )
                            .truncate(),
                        );
                        ui.label(
                            RichText::new(format!(
                                "ОБЛАСТЬ: {}",
                                folder.scope.label().to_uppercase()
                            ))
                            .size(10.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                        );
                        ui.add_space(2.0);
                        appdata_inspector_row(
                            ui,
                            "ПОЛНЫЙ ПУТЬ",
                            &folder.path.display().to_string(),
                        );
                        appdata_inspector_row(ui, "ФАЙЛОВ", &group_digits(folder.files));
                        appdata_inspector_row(
                            ui,
                            "ПОСЛЕДНЕЕ ИЗМЕНЕНИЕ",
                            &format_activity(folder.last_activity),
                        );
                        appdata_inspector_row(
                            ui,
                            "НЕАКТИВНОСТЬ",
                            &format!("{} дн.", folder.age_days),
                        );
                        appdata_inspector_row(ui, "РАЗМЕР", &format_size(folder.bytes));
                        if outline_button_full(ui, "ОТКРЫТЬ В ПРОВОДНИКЕ").clicked() {
                            actions.open_selected = Some(folder.path.clone());
                        }
                    } else {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Кликните по имени папки в списке — здесь появятся полный путь, число файлов, дата последнего изменения и кнопка «Открыть в Проводнике».")
                                .size(11.5)
                                .color(INSPECTOR_LABEL),
                        );
                    }
                    ui.add_space(4.0);
                    config_card(ui, "ТЕЛЕМЕТРИЯ APPDATA", |ui| {
                        telemetry_row(ui, "НАЙДЕНО ПАПОК", &found.to_string(), found > 0);
                        telemetry_row(ui, "ОБЩИЙ ОБЪЁМ", &format_size(total_bytes), false);
                        telemetry_row(
                            ui,
                            "КАРАНТИН",
                            if app.system.appdata_undo_available {
                                "ДОСТУПЕН ОТКАТ"
                            } else {
                                "ПУСТ"
                            },
                            app.system.appdata_undo_available,
                        );
                        telemetry_row(
                            ui,
                            "МИН. НЕАКТИВНОСТЬ",
                            &format!("{} дн.", app.system.appdata_min_age_days),
                            false,
                        );
                    });
                });
        });
}

pub(super) fn show_system_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    sync_system_config(app);
    let mut actions = SystemUiActions::default();
    // Первое открытие раздела очистки: сразу запускаем анализ, чтобы
    // пользователь видел реальные цифры и мог нажать «ОЧИСТИТЬ СИСТЕМУ».
    if app.system.scan.is_none()
        && !app.system.is_busy()
        && app.system.outcome.is_none()
        && !app.system.auto_scan_started
    {
        actions.start_scan = true;
        actions.include_orphan_preview = false;
    }
    let mut start_clean = false;
    let now = ctx.input(|input| input.time);
    if let Some(outcome) = app.system.outcome {
        let elapsed = now - outcome.started;
        if elapsed >= f64::from(fx::SYSTEM_RESULTS_SECONDS) {
            app.system.show_dashboard = true;
        }
    }

    // Левая панель — та же геометрия, что у «УБОРКИ ХВОСТОВ» и «БИТЫХ ФАЙЛОВ».
    egui::SidePanel::left("vd_system_settings")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            show_sidebar(ui, app, &mut actions);
        });

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 16,
                }),
        )
        .show(ctx, |ui| {
            render_center_subtab_bar(app, ui, ctx);
            // Заголовок раздела в том же строгом стиле, что и «КОНФИГУРАЦИЯ».
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(RichText::new("СИСТЕМА").size(18.0).color(WHITE).strong());
                    ui.label(
                        RichText::new("БЕЗОПАСНАЯ ОЧИСТКА СИСТЕМНОГО ДИСКА  //  ТОЛЬКО ПЕРЕЧИСЛЕННЫЕ КАТЕГОРИИ")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if outline_button(ui, "ОБНОВИТЬ ПУТИ").clicked() {
                        actions.refresh_locations = true;
                    }
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            show_system_charts(ui, app, now);

            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            if let Some(outcome) = app.system.outcome {
                if app.system.show_dashboard {
                    show_results_dashboard(ui, &outcome, &mut actions);
                } else {
                    let elapsed = ((now - outcome.started) as f32).max(0.0);
                    show_matrix_animation(ui, &outcome, elapsed, &mut actions);
                }
            } else {
                if app.system.is_busy() {
                    show_system_progress(ui, app, &mut actions);
                    ui.add_space(10.0);
                }
                if let Some(bytes) = app
                    .system
                    .scan
                    .as_ref()
                    .map(|scan| scan.windows_old_bytes)
                    .filter(|bytes| *bytes > 0)
                {
                    show_windows_old_banner(ui, bytes, &mut actions);
                    ui.add_space(10.0);
                }
                show_categories(ui, app, &mut actions);
            }
        });

    if actions.skip_animation {
        app.system.show_dashboard = true;
    }
    if actions.cancel_task {
        app.system.cancel_work();
    }
    if actions.back_to_list {
        app.system.outcome = None;
        app.system.show_dashboard = false;
    }
    if actions.toggle_protection {
        app.system.protect_browsers = !app.system.protect_browsers;
    }
    if actions.launch_disk_cleanup {
        if let Err(error) = system::launch_disk_cleanup() {
            app.system.status = Some((error, true));
            app.play_sound(SoundEvent::Warning);
        }
    }
    if actions.refresh_locations {
        let mut refreshed = SystemLocations::detect();
        refreshed.dev_roots = std::mem::take(&mut app.system.locations.dev_roots);
        app.system.locations = refreshed;
        app.system.dev_choices.clear();
        app.system.scan = None;
        app.system.status = Some((
            "Пути категорий перечитаны из окружения. Запустите анализ заново.".to_string(),
            false,
        ));
    }
    if actions.start_scan {
        app.system.auto_scan_started = true;
        start_system_scan(app, ctx, true, actions.include_orphan_preview);
    }
    if actions.open_confirm {
        app.system.confirm_open = true;
    }
    if actions.relaunch_admin {
        match system::relaunch_as_admin() {
            Ok(()) => {
                // Новый процесс уже получил запрос UAC — закрываем текущее окно.
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(error) => {
                app.system.status = Some((
                    format!("Не удалось перезапустить от администратора: {error}"),
                    true,
                ));
                app.play_sound(SoundEvent::Warning);
            }
        }
    }

    // Подтверждение очистки — отдельное модальное окно.
    if app.system.confirm_open {
        let chosen: Vec<(SystemCategory, u64, u64)> = SystemCategory::ALL
            .iter()
            .filter(|category| app.system.selected[category.index()])
            .map(|category| {
                let scan = app.system.scan.as_ref();
                (
                    *category,
                    scan.map_or(0, |scan| {
                        app.system.category_selected_bytes(scan, *category)
                    }),
                    scan.map_or(0, |scan| {
                        app.system.category_selected_files(scan, *category)
                    }),
                )
            })
            .collect();
        let chosen_build: Vec<DevBuildCandidate> =
            if app.system.selected[SystemCategory::DevCaches.index()] {
                app.system
                    .scan
                    .as_ref()
                    .map(|scan| {
                        scan.dev_build_candidates
                            .iter()
                            .filter(|candidate| app.system.dev_choices.contains(&candidate.path))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
        let build_bytes: u64 = chosen_build
            .iter()
            .map(|candidate| candidate.bytes)
            .fold(0_u64, u64::saturating_add);
        let build_files: u64 = chosen_build
            .iter()
            .map(|candidate| candidate.files)
            .fold(0_u64, u64::saturating_add);
        let total_bytes: u64 = chosen
            .iter()
            .map(|(_, bytes, _)| *bytes)
            .fold(build_bytes, u64::saturating_add);
        let total_files: u64 = chosen
            .iter()
            .map(|(_, _, files)| *files)
            .fold(build_files, u64::saturating_add);
        let modal = egui::Modal::new(egui::Id::new("vd_system_clean_confirm"))
            .frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, ACCENT))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .backdrop_color(Color32::from_black_alpha(210));
        let response = modal.show(ctx, |ui| {
            ui.set_width(660.0);
            ui.label(
                RichText::new("ПОДТВЕРЖДЕНИЕ ОЧИСТКИ СИСТЕМЫ")
                    .size(17.0)
                    .color(TEXT)
                    .strong(),
            );
            ui.add_space(3.0);
            ui.label(
                RichText::new("Будут обработаны только файлы внутри перечисленных безопасных папок. Файлы, занятые системой или драйвером, будут молча пропущены и попадут в итоговый отчёт. Все категории, кроме «Тяжёлые кэши разработки, шейдеров и лаунчеров», удаляются безвозвратно; эта категория перемещается в корзину Windows.")
                    .size(12.8)
                    .color(MUTED),
            );
            ui.add_space(8.0);
            for (category, bytes, files) in &chosen {
                ui.label(
                    RichText::new(format!(
                        "• {} — {} (файлов: {})",
                        category.title(),
                        format_size(*bytes),
                        files
                    ))
                    .size(12.8)
                    .color(TEXT),
                );
            }
            if chosen
                .iter()
                .any(|(category, _, _)| *category == SystemCategory::DevCaches)
            {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("КЭШИ РАЗРАБОТКИ, ШЕЙДЕРОВ И ЛАУНЧЕРОВ: перечисленные кэши и отмеченные ниже каталоги сборки будут перемещены в корзину Windows. Папки из списка «ТОЛЬКО ПРЕДПРОСМОТР» не удаляются никогда.")
                        .size(12.0)
                        .color(Color32::from_rgb(210, 150, 120)),
                );
                if chosen_build.is_empty() {
                    ui.label(
                        RichText::new("Каталоги сборки не отмечены вручную — очистятся только перечисленные кэши.")
                            .size(12.0)
                            .color(MUTED),
                    );
                } else {
                    for candidate in &chosen_build {
                        ui.label(
                            RichText::new(format!(
                                "• {} — {} (файлов: {})",
                                candidate.path.display(),
                                format_size(candidate.bytes),
                                candidate.files
                            ))
                            .size(12.0)
                            .color(TEXT),
                        );
                    }
                }
            }
            ui.add_space(6.0);
            if app.system.scan.is_some() {
                ui.label(
                    RichText::new(format!(
                        "ИТОГО ПО ДАННЫМ АНАЛИЗА: {} (файлов: {})",
                        format_size(total_bytes),
                        total_files
                    ))
                    .size(12.8)
                    .color(ACCENT_BRIGHT)
                    .strong(),
                );
            } else {
                ui.label(
                    RichText::new("Анализ ещё не выполнялся — объём будет подсчитан непосредственно перед очисткой.")
                        .size(12.0)
                        .color(MUTED),
                );
            }
            if app.system.protect_browsers {
                ui.label(
                    RichText::new("🛡 Защита данных браузеров включена: профили, пароли, куки и кэш браузеров исключены из очистки.")
                        .size(12.0)
                        .color(Color32::from_rgb(128, 208, 160)),
                );
            } else {
                ui.label(
                    RichText::new("🛡 Базовый белый список путей всё равно блокирует профили браузеров и файлы Login Data, Cookies, Web Data, Local State.")
                        .size(12.0)
                        .color(Color32::from_rgb(210, 150, 120)),
                );
            }
            if chosen.iter().any(|(category, _, _)| *category == SystemCategory::WindowsUpdate) {
                ui.label(
                    RichText::new("Кэш обновлений: безопасно, очищает только скачанные установщики; при необходимости они загрузятся снова.")
                        .size(12.0)
                        .color(MUTED),
                );
            }
            if chosen.iter().any(|(category, _, _)| *category == SystemCategory::RecycleBin) {
                ui.label(
                    RichText::new("Очистить корзину без возможности восстановления")
                        .size(12.5)
                        .color(Color32::from_rgb(242, 150, 130))
                        .strong(),
                );
                ui.label(
                    RichText::new("Файлы будут удалены безвозвратно, минуя корзину Windows.")
                        .size(12.0)
                        .color(Color32::from_rgb(210, 150, 120)),
                );
            }
            ui.add_space(10.0);
            draw_hrule(ui);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if outline_button(ui, "ОТМЕНА").clicked() {
                    actions.close_confirm = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if outline_button_tone(ui, "ПОДТВЕРДИТЬ ОЧИСТКУ", Some(210.0), true).clicked() {
                        start_clean = true;
                    }
                });
            });
        });
        if response.should_close() {
            actions.close_confirm = true;
        }
    }
    if actions.close_confirm {
        app.system.confirm_open = false;
    }
    if start_clean {
        start_system_clean(app, ctx);
    }
}

// ---------------------------------------------------------------------------
// Левая панель
// ---------------------------------------------------------------------------

fn show_sidebar(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut SystemUiActions) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let available = ui.available_size();
    let inner = vec2(available.x.max(80.0), available.y.max(80.0));
    Frame::new()
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(inner, Layout::bottom_up(Align::LEFT), |ui| {
                ui.set_width(inner.x);

                let busy = app.system.is_busy();
                let cancelling = app.system.is_cancelling();
                let has_outcome = app.system.outcome.is_some();
                let scan_ready = app.system.scan.is_some();
                let any_selected = app.system.selected.iter().any(|value| *value);
                let bytes = app
                    .system
                    .scan
                    .as_ref()
                    .map_or(0, |scan| {
                        app.system
                            .selected_scan_bytes(scan)
                            .saturating_add(app.system.selected_build_bytes(scan))
                    });
                let can_clean = scan_ready && any_selected && !busy && !has_outcome;
                let hint = if has_outcome {
                    "СНАЧАЛА ВЕРНИТЕСЬ К СПИСКУ КАТЕГОРИЙ"
                } else if busy {
                    "ДОЖДИТЕСЬ ОКОНЧАНИЯ ОПЕРАЦИИ"
                } else if !scan_ready {
                    "ДОСТУПНО ПОСЛЕ АНАЛИЗА"
                } else if !any_selected {
                    "ВЫБЕРИТЕ ХОТЯ БЫ ОДНУ КАТЕГОРИЮ"
                } else {
                    "НЕОБРАТИМО · ТОЛЬКО ВЫБРАННЫЕ КАТЕГОРИИ"
                };
                let clean_clicked = big_clean_button(
                    ui,
                    inner.x,
                    if app.system.cleaning { !cancelling } else { can_clean },
                    bytes,
                    hint,
                    app.system.cleaning,
                    cancelling,
                )
                .clicked();
                if clean_clicked {
                    if app.system.cleaning {
                        actions.cancel_task = true;
                    } else {
                        actions.open_confirm = true;
                    }
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Файлы, занятые системой, и данные браузеров не затрагиваются.")
                        .size(11.5)
                        .color(Color32::from_rgb(104, 104, 116)),
                );
                ui.add_space(10.0);

                let top = ui.available_size();
                ui.allocate_ui_with_layout(top, Layout::top_down(Align::LEFT), |ui| {
                    style_thin_scroll(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("vd_system_sidebar")
                        .auto_shrink([false, false])
                        .max_height(ui.available_height())
                        .show(ui, |ui| {
                            restore_content_visuals(ui);
                            // Жёстко ограничиваем отрисовку содержимого
                            // видимой областью прокрутки: так обрезанные
                            // глифы не выглядывают из-за левой кромки.
                            let clip = ui.clip_rect().intersect(ui.max_rect());
                            ui.set_clip_rect(clip);
                            ui.set_width(inner.x);
                            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                            volume_card(ui, app);
                            ui.add_space(10.0);
                            if admin_card(ui, system::is_elevated(), inner.x) {
                                actions.relaunch_admin = true;
                            }
                            ui.add_space(10.0);
                            if browser_protection_toggle(ui, app.system.protect_browsers) {
                                actions.toggle_protection = true;
                            }
                            ui.add_space(5.0);
                            ui.label(
                                RichText::new("Исключает профили, пароли, куки и кэш Chrome, Edge, Yandex, Firefox, Opera, Brave")
                                    .size(11.5)
                                    .color(MUTED),
                            );
                            if !app.system.protect_browsers {
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new("Базовый белый список путей всё равно блокирует известные профили браузеров.")
                                        .size(11.5)
                                        .color(Color32::from_rgb(214, 128, 134)),
                                );
                            }
                            ui.add_space(10.0);
                            if let Some(new_filter) =
                                age_filter_selector(ui, app.system.age_filter, inner.x, busy)
                            {
                                if new_filter != app.system.age_filter {
                                    app.system.age_filter = new_filter;
                                    persist_system_cleanup(app);
                                    app.system.scan = None;
                                    app.system.unchecked_items.clear();
                                    app.system.status = Some((
                                        "Фильтр возраста изменён. Пересчитываю категории…"
                                            .to_string(),
                                        false,
                                    ));
                                    actions.start_scan = true;
                                    actions.include_orphan_preview = false;
                                }
                            }
                            if system::is_elevated() {
                                ui.add_space(8.0);
                                ui.add_enabled(
                                    !busy,
                                    egui::Checkbox::new(
                                        &mut app.system.create_restore_point,
                                        RichText::new(
                                            "Создать точку восстановления перед очисткой",
                                        )
                                        .size(11.5)
                                        .color(TEXT),
                                    ),
                                );
                            }
                            ui.add_space(10.0);
                            if system_analysis_button(
                                ui,
                                inner.x,
                                if busy { !cancelling } else { true },
                                scan_ready,
                                app.system.scanning,
                                app.system.cleaning,
                                cancelling,
                            )
                            .clicked()
                            {
                                if busy {
                                    actions.cancel_task = true;
                                } else {
                                    actions.start_scan = true;
                                    actions.include_orphan_preview = true;
                                }
                            }
                            if busy {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.add(egui::Spinner::new().size(14.5));
                                    ui.label(
                                        RichText::new(if app.system.scanning {
                                            "ИДЁТ АНАЛИЗ…"
                                        } else {
                                            "ИДЁТ ОЧИСТКА…"
                                        })
                                        .size(12.0)
                                        .color(ACCENT_BRIGHT)
                                        .strong(),
                                    );
                                });
                            }
                            if let Some((text, error)) = app.system.status.as_ref() {
                                ui.add_space(5.0);
                                ui.label(
                                    RichText::new(text).size(12.0).color(if *error {
                                        Color32::from_rgb(222, 150, 130)
                                    } else {
                                        TEXT
                                    }),
                                );
                            }
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new("Обход идёт только по перечисленным безопасным папкам, без перехода по ссылкам и точкам повторной обработки.")
                                    .size(11.5)
                                    .color(Color32::from_rgb(100, 100, 112)),
                            );
                            ui.add_space(2.0);
                        });
                });
            });
        });
}

/// Компактный селектор возраста файлов: четыре быстрых пилюли.
fn age_filter_selector(
    ui: &mut Ui,
    current: AgeFilter,
    width: f32,
    busy: bool,
) -> Option<AgeFilter> {
    let mut chosen = None;
    ui.set_width(width);
    ui.label(
        RichText::new("ФИЛЬТР ВОЗРАСТА ФАЙЛОВ")
            .size(11.5)
            .color(MUTED)
            .strong(),
    );
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        for filter in AgeFilter::ALL {
            let active = filter == current;
            let text =
                RichText::new(filter.label())
                    .size(10.8)
                    .color(if active { WHITE } else { TEXT });
            let button = egui::Button::new(text)
                .fill(if active {
                    Color32::from_rgb(112, 20, 30)
                } else {
                    Color32::from_rgb(20, 20, 26)
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if active { ACCENT_BRIGHT } else { CARD_BORDER },
                ))
                .corner_radius(CornerRadius::same(2));
            if ui.add_enabled(!busy, button).clicked() {
                chosen = Some(filter);
            }
        }
    });
    ui.add_space(4.0);
    ui.label(
        RichText::new(
            "Применяется к TEMP и волатильным кэшам: файлы свежее выбранного срока не затрагиваются.",
        )
        .size(10.8)
        .color(MUTED),
    );
    chosen
}

/// Баннер найденного `C:\Windows.old`. Приложение показывает размер и
/// предлагает штатную очистку диска Windows; сам каталог не удаляется.
fn show_windows_old_banner(ui: &mut Ui, bytes: u64, actions: &mut SystemUiActions) {
    Frame::new()
        .fill(Color32::from_rgb(28, 22, 15))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(122, 84, 40)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new(format!(
                            "ОБНАРУЖЕН C:\\Windows.old — {}",
                            format_size(bytes)
                        ))
                        .size(13.5)
                        .color(Color32::from_rgb(242, 190, 110))
                        .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "Старый снимок Windows занимает место. Приложение не удаляет его автоматически — используйте штатную очистку диска Windows.",
                        )
                        .size(11.5)
                        .color(TEXT),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if cut_button_sized(
                        ui,
                        "ЗАПУСТИТЬ ОЧИСТКУ ДИСКА WINDOWS",
                        Some(300.0_f32.min(ui.available_width())),
                        ACCENT,
                        WHITE,
                        true,
                        true,
                    )
                    .clicked()
                    {
                        actions.launch_disk_cleanup = true;
                    }
                });
            });
        });
}

/// Статус прав процесса (UAC) и кнопка перезапуска от администратора.
fn admin_card(ui: &mut Ui, elevated: bool, width: f32) -> bool {
    let mut clicked = false;
    let content_w = (width - 24.0).max(80.0);
    Frame::new()
        .fill(Color32::from_rgb(16, 16, 20))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(content_w);
            let head = section_plate(ui, "ПРАВА ПРОЦЕССА");
            let dot_rect =
                Rect::from_center_size(pos2(head.right() - 12.0, head.center().y), vec2(8.0, 8.0));
            ui.painter().circle_filled(
                dot_rect.center(),
                3.0,
                if elevated {
                    Color32::from_rgb(112, 224, 158)
                } else {
                    ACCENT_BRIGHT
                },
            );
            Frame::new()
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(content_w);
                    ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                    ui.label(
                        RichText::new(if elevated {
                            "ПРАВА: АДМИНИСТРАТОР"
                        } else {
                            "ПРАВА: ПОЛЬЗОВАТЕЛЬ"
                        })
                        .size(13.5)
                        .color(if elevated {
                            Color32::from_rgb(158, 232, 190)
                        } else {
                            WHITE
                        })
                        .strong(),
                    );
                    ui.label(
                        RichText::new(if elevated {
                            "Доступны системные папки и общая корзина."
                        } else {
                            "Очистка идёт по профилю пользователя; системные файлы будут пропущены."
                        })
                        .size(11.5)
                        .color(MUTED),
                    );
                    if !elevated {
                        ui.add_space(4.0);
                        if outline_button_tone(
                            ui,
                            "🛡 ПЕРЕЗАПУСТИТЬ ОТ АДМИНИСТРАТОРА",
                            Some(content_w),
                            false,
                        )
                        .clicked()
                        {
                            clicked = true;
                        }
                    }
                });
        });
    clicked
}

fn volume_card(ui: &mut Ui, app: &VideoDupesApp) {
    let (free, total) = match app.system.scan.as_ref() {
        Some(scan) if scan.total_bytes > 0 => (scan.free_bytes, scan.total_bytes),
        _ => system::disk_space(&app.system.locations.system_drive),
    };
    let drive = app.system.locations.system_drive.display().to_string();
    let frame = Frame::new()
        .fill(Color32::from_rgb(16, 16, 20))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let head = section_plate(ui, "СИСТЕМНЫЙ ТОМ");
            let painter = ui.painter();
            let drive_galley = painter.layout_no_wrap(drive, FontId::proportional(14.5), WHITE);
            painter.galley(
                pos2(
                    head.right() - 12.0 - drive_galley.size().x,
                    head.center().y - drive_galley.size().y / 2.0,
                ),
                drive_galley,
                WHITE,
            );
            Frame::new()
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format_size(free))
                                .size(22.0)
                                .color(WHITE)
                                .strong(),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new("СВОБОДНО").size(11.5).color(MUTED));
                        });
                    });
                    ui.add_space(6.0);
                    let (bar, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
                    ui.painter().rect_filled(
                        bar,
                        CornerRadius::same(1),
                        Color32::from_rgb(34, 34, 42),
                    );
                    let used = total.saturating_sub(free);
                    if total > 0 {
                        let fraction = (used as f64 / total as f64).clamp(0.0, 1.0) as f32;
                        let fill_w = if used > 0 {
                            (bar.width() * fraction).max(2.0).min(bar.width())
                        } else {
                            0.0
                        };
                        let fill = Rect::from_min_size(bar.min, vec2(fill_w, bar.height()));
                        ui.painter().rect_filled(
                            fill,
                            CornerRadius::same(1),
                            Color32::from_rgb(190, 26, 36),
                        );
                        if fill_w > 0.0 {
                            let marker = Rect::from_min_size(
                                pos2(fill.right() - 2.0_f32.min(fill_w), bar.top()),
                                vec2(2.0_f32.min(fill_w), bar.height()),
                            );
                            ui.painter()
                                .rect_filled(marker, CornerRadius::ZERO, ACCENT_BRIGHT);
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("ЗАНЯТО {}", format_size(used)))
                                .size(11.5)
                                .color(TEXT),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let percent = if total > 0 {
                                used as f64 / total as f64 * 100.0
                            } else {
                                0.0
                            };
                            ui.label(
                                RichText::new(format!("{percent:.0}%"))
                                    .size(11.5)
                                    .color(if percent > 90.0 { ACCENT_BRIGHT } else { MUTED })
                                    .strong(),
                            );
                        });
                    });
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!("ВСЕГО НА ТОМЕ: {}", format_size(total)))
                            .size(11.5)
                            .color(MUTED),
                    );
                });
        });
    let _ = frame;
}
/// Кнопка-переключатель защиты данных браузеров. Возвращает true при клике.
fn browser_protection_toggle(ui: &mut Ui, enabled: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::click());
    let hovered = response.hovered();
    let (fill, border, main, status) = if enabled {
        (
            Color32::from_rgb(14, 36, 26),
            if hovered {
                Color32::from_rgb(70, 180, 120)
            } else {
                Color32::from_rgb(38, 110, 74)
            },
            Color32::from_rgb(198, 244, 216),
            Color32::from_rgb(112, 224, 158),
        )
    } else {
        (
            Color32::from_rgb(42, 15, 19),
            if hovered {
                Color32::from_rgb(230, 70, 80)
            } else {
                Color32::from_rgb(142, 34, 44)
            },
            Color32::from_rgb(255, 190, 194),
            Color32::from_rgb(255, 96, 104),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(2), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(
        Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
        CornerRadius::ZERO,
        border,
    );
    painter.text(
        pos2(rect.left() + 14.0, rect.top() + 19.0),
        Align2::LEFT_CENTER,
        "🛡 НЕ ТРОГАТЬ БРАУЗЕРЫ",
        FontId::proportional(13.5),
        main,
    );
    painter.text(
        pos2(rect.left() + 14.0, rect.top() + 39.0),
        Align2::LEFT_CENTER,
        if enabled {
            "● ЗАЩИТА ВКЛЮЧЕНА"
        } else {
            "● ЗАЩИТА ОТКЛЮЧЕНА"
        },
        FontId::proportional(11.5),
        status,
    );
    let pill_text = if enabled { "ВКЛ" } else { "ВЫКЛ" };
    let pill_galley =
        painter.layout_no_wrap(pill_text.to_owned(), FontId::proportional(11.5), main);
    let pill_w = pill_galley.size().x + 16.0;
    let pill = Rect::from_center_size(
        pos2(rect.right() - 10.0 - pill_w / 2.0, rect.center().y),
        vec2(pill_w, 20.0),
    );
    painter.rect_filled(
        pill,
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(0, 0, 0, 60),
    );
    painter.rect_stroke(
        pill,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            pill.center().x - pill_galley.size().x / 2.0,
            pill.center().y - pill_galley.size().y / 2.0,
        ),
        pill_galley,
        main,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}

/// Крупная красная кнопка очистки, жёстко закреплённая внизу левой панели.
fn big_clean_button(
    ui: &mut Ui,
    width: f32,
    enabled: bool,
    bytes: u64,
    hint: &str,
    cleaning: bool,
    cancelling: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 56.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        Color32::from_rgb(28, 20, 24)
    } else if hovered {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(168, 18, 28)
    };
    let stroke = if !enabled {
        CARD_BORDER
    } else if hovered {
        Color32::from_rgb(255, 108, 116)
    } else {
        ACCENT_BRIGHT
    };
    let fg = if enabled {
        WHITE
    } else {
        Color32::from_rgb(118, 98, 104)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(2), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(
        Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
        CornerRadius::ZERO,
        stroke,
    );
    let label = if cleaning {
        if cancelling {
            "ОСТАНОВКА…".to_string()
        } else {
            "■ ОСТАНОВИТЬ СКАНИРОВАНИЕ".to_string()
        }
    } else {
        format!("ОЧИСТИТЬ СИСТЕМУ ({:.2} ГБ)", bytes as f64 / GIB)
    };
    let sub = if cleaning {
        if cancelling {
            "ПРЕРЫВАЕМ ОЧИСТКУ…"
        } else {
            "ПРЕРВАТЬ ОЧИСТКУ БЕЗ ЗАВЕРШЕНИЯ"
        }
    } else {
        hint
    };
    painter.text(
        pos2(rect.center().x, rect.center().y - 7.0),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(if cleaning { 12.5 } else { 13.5 }),
        fg,
    );
    painter.text(
        pos2(rect.center().x, rect.center().y + 13.0),
        Align2::CENTER_CENTER,
        sub,
        FontId::proportional(10.4),
        if enabled {
            Color32::from_rgb(255, 214, 216)
        } else {
            Color32::from_rgb(98, 80, 86)
        },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Крупная контрастная кнопка первичного действия «ШАГ 1: АНАЛИЗИРОВАТЬ
/// СИСТЕМУ» / «ПОВТОРИТЬ АНАЛИЗ»: высота 40 px, рамка #E50914 и тёмно-красный
/// градиент.
fn system_analysis_button(
    ui: &mut Ui,
    width: f32,
    enabled: bool,
    has_scan: bool,
    scanning: bool,
    cleaning: bool,
    cancelling: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 40.0), sense);
    let hovered = enabled && response.hovered();
    let top = if !enabled {
        Color32::from_rgb(32, 24, 28)
    } else if hovered {
        Color32::from_rgb(238, 22, 32)
    } else {
        Color32::from_rgb(156, 18, 28)
    };
    let bottom = if !enabled {
        Color32::from_rgb(22, 18, 22)
    } else if hovered {
        Color32::from_rgb(150, 10, 20)
    } else {
        Color32::from_rgb(72, 7, 14)
    };
    let label = if scanning || cleaning {
        if cancelling {
            "ОСТАНОВКА…"
        } else {
            "■ ОСТАНОВИТЬ СКАНИРОВАНИЕ"
        }
    } else if has_scan {
        "ПОВТОРИТЬ АНАЛИЗ"
    } else {
        "ШАГ 1: АНАЛИЗИРОВАТЬ СИСТЕМУ"
    };
    let text_color = if enabled {
        WHITE
    } else {
        Color32::from_rgb(140, 116, 122)
    };
    let stroke_color = if enabled { ACCENT_BRIGHT } else { CARD_BORDER };
    {
        let painter = ui.painter();
        let bands = 10;
        for band in 0..bands {
            let top_fraction = band as f32 / bands as f32;
            let bottom_fraction = (band + 1) as f32 / bands as f32;
            let band_rect = Rect::from_min_max(
                pos2(rect.left(), rect.top() + rect.height() * top_fraction),
                pos2(rect.right(), rect.top() + rect.height() * bottom_fraction),
            );
            painter.rect_filled(
                band_rect,
                CornerRadius::ZERO,
                blend_color(top, bottom, (top_fraction + bottom_fraction) * 0.5),
            );
        }
        painter.rect_filled(
            Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
            CornerRadius::ZERO,
            stroke_color,
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.5_f32, stroke_color),
            egui::StrokeKind::Inside,
        );
        if enabled {
            painter.line_segment(
                [
                    pos2(rect.left() + 4.0, rect.top() + 1.5),
                    pos2(rect.right() - 2.0, rect.top() + 1.5),
                ],
                Stroke::new(1.0_f32, blend_color(top, WHITE, 0.35)),
            );
        }
        let galley =
            painter.layout_no_wrap(label.to_string(), FontId::proportional(14.5), text_color);
        let position = rect.center() - galley.size() / 2.0 + vec2(1.0, 0.0);
        // Двойная отрисовка со сдвигом даёт плотный жирный штрих без
        // отдельного жирного шрифта.
        painter.galley(position, galley.clone(), text_color);
        if enabled {
            painter.galley(position + vec2(0.6, 0.0), galley, text_color);
        }
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

// ---------------------------------------------------------------------------
// Список категорий
// ---------------------------------------------------------------------------

/// Центральная панель прогресса активной операции с кнопкой остановки.
fn show_system_progress(ui: &mut Ui, app: &VideoDupesApp, actions: &mut SystemUiActions) {
    let cancelling = app.system.is_cancelling();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new(if app.system.cleaning {
                            "ОЧИСТКА СИСТЕМЫ"
                        } else {
                            "АНАЛИЗ СИСТЕМЫ"
                        })
                        .size(14.0)
                        .color(WHITE)
                        .strong(),
                    );
                    ui.label(
                        RichText::new(if cancelling {
                            "Останавливаем задачу…"
                        } else {
                            "Идёт фоновая работа. Остановить можно в любой момент."
                        })
                        .size(12.0)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if cancelling {
                        "ОСТАНОВКА…"
                    } else {
                        "■ ОСТАНОВИТЬ СКАНИРОВАНИЕ"
                    };
                    if cut_button_sized(
                        ui,
                        label,
                        Some(270.0_f32.min(ui.available_width())),
                        ACCENT,
                        WHITE,
                        true,
                        !cancelling,
                    )
                    .clicked()
                    {
                        actions.cancel_task = true;
                    }
                });
            });
        });
}

fn show_system_charts(ui: &mut Ui, app: &mut VideoDupesApp, now: f64) {
    let animate = app.config.animations == AnimationMode::Full;
    let scan = app.system.scan.clone();
    let selected = app.system.selected;
    let busy = app.system.is_busy();
    let visible = app.system.charts.factor(now, animate) > 0.002;
    if scan.is_none() {
        if visible {
            render_charts_empty_state(ui, "СИСТЕМА");
            ui.add_space(9.0);
        }
        return;
    }
    let height = 226.0;
    let result = charts::panel(ui, &app.system.charts, now, animate, height, |ui, grow| {
        let scan = scan.as_ref()?;
        let mut clicked_category = None;
        charts::card(ui, |ui| {
            ui.set_width(ui.available_width());
            let total = scan.total_bytes();
            let selected_bytes = app
                .system
                .selected_scan_bytes(scan)
                .saturating_add(app.system.selected_build_bytes(scan));
            let selected_files = app
                .system
                .selected_scan_files(scan)
                .saturating_add(app.system.selected_build_files(scan));
            ui.horizontal(|ui| {
                charts::caption(
                    ui,
                    "КАТЕГОРИИ ОЧИСТКИ // КЛИК ПО СТОЛБЦУ ВКЛЮЧАЕТ ИЛИ ВЫКЛЮЧАЕТ КАТЕГОРИЮ",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "ВЫБРАНО: {}  ·  {} ФАЙЛОВ",
                            format_size(selected_bytes),
                            group_digits(selected_files)
                        ))
                        .size(11.5)
                        .color(if selected_bytes > 0 {
                            ACCENT_BRIGHT
                        } else {
                            MUTED
                        })
                        .strong(),
                    );
                });
            });
            let category_data: Vec<charts::BarDatum> = SystemCategory::ALL
                .iter()
                .map(|category| {
                    let index = category.index();
                    let entry = scan.category(*category);
                    charts::BarDatum {
                        label: category.short_title().to_string(),
                        value: entry.bytes as f64,
                        value_text: format_size(entry.bytes),
                        details: vec![
                            format!("Файлов: {}", group_digits(entry.files)),
                            format!(
                                "Доля найденного: {:.1}%",
                                charts::share_percent(entry.bytes as f64, total as f64)
                            ),
                            if selected[index] {
                                "Включено в очистку — клик выключит".into()
                            } else {
                                "Выключено — клик включит".into()
                            },
                        ],
                        active: selected[index],
                    }
                })
                .collect();
            if let Some(index) = charts::bars(ui, "system_categories", &category_data, 112.0, grow)
            {
                clicked_category = Some(index);
            }
            ui.add_space(2.0);
            let disk_total = scan.total_bytes.max(scan.free_bytes);
            let disk_free = scan.free_bytes.min(disk_total);
            let used = disk_total.saturating_sub(disk_free);
            let freeable = selected_bytes.min(used);
            let remain_occupied = used.saturating_sub(freeable);
            let free_after = disk_free.saturating_add(freeable).min(disk_total);
            charts::caption(
                ui,
                &format!(
                    "ДИСК {} // ЗАНЯТО СЕЙЧАС: {}  //  ОСВОБОДИТСЯ: {}  //  ОСТАНЕТСЯ ЗАНЯТО: {}",
                    app.system.locations.system_drive.display(),
                    format_size(used),
                    format_size(freeable),
                    format_size(remain_occupied)
                ),
            );
            let segments = vec![
                charts::GaugeSegment {
                    label: "ОСТАНЕТСЯ ЗАНЯТО".into(),
                    value: remain_occupied as f64,
                    value_text: format_size(remain_occupied),
                    details: vec![
                        format!(
                            "Доля тома: {:.1}%",
                            charts::share_percent(remain_occupied as f64, disk_total as f64)
                        ),
                        "Занятое место без выбранных к очистке категорий".into(),
                    ],
                    color: Color32::from_rgb(112, 38, 47),
                },
                charts::GaugeSegment {
                    label: "ОСВОБОДИТСЯ".into(),
                    value: freeable as f64,
                    value_text: format_size(freeable),
                    details: vec![
                        format!("Файлов: {}", group_digits(selected_files)),
                        format!(
                            "Доля тома: {:.1}%",
                            charts::share_percent(freeable as f64, disk_total as f64)
                        ),
                        "Выбранные категории очистки".into(),
                    ],
                    color: ACCENT_BRIGHT,
                },
                charts::GaugeSegment {
                    label: "СВОБОДНО ПОСЛЕ ОЧИСТКИ".into(),
                    value: free_after as f64,
                    value_text: format_size(free_after),
                    details: vec![
                        format!(
                            "Доля тома: {:.1}%",
                            charts::share_percent(free_after as f64, disk_total as f64)
                        ),
                        format!("Свободно до очистки: {}", format_size(disk_free)),
                        "С учётом выбранных к очистке категорий".into(),
                    ],
                    color: Color32::from_rgb(70, 70, 84),
                },
            ];
            let _ = charts::gauge(ui, "system_disk_gauge", &segments, 18.0, grow);
            ui.horizontal_wrapped(|ui| {
                let labels = [
                    (
                        "Останется занято",
                        format_size(remain_occupied),
                        Color32::from_rgb(112, 38, 47),
                    ),
                    ("Освободится", format_size(freeable), ACCENT_BRIGHT),
                    (
                        "Свободно после",
                        format_size(free_after),
                        Color32::from_rgb(70, 70, 84),
                    ),
                ];
                for (label, value, color) in labels {
                    let (marker, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                    ui.painter()
                        .rect_filled(marker, CornerRadius::same(1), color);
                    ui.label(
                        RichText::new(format!("{label}: {value}"))
                            .size(11.5)
                            .color(TEXT),
                    );
                    ui.add_space(10.0);
                }
            });
        });
        clicked_category
    });
    if let Some(Some(index)) = result {
        if !busy && index < app.system.selected.len() {
            app.system.selected[index] = !app.system.selected[index];
        }
    }
    if visible {
        ui.add_space(9.0);
    }
}

fn format_activity(time: Option<SystemTime>) -> String {
    match time {
        Some(time) => {
            let local: chrono::DateTime<chrono::Local> = time.into();
            local.format("%d.%m.%Y %H:%M").to_string()
        }
        None => "нет данных".to_string(),
    }
}

/// Содержимое раскрытой карточки новой категории: список корней разработки,
/// поштучно отмечаемые каталоги сборки и отдельный только-предпросмотровый
/// список осиротевших папок.
fn show_dev_category_contents(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    scan: Option<&SystemScan>,
    actions: &mut SystemUiActions,
) {
    let busy = app.system.is_busy();
    let mut roots_changed = false;

    ui.add_space(6.0);
    ui.label(
        RichText::new("КОРНИ РАЗРАБОТКИ — ВЫБРАННЫЕ ВАМИ ПАПКИ")
            .size(11.5)
            .color(MUTED)
            .strong(),
    );
    ui.label(
        RichText::new("Список отдельный от медиа-фильтров. Внутри ищутся только node_modules, target (только при Cargo.toml рядом/выше в пределах корня), .gradle, __pycache__ и .venv.")
            .size(11.5)
            .color(MUTED),
    );
    if app.system.locations.dev_roots.is_empty() {
        ui.label(
            RichText::new("Корни не добавлены — каталоги сборки искаться не будут. Добавьте папку с проектами.")
                .size(11.5)
                .color(TEXT),
        );
    } else {
        let mut remove: Option<usize> = None;
        for (index, root) in app.system.locations.dev_roots.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("• {}", root.display()))
                        .size(11.5)
                        .color(TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new(RichText::new("УБРАТЬ").size(10.6)))
                        .clicked()
                    {
                        remove = Some(index);
                    }
                });
            });
        }
        if let Some(index) = remove {
            if index < app.system.locations.dev_roots.len() {
                app.system.locations.dev_roots.remove(index);
                roots_changed = true;
            }
        }
    }
    if ui
        .add_enabled(
            !busy,
            egui::Button::new(RichText::new("＋ ДОБАВИТЬ ПАПКУ…").size(11.5)),
        )
        .clicked()
    {
        let system_drive = [app.system.locations.system_drive.clone()];
        let dev_roots = app.system.locations.dev_roots.clone();
        if let Some(folder) = pick_folder_for_drive(
            "Выберите папку с проектами для поиска каталогов сборки",
            &system_drive,
            app.last_clicked_drive.as_deref(),
            &dev_roots,
        ) {
            if !system::is_valid_dev_root(&folder) {
                app.system.status = Some((
                    "Эта папка защищена (диск, система, профиль/AppData целиком, ссылка) и не может быть корнем разработки."
                        .to_string(),
                    true,
                ));
            } else if app
                .system
                .locations
                .dev_roots
                .iter()
                .any(|root| root == &folder)
            {
                app.system.status = Some((
                    "Папка уже есть в списке корней разработки.".to_string(),
                    false,
                ));
            } else {
                app.system.locations.dev_roots.push(folder);
                roots_changed = true;
            }
        }
    }
    if roots_changed {
        app.system.scan = None;
        app.system.dev_choices.clear();
        app.system.status = Some((
            "Список корней разработки изменён. Пересканирую выбранные папки…".to_string(),
            false,
        ));
        actions.start_scan = true;
        actions.include_orphan_preview = false;
        return;
    }

    ui.add_space(7.0);
    let Some(scan) = scan else {
        ui.label(
            RichText::new("Запустите анализ, чтобы увидеть кандидатов. Тяжёлый предпросмотр осиротевших папок выполняется только по кнопке «АНАЛИЗИРОВАТЬ СИСТЕМУ».")
                .size(11.5)
                .color(MUTED),
        );
        return;
    };

    ui.label(
        RichText::new(format!(
            "КАНДИДАТЫ СБОРКИ ({}): ОТМЕЧАЙТЕ ВРУЧНУЮ — ПО УМОЛЧАНИЮ НЕ ОТМЕЧЕНЫ",
            scan.dev_build_candidates.len()
        ))
        .size(11.5)
        .color(MUTED)
        .strong(),
    );
    if scan.dev_build_candidates.is_empty() {
        ui.label(
            RichText::new("Подходящих каталогов сборки в выбранных корнях не найдено.")
                .size(11.5)
                .color(MUTED),
        );
    } else {
        for candidate in &scan.dev_build_candidates {
            let mut checked = app.system.dev_choices.contains(&candidate.path);
            let response = ui
                .horizontal_wrapped(|ui| {
                    let checkbox = ui.add_enabled(!busy, egui::Checkbox::new(&mut checked, ""));
                    ui.label(
                        RichText::new(format_size(candidate.bytes))
                            .size(12.0)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} ф. · посл. активность: {}",
                            group_digits(candidate.files),
                            format_activity(candidate.last_activity)
                        ))
                        .size(11.5)
                        .color(TEXT),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} · {}",
                            candidate.kind.label(),
                            candidate.path.display()
                        ))
                        .size(11.5)
                        .color(MUTED),
                    );
                    checkbox
                })
                .inner;
            if response.changed() {
                if checked {
                    app.system.dev_choices.insert(candidate.path.clone());
                } else {
                    app.system.dev_choices.remove(&candidate.path);
                }
            }
        }
    }
    ui.label(
        RichText::new("Отмеченные каталоги сборки переносятся в корзину Windows пофайлово; заблокированные файлы остаются, их папки не удаляются. Ничего не отмечено — каталоги сборки не трогаются.")
            .size(11.5)
            .color(MUTED),
    );

    ui.add_space(7.0);
    ui.label(
        RichText::new(
            "ТОЛЬКО ПРЕДПРОСМОТР — КРУПНЫЕ НЕАКТИВНЫЕ ПАПКИ В %LOCALAPPDATA% / %APPDATA%",
        )
        .size(11.5)
        .color(Color32::from_rgb(242, 190, 110))
        .strong(),
    );
    ui.label(
        RichText::new("Приложение никогда не удаляет эти папки и не включает их в очистку по одному чекбоксу категории. Проверяйте вручную.")
            .size(11.5)
            .color(MUTED),
    );
    if !scan.orphan_preview_scanned {
        ui.label(
            RichText::new("Предпросмотр ещё не выполнялся: он запускается только явной кнопкой «АНАЛИЗИРОВАТЬ СИСТЕМУ» в фоне и не тормозит открытие раздела.")
                .size(11.5)
                .color(MUTED),
        );
    } else if scan.orphan_preview.is_empty() {
        ui.label(
            RichText::new("Подходящих кандидатов нет: крупных давно неактивных папок без признаков установленных приложений не найдено.")
                .size(11.5)
                .color(MUTED),
        );
    } else {
        for orphan in &scan.orphan_preview {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format_size(orphan.bytes))
                        .size(12.0)
                        .color(Color32::from_rgb(242, 190, 110))
                        .strong(),
                );
                ui.label(
                    RichText::new(format!(
                        "{} ф. · {} дн. без активности · {}",
                        group_digits(orphan.files),
                        orphan.age_days,
                        format_activity(orphan.last_activity)
                    ))
                    .size(11.5)
                    .color(TEXT),
                );
                ui.label(
                    RichText::new(format!("— {}", orphan.path.display()))
                        .size(11.5)
                        .color(MUTED),
                );
            });
            ui.label(
                RichText::new(format!("   {}", orphan.reason))
                    .size(11.5)
                    .color(MUTED),
            );
        }
    }
    ui.add_space(4.0);
    ui.label(
        RichText::new("Отмеченная категория очищает только перечисленные ниже кэши шейдеров и лаунчеров (перенос в корзину). Закрытые/заблокированные файлы пропускаются.")
            .size(11.5)
            .color(MUTED),
    );
}

/// Короткий путь элемента: с префиксами `%LOCALAPPDATA%` / `%APPDATA%` /
/// `%ProgramData%` вместо длинного профиля пользователя.
fn short_entry_path(path: &std::path::Path, locations: &SystemLocations) -> String {
    let env_roots = [
        (&locations.local_app_data, "%LOCALAPPDATA%\\"),
        (&locations.roaming_app_data, "%APPDATA%\\"),
        (&locations.program_data, "%ProgramData%\\"),
    ];
    for (root, prefix) in env_roots {
        if let Ok(relative) = path.strip_prefix(root) {
            return format!("{prefix}{}", relative.display());
        }
    }
    if let Ok(relative) = path.strip_prefix(&locations.system_drive) {
        return relative.display().to_string();
    }
    path.display().to_string()
}

fn show_categories(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut SystemUiActions) {
    let busy = app.system.is_busy();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("КАТЕГОРИИ ОЧИСТКИ")
                .size(14.5)
                .color(WHITE)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if busy {
                let text = if app.system.scanning {
                    "ИДЁТ АНАЛИЗ СИСТЕМЫ…"
                } else {
                    "ИДЁТ ОЧИСТКА…"
                };
                ui.label(RichText::new(text).size(12.0).color(ACCENT_BRIGHT).strong());
            } else if let Some(scan) = app.system.scan.as_ref() {
                let selected_bytes = app
                    .system
                    .selected_scan_bytes(scan)
                    .saturating_add(app.system.selected_build_bytes(scan));
                let selected_files = app
                    .system
                    .selected_scan_files(scan)
                    .saturating_add(app.system.selected_build_files(scan));
                ui.label(
                    RichText::new(format!(
                        "НАЙДЕНО: {} ({} ф.)   //   ВЫБРАНО: {} ({} ф.)",
                        format_size(scan.total_bytes()),
                        group_digits(scan.total_files()),
                        format_size(selected_bytes),
                        group_digits(selected_files),
                    ))
                    .size(12.0)
                    .color(TEXT)
                    .strong(),
                );
            } else {
                ui.label(
                    RichText::new("НАЖМИТЕ «АНАЛИЗИРОВАТЬ СИСТЕМУ»")
                        .size(11.5)
                        .color(MUTED),
                );
            }
        });
    });
    ui.add_space(8.0);
    let available_height = ui.available_height();
    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_system_categories")
        .auto_shrink([false, false])
        .max_height((available_height - 2.0).max(120.0))
        .show(ui, |ui| {
            restore_content_visuals(ui);
            // Не даём содержимому и обрезанным глифам выглядывать за левую
            // границу центральной области прокрутки.
            let clip = ui.clip_rect().intersect(ui.max_rect());
            ui.set_clip_rect(clip);
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 6.0);

            let scan_snapshot = app.system.scan.clone();
            let mut toggle_selected: Option<usize> = None;
            let mut toggle_expanded: Option<usize> = None;

            for category in SystemCategory::ALL {
                let index = category.index();
                let scan = scan_snapshot
                    .as_ref()
                    .map(|scan| scan.category(category).clone());
                let selected = app.system.selected[index];
                let expanded = app.system.expanded[index];

                let (rect, response) = ui.allocate_exact_size(
                    vec2(ui.available_width(), 56.0),
                    Sense::click(),
                );
                let hovered = response.hovered();
                let painter = ui.painter().clone();
                let border = if selected {
                    Color32::from_rgb(108, 32, 40)
                } else if hovered {
                    Color32::from_rgb(66, 52, 58)
                } else {
                    CARD_BORDER
                };
                painter.rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    if hovered { CARD_ALT } else { CARD },
                );
                painter.rect_stroke(
                    rect,
                    CornerRadius::ZERO,
                    Stroke::new(1.0_f32, border),
                    egui::StrokeKind::Inside,
                );
                if selected {
                    painter.rect_filled(
                        Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                        CornerRadius::ZERO,
                        ACCENT_BRIGHT,
                    );
                }

                // Чекбокс.
                let checkbox = Rect::from_center_size(
                    pos2(rect.left() + 25.0, rect.center().y),
                    vec2(17.0, 17.0),
                );
                painter.rect_filled(
                    checkbox,
                    CornerRadius::same(2),
                    if selected {
                        ACCENT_BRIGHT
                    } else {
                        Color32::from_rgb(13, 13, 17)
                    },
                );
                painter.rect_stroke(
                    checkbox,
                    CornerRadius::same(2),
                    Stroke::new(
                        1.3_f32,
                        if selected {
                            ACCENT_BRIGHT
                        } else {
                            Color32::from_rgb(88, 88, 102)
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                if selected {
                    painter.line_segment(
                        [
                            pos2(checkbox.left() + 4.0, checkbox.center().y + 0.5),
                            pos2(checkbox.left() + 7.2, checkbox.center().y + 3.8),
                        ],
                        Stroke::new(1.8_f32, WHITE),
                    );
                    painter.line_segment(
                        [
                            pos2(checkbox.left() + 7.2, checkbox.center().y + 3.8),
                            pos2(checkbox.right() - 3.4, checkbox.top() + 4.4),
                        ],
                        Stroke::new(1.8_f32, WHITE),
                    );
                }

                // Название и бейдж категории.
                let title_color = if selected { WHITE } else { TEXT };
                let title_galley = painter.layout_no_wrap(
                    category.short_title().to_owned(),
                    FontId::proportional(13.5),
                    title_color,
                );
                let title_pos = pos2(
                    rect.left() + 46.0,
                    rect.center().y - title_galley.size().y / 2.0,
                );
                let badge_x = title_pos.x + title_galley.size().x + 12.0;
                painter.galley(title_pos, title_galley, title_color);

                let dev_category = category == SystemCategory::DevCaches;
                let cautious = category.cautious();
                let badge_color = if cautious {
                    Color32::from_rgb(242, 190, 110)
                } else {
                    Color32::from_rgb(118, 214, 156)
                };
                let badge_galley = painter.layout_no_wrap(
                    if cautious { "ОСТОРОЖНО" } else { "БЕЗОПАСНО" }.to_owned(),
                    FontId::proportional(10.2),
                    badge_color,
                );
                let badge_rect = Rect::from_min_size(
                    pos2(badge_x, rect.center().y - 9.0),
                    vec2(badge_galley.size().x + 14.0, 18.0),
                );
                painter.rect_filled(
                    badge_rect,
                    CornerRadius::same(2),
                    if cautious {
                        Color32::from_rgb(42, 29, 17)
                    } else {
                        Color32::from_rgb(15, 38, 27)
                    },
                );
                painter.rect_stroke(
                    badge_rect,
                    CornerRadius::same(2),
                    Stroke::new(
                        1.0_f32,
                        if cautious {
                            Color32::from_rgb(122, 84, 40)
                        } else {
                            Color32::from_rgb(38, 96, 64)
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    pos2(
                        badge_rect.left() + 7.0,
                        badge_rect.center().y - badge_galley.size().y / 2.0,
                    ),
                    badge_galley,
                    badge_color,
                );

                // Справа: объём и количество файлов.
                let bytes_text = match &scan {
                    Some(scan) => format_size(scan.bytes),
                    None if busy => "…".to_owned(),
                    None => "—".to_owned(),
                };
                painter.text(
                    pos2(rect.right() - 42.0, rect.center().y - 10.0),
                    Align2::RIGHT_CENTER,
                    bytes_text,
                    FontId::proportional(18.0),
                    if selected { ACCENT_BRIGHT } else { MUTED },
                );
                let files_text = match &scan {
                    Some(scan) if dev_category => {
                        format!("кэш-файлов: {}", group_digits(scan.files))
                    }
                    Some(scan) => format!("файлов: {}", group_digits(scan.files)),
                    None => "нет данных анализа".to_owned(),
                };
                painter.text(
                    pos2(rect.right() - 42.0, rect.center().y + 11.0),
                    Align2::RIGHT_CENTER,
                    files_text,
                    FontId::proportional(11.5),
                    MUTED,
                );
                painter.text(
                    pos2(rect.right() - 18.0, rect.center().y),
                    Align2::CENTER_CENTER,
                    if expanded { "▾" } else { "▸" },
                    FontId::proportional(14.0),
                    if hovered { WHITE } else { MUTED },
                );

                if !busy && response.clicked() {
                    if let Some(pointer) = response.interact_pointer_pos() {
                        if pointer.x <= rect.left() + 42.0 {
                            toggle_selected = Some(index);
                        } else {
                            toggle_expanded = Some(index);
                        }
                    }
                }
                if hovered && !busy {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                // Пути и описание показываются только в раскрытой строке.
                if expanded {
                    Frame::new()
                        .fill(Color32::from_rgb(14, 14, 18))
                        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                        .corner_radius(CornerRadius::ZERO)
                        .inner_margin(Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                            ui.label(RichText::new(category.safety()).size(12.0).color(TEXT));
                            if category == SystemCategory::DevCaches {
                                show_dev_category_contents(
                                    ui,
                                    app,
                                    scan_snapshot.as_ref(),
                                    actions,
                                );
                            }
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("ПУТИ ОЧИСТКИ")
                                    .size(11.5)
                                    .color(MUTED)
                                    .strong(),
                            );
                            for folder in app.system.locations.folders(category) {
                                ui.label(
                                    RichText::new(format!("• {}", folder.display()))
                                        .size(11.5)
                                        .color(Color32::from_rgb(118, 118, 132)),
                                );
                            }
                            if let Some(scan) = scan.as_ref() {
                                ui.add_space(5.0);
                                if category == SystemCategory::RecycleBin {
                                    ui.label(
                                        RichText::new("Состав корзины скрыт оболочкой Windows; показан только суммарный объём.")
                                            .size(11.5)
                                            .color(MUTED),
                                    );
                                } else if scan.top_files.is_empty() {
                                    ui.label(
                                        RichText::new("Подходящих файлов не найдено.")
                                            .size(11.5)
                                            .color(MUTED),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(format!(
                                            "КРУПНЕЙШИЕ ЭЛЕМЕНТЫ ПЕРЕД ОЧИСТКОЙ ({} из {}): СНИМИТЕ ГАЛОЧКУ, ЧТОБЫ НЕ УДАЛЯТЬ",
                                            scan.top_files.len(),
                                            scan.files
                                        ))
                                        .size(11.5)
                                        .color(MUTED)
                                        .strong(),
                                    );
                                    for entry in &scan.top_files {
                                        let excluded = system::is_excluded_path(
                                            &app.system.persistent_exclusions,
                                            &entry.path,
                                        );
                                        let mut checked = !excluded
                                            && !app.system.unchecked_items.contains(&entry.path);
                                        ui.horizontal_wrapped(|ui| {
                                            let response = ui.add_enabled(
                                                !busy && !excluded,
                                                egui::Checkbox::new(&mut checked, ""),
                                            );
                                            if response.changed() {
                                                if checked {
                                                    app.system
                                                        .unchecked_items
                                                        .remove(&entry.path);
                                                } else {
                                                    app.system
                                                        .unchecked_items
                                                        .insert(entry.path.clone());
                                                }
                                            }
                                            ui.label(
                                                RichText::new(format_size(entry.bytes))
                                                    .size(12.0)
                                                    .color(ACCENT_BRIGHT)
                                                    .strong(),
                                            );
                                            ui.label(
                                                RichText::new(short_entry_path(
                                                    &entry.path,
                                                    &app.system.locations,
                                                ))
                                                .size(12.0)
                                                .color(TEXT),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !busy,
                                                    egui::Button::new(
                                                        RichText::new("Открыть").size(10.5),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                if let Err(error) =
                                                    system::reveal_in_explorer(&entry.path)
                                                {
                                                    app.system.status = Some((error, true));
                                                }
                                            }
                                            if excluded {
                                                ui.label(
                                                    RichText::new("В ИСКЛЮЧЕНИЯХ")
                                                        .size(10.5)
                                                        .color(Color32::from_rgb(242, 190, 110)),
                                                );
                                            } else if ui
                                                .add_enabled(
                                                    !busy,
                                                    egui::Button::new(
                                                        RichText::new("В исключения").size(10.5),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                app.system
                                                    .persistent_exclusions
                                                    .push(entry.path.clone());
                                                app.system
                                                    .unchecked_items
                                                    .remove(&entry.path);
                                                persist_system_cleanup(app);
                                                app.system.status = Some((
                                                    format!(
                                                        "Путь добавлен в исключения: {}",
                                                        entry.path.display()
                                                    ),
                                                    false,
                                                ));
                                            }
                                        });
                                    }
                                }
                                if scan.errors > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "Недоступно элементов: {}",
                                            scan.errors
                                        ))
                                        .size(11.5)
                                        .color(MUTED),
                                    );
                                }
                            } else {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("Запустите анализ, чтобы увидеть файлы категории.")
                                        .size(11.5)
                                        .color(MUTED),
                                );
                            }
                        });
                }
            }

            if let Some(index) = toggle_selected {
                app.system.selected[index] = !app.system.selected[index];
            }
            if let Some(index) = toggle_expanded {
                app.system.expanded[index] = !app.system.expanded[index];
            }
            ui.add_space(2.0);
        });
}

// ---------------------------------------------------------------------------
// Анимация итогов («Матрица»)
// ---------------------------------------------------------------------------

fn show_matrix_animation(
    ui: &mut Ui,
    outcome: &CleanOutcome,
    elapsed: f32,
    actions: &mut SystemUiActions,
) {
    let height = ui.available_height().max(460.0);
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let report = outcome.report;
    let stages = [
        format!("ЭТАП 01 // УДАЛЕНО ФАЙЛОВ: {}", report.freed_files),
        format!(
            "ЭТАП 02 // ОСВОБОЖДЕНО МЕСТА: {:.2} ГБ",
            report.freed_bytes as f64 / GIB
        ),
        format!(
            "ЭТАП 03 // ПРОПУЩЕНО (ЗАНЯТО ОС): {}",
            report.skipped_locked
        ),
        "ЭТАП 04 // СИСТЕМНЫЙ ТОМ C:\\ ОПТИМИЗИРОВАН".to_owned(),
    ];
    fx::paint_system_matrix(ui.painter(), rect, elapsed, outcome.seed, &stages);
    if response.clicked() {
        actions.skip_animation = true;
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.ctx().request_repaint();
}

// ---------------------------------------------------------------------------
// Аналитическая панель итогов (egui::Painter)
// ---------------------------------------------------------------------------

fn show_results_dashboard(ui: &mut Ui, outcome: &CleanOutcome, actions: &mut SystemUiActions) {
    let available_height = ui.available_height();
    let report = outcome.report;
    let rows = SystemCategory::ALL
        .iter()
        .filter(|category| report.category(**category).freed_bytes > 0)
        .count()
        .max(1);
    let chart1_h = 62.0 + rows as f32 * 32.0 + 10.0;
    let content_h = 16.0 + 46.0 + 88.0 + 16.0 + chart1_h + 14.0 + 158.0 + 12.0 + 20.0 + 14.0;

    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_system_dashboard")
        .auto_shrink([false, false])
        .max_height(available_height)
        .show(ui, |ui| {
            restore_content_visuals(ui);
            let width = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(vec2(width, content_h), Sense::hover());
            if paint_dashboard(ui, rect, outcome, chart1_h) {
                actions.back_to_list = true;
            }
        });
}

fn paint_dashboard(ui: &Ui, rect: Rect, outcome: &CleanOutcome, chart1_h: f32) -> bool {
    let p = ui.painter().clone().with_clip_rect(rect);
    p.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(12, 12, 15));
    p.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    let report = outcome.report;
    let x0 = rect.left() + 18.0;
    let x1 = rect.right() - 18.0;
    let mut y = rect.top() + 16.0;

    // Заголовок панели и кнопка возврата.
    p.rect_filled(
        Rect::from_min_size(pos2(x0, y + 4.0), vec2(3.0, 34.0)),
        CornerRadius::same(1),
        ACCENT_BRIGHT,
    );
    p.text(
        pos2(x0 + 12.0, y + 13.0),
        Align2::LEFT_CENTER,
        "ИТОГИ ОЧИСТКИ СИСТЕМНОГО ДИСКА",
        FontId::proportional(16.0),
        WHITE,
    );
    let skipped_total = report
        .skipped_locked
        .saturating_add(report.skipped_protected)
        .saturating_add(report.skipped_other);
    p.text(
        pos2(x0 + 12.0, y + 31.0),
        Align2::LEFT_CENTER,
        format!(
            "ОТЧЁТ // СИСТЕМНЫЙ ТОМ C:\\ // ФАЙЛОВ ОБРАБОТАНО: {}",
            group_digits(report.freed_files.saturating_add(skipped_total))
        ),
        FontId::proportional(11.5),
        MUTED,
    );

    let button_w = 276.0_f32.min((x1 - x0) * 0.42);
    let back_button = Rect::from_min_size(pos2(x1 - button_w, y + 2.0), vec2(button_w, 32.0));
    let back_response = ui.interact(
        back_button,
        ui.id().with("vd_system_dashboard_back"),
        Sense::click(),
    );
    let hovered = back_response.hovered();
    p.rect_filled(
        back_button,
        CornerRadius::same(2),
        if hovered {
            Color32::from_rgb(48, 21, 26)
        } else {
            Color32::from_rgb(21, 21, 26)
        },
    );
    p.rect_stroke(
        back_button,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, if hovered { ACCENT_BRIGHT } else { BORDER }),
        egui::StrokeKind::Inside,
    );
    p.rect_filled(
        Rect::from_min_size(back_button.min, vec2(2.0, back_button.height())),
        CornerRadius::ZERO,
        if hovered {
            ACCENT_BRIGHT
        } else {
            Color32::from_rgb(90, 38, 46)
        },
    );
    p.text(
        back_button.center(),
        Align2::CENTER_CENTER,
        "← ВЕРНУТЬСЯ К СПИСКУ КАТЕГОРИЙ",
        FontId::proportional(12.0),
        if hovered { WHITE } else { TEXT },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let back_clicked = back_response.clicked();
    y += 46.0;

    // Сводные KPI-карточки.
    let gap = 12.0;
    let card_w = (x1 - x0 - gap * 2.0) / 3.0;
    let card_h = 88.0;
    let freed_title = if report.trashed_bytes > 0 {
        "УБРАНО / В КОРЗИНЕ"
    } else {
        "ОСВОБОЖДЕНО"
    };
    let freed_sub = if report.trashed_bytes > 0 {
        format!(
            "В КОРЗИНУ: {} · МЕСТО ОСВОБОДИТСЯ ПОСЛЕ ЕЁ ОЧИСТКИ",
            format_size(report.trashed_bytes)
        )
    } else {
        "МЕСТО НА СИСТЕМНОМ ТОМЕ".to_owned()
    };
    let kpis = [
        (
            "УДАЛЕНО ФАЙЛОВ",
            group_digits(report.freed_files),
            "ОЧИЩЕНЫ ВЫБРАННЫЕ КАТЕГОРИИ".to_owned(),
        ),
        (freed_title, format_freed(report.freed_bytes), freed_sub),
        (
            "ПРОПУЩЕНО / ЗАЩИЩЕНО",
            group_digits(skipped_total),
            format!(
                "ЗАНЯТО ОС: {} · ЗАЩИЩЕНО: {} · ОШИБКИ: {}",
                group_digits(report.skipped_locked),
                group_digits(report.skipped_protected),
                group_digits(report.skipped_other)
            ),
        ),
    ];
    for (index, (title, value, sub)) in kpis.iter().enumerate() {
        let card = Rect::from_min_size(
            pos2(x0 + index as f32 * (card_w + gap), y),
            vec2(card_w, card_h),
        );
        p.rect_filled(card, CornerRadius::ZERO, CARD);
        p.rect_stroke(
            card,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, CARD_BORDER),
            egui::StrokeKind::Inside,
        );
        p.rect_filled(
            Rect::from_min_size(card.min, vec2(2.0, card.height())),
            CornerRadius::ZERO,
            ACCENT_BRIGHT,
        );
        p.text(
            pos2(card.left() + 16.0, card.top() + 17.0),
            Align2::LEFT_CENTER,
            *title,
            FontId::proportional(11.5),
            MUTED,
        );
        p.text(
            pos2(card.left() + 16.0, card.top() + 45.0),
            Align2::LEFT_CENTER,
            value.as_str(),
            FontId::proportional(25.0),
            WHITE,
        );
        p.text(
            pos2(card.left() + 16.0, card.top() + 72.0),
            Align2::LEFT_CENTER,
            sub.as_str(),
            FontId::proportional(10.2),
            MUTED,
        );
    }
    y += card_h + 16.0;

    // График 1: освобождённое место по категориям.
    let chart = Rect::from_min_size(pos2(x0, y), vec2(x1 - x0, chart1_h));
    p.rect_filled(chart, CornerRadius::ZERO, CARD);
    p.rect_stroke(
        chart,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    p.text(
        pos2(chart.left() + 16.0, chart.top() + 20.0),
        Align2::LEFT_CENTER,
        "ОСВОБОЖДЁННОЕ МЕСТО ПО КАТЕГОРИЯМ",
        FontId::proportional(13.5),
        WHITE,
    );
    p.text(
        pos2(chart.right() - 16.0, chart.top() + 20.0),
        Align2::RIGHT_CENTER,
        "ДОЛЯ ОТ ОБЩЕГО ОБЪЁМА ОЧИСТКИ",
        FontId::proportional(10.4),
        MUTED,
    );
    let total_freed = report.freed_bytes;
    let freed_categories: Vec<SystemCategory> = SystemCategory::ALL
        .iter()
        .copied()
        .filter(|category| report.category(*category).freed_bytes > 0)
        .collect();
    if freed_categories.is_empty() {
        p.text(
            pos2(chart.left() + 16.0, chart.top() + 58.0),
            Align2::LEFT_CENTER,
            "Ни один файл не был удалён — освобождённого места нет.",
            FontId::proportional(12.0),
            MUTED,
        );
    } else {
        let bar_x0 = chart.left() + 170.0;
        let bar_x1 = chart.right() - 158.0;
        let bar_w = (bar_x1 - bar_x0).max(40.0);
        let mut row_y = chart.top() + 52.0;
        for category in freed_categories {
            let per = report.category(category);
            let fraction = if total_freed > 0 {
                (per.freed_bytes as f64 / total_freed as f64) as f32
            } else {
                0.0
            };
            let row_mid = row_y + 14.0;
            p.text(
                pos2(chart.left() + 16.0, row_mid),
                Align2::LEFT_CENTER,
                category.short_title(),
                FontId::proportional(12.0),
                TEXT,
            );
            let track = Rect::from_min_size(pos2(bar_x0, row_mid - 6.0), vec2(bar_w, 12.0));
            p.rect_filled(track, CornerRadius::same(1), Color32::from_rgb(27, 27, 33));
            let filled_w = (bar_w * fraction.clamp(0.0, 1.0)).max(3.0).min(bar_w);
            let filled = Rect::from_min_size(track.min, vec2(filled_w, track.height()));
            p.rect_filled(
                filled,
                CornerRadius::same(1),
                Color32::from_rgb(198, 20, 30),
            );
            p.rect_filled(
                Rect::from_min_size(filled.min, vec2(filled.width(), 2.0)),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
            p.text(
                pos2(chart.right() - 82.0, row_mid),
                Align2::RIGHT_CENTER,
                format_size(per.freed_bytes),
                FontId::proportional(12.0),
                WHITE,
            );
            p.text(
                pos2(chart.right() - 16.0, row_mid),
                Align2::RIGHT_CENTER,
                format!("{:.1}%", fraction * 100.0),
                FontId::proportional(12.0),
                ACCENT_BRIGHT,
            );
            row_y += 32.0;
        }
    }
    y += chart1_h + 14.0;

    // График 2: состояние системного диска «до» и «после».
    let chart2 = Rect::from_min_size(pos2(x0, y), vec2(x1 - x0, 158.0));
    p.rect_filled(chart2, CornerRadius::ZERO, CARD);
    p.rect_stroke(
        chart2,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    p.text(
        pos2(chart2.left() + 16.0, chart2.top() + 20.0),
        Align2::LEFT_CENTER,
        "СОСТОЯНИЕ СИСТЕМНОГО ДИСКА C:\\ — ДО И ПОСЛЕ ОЧИСТКИ",
        FontId::proportional(13.5),
        WHITE,
    );

    let total = outcome.total_before.max(outcome.total_after);
    if total == 0 {
        p.text(
            pos2(chart2.left() + 16.0, chart2.top() + 64.0),
            Align2::LEFT_CENTER,
            "Нет данных о системном томе для построения шкалы.",
            FontId::proportional(12.0),
            MUTED,
        );
    } else {
        let natural_gain = outcome.free_after.saturating_sub(outcome.free_before);
        let gained = if natural_gain > 0 {
            natural_gain
        } else {
            report.freed_bytes.min(outcome.free_after)
        };
        let delta_galley = p.layout_no_wrap(
            format!("+{} СВОБОДНОГО МЕСТА", format_size(gained)),
            FontId::proportional(12.0),
            Color32::from_rgb(126, 228, 164),
        );
        let delta_rect = Rect::from_min_size(
            pos2(
                chart2.right() - 16.0 - delta_galley.size().x - 18.0,
                chart2.top() + 9.0,
            ),
            vec2(delta_galley.size().x + 18.0, 22.0),
        );
        p.rect_filled(
            delta_rect,
            CornerRadius::same(2),
            Color32::from_rgb(15, 40, 28),
        );
        p.rect_stroke(
            delta_rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, Color32::from_rgb(42, 104, 70)),
            egui::StrokeKind::Inside,
        );
        p.galley(
            pos2(
                delta_rect.left() + 9.0,
                delta_rect.center().y - delta_galley.size().y / 2.0,
            ),
            delta_galley,
            Color32::from_rgb(126, 228, 164),
        );

        let before_used = outcome.total_before.saturating_sub(outcome.free_before);
        let after_used = outcome.total_after.saturating_sub(outcome.free_after);
        let rows = [
            (
                "ДО",
                before_used,
                outcome.free_before,
                outcome.total_before,
                0_u64,
            ),
            (
                "ПОСЛЕ",
                after_used,
                outcome.free_after,
                outcome.total_after,
                gained,
            ),
        ];
        let bar_x0 = chart2.left() + 86.0;
        let bar_x1 = chart2.right() - 178.0;
        let bar_w = (bar_x1 - bar_x0).max(60.0);
        for (index, (label, used, free, row_total, gain)) in rows.iter().enumerate() {
            let denominator = (*row_total).max(1) as f64;
            let row_y = chart2.top() + 52.0 + index as f32 * 38.0;
            p.text(
                pos2(chart2.left() + 18.0, row_y + 12.0),
                Align2::LEFT_CENTER,
                *label,
                FontId::proportional(12.0),
                if index == 1 { WHITE } else { MUTED },
            );
            let track = Rect::from_min_size(pos2(bar_x0, row_y), vec2(bar_w, 24.0));
            p.rect_filled(track, CornerRadius::same(1), Color32::from_rgb(66, 66, 80));
            let free_fraction = (*free as f64 / denominator).clamp(0.0, 1.0) as f32;
            let free_w = bar_w * free_fraction;
            let free_rect = Rect::from_min_size(
                pos2(track.right() - free_w, track.top()),
                vec2(free_w, track.height()),
            );
            p.rect_filled(
                free_rect,
                CornerRadius::same(1),
                Color32::from_rgb(44, 48, 62),
            );
            if index == 1 && *gain > 0 {
                let gain_fraction = (*gain as f64 / denominator).clamp(0.0, 1.0) as f32;
                let gain_w = (bar_w * gain_fraction).min(free_w);
                let gain_rect = Rect::from_min_size(
                    pos2(free_rect.right() - gain_w, track.top()),
                    vec2(gain_w, track.height()),
                );
                p.rect_filled(
                    gain_rect.expand2(vec2(1.0, 2.0)),
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(82, 220, 138, 56),
                );
                p.rect_filled(
                    gain_rect,
                    CornerRadius::same(1),
                    Color32::from_rgb(62, 196, 122),
                );
                p.rect_filled(
                    Rect::from_min_size(gain_rect.min, vec2(gain_rect.width(), 2.0)),
                    CornerRadius::ZERO,
                    Color32::from_rgb(154, 246, 192),
                );
            }
            p.text(
                pos2(chart2.right() - 16.0, row_y + 4.0),
                Align2::RIGHT_CENTER,
                format!("СВОБОДНО: {}", format_size(*free)),
                FontId::proportional(12.0),
                if index == 1 { WHITE } else { TEXT },
            );
            p.text(
                pos2(chart2.right() - 16.0, row_y + 18.0),
                Align2::RIGHT_CENTER,
                format!("занято {}", format_size(*used)),
                FontId::proportional(10.2),
                MUTED,
            );
        }
        let legend_y = chart2.top() + 134.0;
        let mut legend_x = chart2.left() + 18.0;
        for (text, color) in [
            ("ЗАНЯТО", Color32::from_rgb(66, 66, 80)),
            ("СВОБОДНО", Color32::from_rgb(50, 56, 72)),
            ("ВЫИГРАНО", Color32::from_rgb(62, 196, 122)),
        ] {
            p.rect_filled(
                Rect::from_min_size(pos2(legend_x, legend_y - 4.5), vec2(9.0, 9.0)),
                CornerRadius::same(1),
                color,
            );
            legend_x += 14.0;
            let galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(10.6), MUTED);
            legend_x += galley.size().x + 18.0;
            p.galley(
                pos2(
                    legend_x - galley.size().x - 18.0,
                    legend_y - galley.size().y / 2.0,
                ),
                galley,
                MUTED,
            );
        }
    }
    y += 158.0 + 12.0;

    p.text(
        pos2(x0, y + 8.0),
        Align2::LEFT_CENTER,
        "ИСТОЧНИК ДАННЫХ: ФАКТИЧЕСКИЙ ОТЧЁТ ОБ ОЧИСТКЕ И СНИМКИ СВОБОДНОГО МЕСТА ТОМА ДО / ПОСЛЕ.",
        FontId::proportional(10.2),
        Color32::from_rgb(98, 98, 110),
    );
    back_clicked
}

// ---------------------------------------------------------------------------
// Форматирование
// ---------------------------------------------------------------------------

/// Освобождённый объём в МБ / ГБ с двумя знаками после запятой.
fn format_freed(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else {
        format!("{:.2} МБ", value / MIB)
    }
}

/// Число с пробелами между разрядами: 1234567 -> «1 234 567».
fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index) % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_outcome() -> CleanOutcome {
        let mut report = CleanReport {
            freed_bytes: 3 * 1024 * 1024 * 1024,
            freed_files: 1_234,
            skipped_locked: 14,
            skipped_protected: 42,
            skipped_other: 2,
            ..CleanReport::default()
        };
        report.per_category[0] = system::CategoryClean {
            freed_bytes: 2 * 1024 * 1024 * 1024,
            freed_files: 900,
            ..Default::default()
        };
        report.per_category[2] = system::CategoryClean {
            freed_bytes: 1024 * 1024 * 1024,
            freed_files: 334,
            ..Default::default()
        };
        CleanOutcome {
            report,
            free_before: 40 * 1024 * 1024 * 1024,
            total_before: 100 * 1024 * 1024 * 1024,
            free_after: 43 * 1024 * 1024 * 1024,
            total_after: 100 * 1024 * 1024 * 1024,
            started: 0.0,
            seed: 0xABCD,
        }
    }

    fn run_frame(
        ctx: &egui::Context,
        time: f64,
        mut add: impl FnMut(&mut Ui, &mut SystemUiActions),
    ) -> SystemUiActions {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 850.0))),
            time: Some(time),
            ..egui::RawInput::default()
        };
        let mut actions = SystemUiActions::default();
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| add(ui, &mut actions));
        });
        actions
    }

    #[test]
    fn matrix_stages_and_dashboard_render_without_panics() {
        let outcome = sample_outcome();
        for step in 0..=28 {
            let elapsed = step as f32 / 10.0;
            let ctx = egui::Context::default();
            let actions = run_frame(&ctx, elapsed as f64, |ui, actions| {
                if elapsed < fx::SYSTEM_RESULTS_SECONDS {
                    show_matrix_animation(ui, &outcome, elapsed, actions);
                } else {
                    show_results_dashboard(ui, &outcome, actions);
                }
            });
            assert!(!actions.skip_animation);
            assert!(!actions.back_to_list);
        }
    }

    #[test]
    fn empty_report_dashboard_renders() {
        let outcome = CleanOutcome {
            report: CleanReport::default(),
            free_before: 0,
            total_before: 0,
            free_after: 0,
            total_after: 0,
            started: 0.0,
            seed: 1,
        };
        let ctx = egui::Context::default();
        let actions = run_frame(&ctx, 0.0, |ui, actions| {
            show_results_dashboard(ui, &outcome, actions);
        });
        assert!(!actions.back_to_list);
    }

    #[test]
    fn appdata_workspace_renders_results_inspector_and_undo() {
        let ctx = egui::Context::default();
        let mut app = crate::gui::tests::empty_test_app();
        app.active_tab = AppTab::System;
        app.system.appdata_active = true;
        let path = PathBuf::from(r"C:\Users\User\AppData\Local\OldVendorData");
        let mut scan = system::AppDataScan {
            scanned_dirs: 3,
            skipped_protected: 2,
            skipped_installed: 1,
            ..system::AppDataScan::default()
        };
        scan.folders.push(system::OrphanFolder {
            path: path.clone(),
            scope: system::AppDataScope::Local,
            bytes: 2_000_000_000,
            files: 500,
            last_activity: Some(SystemTime::now() - std::time::Duration::from_secs(300 * 86_400)),
            age_days: 300,
            reason: "Кандидат в карантин (без удаления).".to_string(),
        });
        app.system.appdata_scan = Some(scan);
        app.system.appdata_selected.insert(path.clone());
        app.system.appdata_inspected = Some(path);
        app.system.appdata_undo_available = true;

        for time in [0.05, 0.4, 0.9] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1700.0, 1200.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                system_gui::show_appdata_workspace(&mut app, ctx);
            });
        }
        assert!(!app.system.is_busy());
        assert_eq!(app.system.appdata_selected.len(), 1);
    }

    #[test]
    fn system_tab_defaults_require_explicit_confirmation_for_risky_categories() {
        let state = SystemTabState::new();
        assert_eq!(state.selected.len(), SystemCategory::ALL.len());
        assert_eq!(state.expanded.len(), SystemCategory::ALL.len());
        assert!(!state.selected[SystemCategory::DevCaches.index()]);
        assert!(!state.selected[SystemCategory::GpuInstallers.index()]);
        assert!(!state.selected[SystemCategory::RecycleBin.index()]);
        for category in [
            SystemCategory::Temp,
            SystemCategory::GpuCache,
            SystemCategory::Thumbnails,
            SystemCategory::ErrorDumps,
            SystemCategory::WerReports,
            SystemCategory::DeliveryOptimization,
            SystemCategory::OldWindowsLogs,
            SystemCategory::InstallerCaches,
        ] {
            assert!(state.selected[category.index()], "{category:?}");
        }
        assert!(!state.selected[SystemCategory::WindowsUpdate.index()]);
        assert!(state.dev_choices.is_empty());
    }

    #[test]
    fn dev_candidates_and_preview_render_and_new_scan_unchecks_everything() {
        let ctx = egui::Context::default();
        let mut app = crate::gui::tests::empty_test_app();
        app.active_tab = AppTab::System;
        let mut scan = SystemScan {
            free_bytes: 50_000_000_000,
            total_bytes: 100_000_000_000,
            ..SystemScan::default()
        };
        scan.categories[SystemCategory::DevCaches.index()] = system::CategoryScan {
            files: 3,
            bytes: 1_500_000,
            ..Default::default()
        };
        let candidate_path = PathBuf::from(r"C:\dev\app\node_modules");
        scan.dev_build_candidates.push(DevBuildCandidate {
            path: candidate_path.clone(),
            root: PathBuf::from(r"C:\dev"),
            kind: system::DevBuildKind::NodeModules,
            bytes: 5_000_000,
            files: 1_234,
            last_activity: Some(SystemTime::now() - std::time::Duration::from_secs(200 * 86_400)),
            default_selected: false,
        });
        scan.orphan_preview.push(system::OrphanFolder {
            path: PathBuf::from(r"C:\Users\User\AppData\Local\OldVendorData"),
            scope: system::AppDataScope::Local,
            bytes: 2_000_000_000,
            files: 500,
            last_activity: Some(SystemTime::now() - std::time::Duration::from_secs(300 * 86_400)),
            age_days: 300,
            reason: "Только предпросмотр; приложение не удаляет.".to_string(),
        });
        scan.orphan_preview_scanned = true;
        app.system.locations.dev_roots = vec![PathBuf::from(r"C:\dev")];
        system_gui::handle_scan_finished(&mut app, scan);
        app.system.expanded[SystemCategory::DevCaches.index()] = true;
        app.system.selected[SystemCategory::DevCaches.index()] = true;
        assert!(app.system.dev_choices.is_empty());
        app.system.dev_choices.insert(candidate_path.clone());
        app.system.confirm_open = true;

        for time in [0.05, 0.4, 0.9] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1700.0, 1200.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                system_gui::show_system_workspace(&mut app, ctx);
            });
        }
        assert!(!app.system.is_busy());
        assert!(app.system.dev_choices.contains(&candidate_path));

        // Новый результат анализа всегда снимает поштучные отметки.
        let mut fresh = SystemScan::default();
        fresh.categories[SystemCategory::DevCaches.index()].bytes = 10;
        system_gui::handle_scan_finished(&mut app, fresh);
        assert!(app.system.dev_choices.is_empty());
    }
}
