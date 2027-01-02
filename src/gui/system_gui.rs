//! Вкладка «СИСТЕМА»: безопасная очистка перечисленных кэшей и временных
//! файлов системного диска, защита данных браузеров, кинематографичная
//! анимация итогов и аналитическая панель результатов.

use super::*;
use crate::disk_health::{
    ContentCategory, DiagnosticAction, DiagnosticAlert, DiskMonitorState, DriveContentUsage,
    DriveTelemetry, HISTORY_LEN, MediaKind, Severity, SmartHealth, VolumeTelemetry,
};
use crate::system::{
    self, AgeFilter, CleanOptions, CleanReport, DevBuildCandidate, SystemCategory, SystemLocations,
    SystemScan, SystemScanOptions,
};
use egui::Pos2;
use std::collections::HashSet;
use std::time::SystemTime;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;

/// Компактные бейджи `СКРЫТЫЙ` / `READ-ONLY` для элементов всех подвкладок
/// «Очистки системы». Атрибуты берутся из кэша фонового сканирования, поэтому
/// отрисовка не выполняет файловый ввод-вывод.
pub(super) fn attribute_badges(ui: &mut Ui, path: &Path) {
    let attributes = system::cached_entry_attributes(path);
    if !attributes.hidden && !attributes.readonly {
        return;
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
        if attributes.hidden {
            attribute_badge(ui, "СКРЫТЫЙ", MUTED);
        }
        if attributes.readonly {
            attribute_badge(ui, "READ-ONLY", ACCENT_BRIGHT);
        }
    });
}

fn attribute_badge(ui: &mut Ui, label: &str, color: Color32) {
    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(10.0).color(color).strong());
        });
}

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
    /// Открыта ли подвкладка «МОНИТОР СИСТЕМЫ» вместо остальных системных.
    pub(super) monitor_active: bool,
    /// Развёрнута ли панель «ДИАГНОСТИКА И ПРЕДУПРЕЖДЕНИЯ» под сеткой
    /// накопителей. По умолчанию свёрнута в одну кликабельную строку.
    pub(super) monitor_diagnostics_expanded: bool,
    /// Сглаженные значения стрелок верхних HUD-датчиков (0…100). Каждый кадр
    /// догоняют целевые показатели CPU / RAM / суммарного заполнения дисков.
    pub(super) monitor_anim_cpu: f32,
    pub(super) monitor_anim_ram: f32,
    pub(super) monitor_anim_storage: f32,
    /// Время предыдущего кадра для frame-rate-independent интерполяции.
    monitor_anim_time: Option<f64>,
    /// Живая телеметрия аппаратного монитора и фоновый SMART-воркер.
    pub(super) monitor: DiskMonitorState,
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
    /// Текущий этап фоновой очистки, обновляемый рабочим потоком.
    pub(super) clean_progress: Option<Arc<std::sync::Mutex<String>>>,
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
    /// Прогресс переноса в карантин: (начато, перенесено, всего).
    pub(super) appdata_move_processed: usize,
    pub(super) appdata_move_moved: usize,
    pub(super) appdata_move_total: usize,
    pub(super) appdata_move_current: String,
    pub(super) appdata_move_started: Option<f64>,
    /// Фоновая отправка содержимого карантина в корзину.
    pub(super) appdata_cleaning: bool,
    /// Открыто предупреждающее окно «ОЧИСТИТЬ КАРАНТИН».
    pub(super) appdata_cleanup_open: bool,
    /// Сводка карантина для кнопки очистки и модального окна.
    pub(super) appdata_quarantine_folders: usize,
    pub(super) appdata_quarantine_bytes: u64,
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
        let quarantine_stats = system::appdata_quarantine_stats(&locations);
        Self {
            locations,
            appdata_active: false,
            monitor_active: false,
            monitor_diagnostics_expanded: false,
            monitor_anim_cpu: 0.0,
            monitor_anim_ram: 0.0,
            monitor_anim_storage: 0.0,
            monitor_anim_time: None,
            monitor: DiskMonitorState::new(),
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
            clean_progress: None,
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
            appdata_move_processed: 0,
            appdata_move_moved: 0,
            appdata_move_total: 0,
            appdata_move_current: String::new(),
            appdata_move_started: None,
            appdata_cleaning: false,
            appdata_cleanup_open: false,
            appdata_quarantine_folders: quarantine_stats.folders,
            appdata_quarantine_bytes: quarantine_stats.bytes,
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
            || self.appdata_cleaning
    }

    pub(super) fn is_cancelling(&self) -> bool {
        cancel_flag_set(&self.cancel)
            || (self.is_appdata_busy() && cancel_flag_set(&self.appdata_cancel))
    }

    pub(super) fn is_appdata_busy(&self) -> bool {
        self.appdata_scanning
            || self.appdata_moving
            || self.appdata_undoing
            || self.appdata_cleaning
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
            } else if self.appdata_cleaning {
                "Очистка карантина…".to_string()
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
    start_cleanup: bool,
    close_cleanup: bool,
    cancel_task: bool,
    refresh_locations: bool,
    open_selected: Option<PathBuf>,
    open_folder: Option<PathBuf>,
    open_quarantine: bool,
}

const APPDATA_LOCAL_TOOLTIP: &str = "Local (%LOCALAPPDATA%): локальные кэши программ и игр, временные шейдеры, логи и распакованные апдейтеры этого ПК. Обычно занимают больше всего места и безопаснее всего для очистки.";
const APPDATA_ROAMING_TOOLTIP: &str = "Roaming (%APPDATA%): пользовательские профили, настройки приложений и сохранения игр. Перед отправкой в карантин проверьте, не нужны ли старые сохранения.";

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
    app.system.clean_progress = None;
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
    if freed_bytes > 0
        || freed_files > 0
        || report.hibernation.succeeded()
        || report.component_cleanup.succeeded()
    {
        let mut action = "Очистка мусора и системных файлов".to_string();
        if report.hibernation.succeeded() {
            action.push_str(" · гибернация отключена");
        }
        if report.component_cleanup.succeeded() {
            action.push_str(" · Component Store");
        }
        app.audit_log = crate::audit_log::record(
            crate::audit_log::AuditKind::Freed,
            "ОЧИСТКА СИСТЕМЫ",
            &action,
            freed_files,
            freed_bytes,
        );
    }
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
    let hibernation_note = match report.hibernation {
        system::SystemCommandOutcome::NotRequested => "",
        system::SystemCommandOutcome::Succeeded => " Гибернация отключена: hiberfil.sys удалён.",
        system::SystemCommandOutcome::AdminRequired => {
            " Гибернация не отключена: Требуются права Администратора."
        }
        system::SystemCommandOutcome::Failed => " Не удалось отключить гибернацию (powercfg).",
    };
    let component_note = match report.component_cleanup {
        system::SystemCommandOutcome::NotRequested => "",
        system::SystemCommandOutcome::Succeeded => " Устаревшие компоненты Windows очищены (DISM).",
        system::SystemCommandOutcome::AdminRequired => {
            " Очистка компонентов Windows (DISM) не выполнена: Требуются права Администратора."
        }
        system::SystemCommandOutcome::Failed => {
            " Очистка компонентов Windows (DISM) завершилась с ошибкой."
        }
    };
    let text = format!(
        "Очистка завершена: убрано с исходного места {} (файлов: {}); пропущено занятых системой: {}; защищено фильтром браузеров: {}; прочих ошибок: {}.{trash_note}{restore_note}{hibernation_note}{component_note}",
        format_size(report.freed_bytes),
        report.freed_files,
        report.skipped_locked,
        report.skipped_protected,
        report.skipped_other
    );
    let command_failed = report.hibernation.failed()
        || report.hibernation.admin_required()
        || report.component_cleanup.failed()
        || report.component_cleanup.admin_required();
    let warning = report.skipped_locked > 0 || report.skipped_other > 0 || command_failed;
    let command_succeeded = report.hibernation.succeeded() || report.component_cleanup.succeeded();
    app.system.status = Some((text.clone(), warning));
    app.set_status(text, warning);
    app.play_sound(
        if warning || (report.freed_files == 0 && report.trashed_bytes == 0 && !command_succeeded) {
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
    let progress = Arc::new(std::sync::Mutex::new(
        "Очистка выбранных категорий…".to_string(),
    ));
    app.system.clean_progress = Some(progress.clone());
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = system::clean_selected_with_options_and_progress(
            &locations,
            &selected,
            &options,
            cancel,
            &|stage| {
                if let Ok(mut text) = progress.lock() {
                    *text = stage.to_string();
                }
                ctx.request_repaint();
            },
        );
        let _ = tx.send(UiMessage::SystemCleanFinished(Box::new(report)));
        ctx.request_repaint();
    });
}

/// Перечитывает сводку карантина (папки/объём) после фоновых операций.
fn refresh_appdata_quarantine_state(app: &mut VideoDupesApp) {
    let stats = system::appdata_quarantine_stats(&app.system.locations);
    app.system.appdata_quarantine_folders = stats.folders;
    app.system.appdata_quarantine_bytes = stats.bytes;
    app.system.appdata_undo_available = system::appdata_quarantine_available(&app.system.locations);
}

pub(super) fn handle_appdata_scan_finished(
    app: &mut VideoDupesApp,
    scan: system::AppDataScan,
) -> bool {
    app.system.appdata_scanning = false;
    let _ = app.system.appdata_cancel.take();
    refresh_appdata_quarantine_state(app);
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
    app.system.appdata_move_started = None;
    app.system.appdata_move_current.clear();
    refresh_appdata_quarantine_state(app);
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
    if report.moved > 0 {
        app.audit_log = crate::audit_log::record(
            crate::audit_log::AuditKind::Notice,
            "ОЧИСТКА СИСТЕМЫ",
            &format!("AppData: в карантин перенесено папок {}", report.moved),
            report.files,
            report.bytes,
        );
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
    refresh_appdata_quarantine_state(app);
    if report.restored > 0 {
        app.system.appdata_scan = None;
        app.system.appdata_selected.clear();
        app.system.appdata_inspected = None;
    }
    if report.restored > 0 {
        app.audit_log = crate::audit_log::record(
            crate::audit_log::AuditKind::Notice,
            "ОЧИСТКА СИСТЕМЫ",
            "AppData: восстановлено из карантина",
            report.restored as u64,
            report.restored_bytes,
        );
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

pub(super) fn handle_appdata_cleanup_finished(
    app: &mut VideoDupesApp,
    report: system::AppDataQuarantineCleanReport,
    ctx: &egui::Context,
) {
    app.system.appdata_cleaning = false;
    app.system.appdata_cleanup_open = false;
    refresh_appdata_quarantine_state(app);
    if report.trashed > 0 || report.bytes > 0 {
        app.audit_log = crate::audit_log::record(
            crate::audit_log::AuditKind::Freed,
            "ОЧИСТКА СИСТЕМЫ",
            "Очистка карантина AppData (в Корзину)",
            report.trashed as u64,
            report.bytes,
        );
    }
    let mut message = format!(
        "Отправлено в корзину папок карантина: {} ({}); пропущено: {}.",
        report.trashed,
        format_size(report.bytes),
        report.skipped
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
    app.system.appdata_move_processed = 0;
    app.system.appdata_move_moved = 0;
    app.system.appdata_move_total = requests.len();
    app.system.appdata_move_current.clear();
    app.system.appdata_move_started = Some(ctx.input(|input| input.time));
    app.system.appdata_status = Some((
        "Перенос отмеченных папок в %LOCALAPPDATA%\\VOID_CLEANER\\_VOID_APPDATA_QUARANTINE…"
            .to_string(),
        false,
    ));
    let cancel = Arc::new(AtomicBool::new(false));
    app.system.appdata_cancel = Some(cancel.clone());
    let locations = app.system.locations.clone();
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    let progress_tx = tx.clone();
    let progress_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut progress = |processed: usize, moved: usize, total: usize, current: &str| {
            let _ = progress_tx.send(UiMessage::AppDataQuarantineProgress {
                processed,
                moved,
                total,
                current: current.to_string(),
            });
            progress_ctx.request_repaint();
        };
        let report = system::quarantine_appdata_folders_with_progress(
            &locations,
            &requests,
            cancel,
            &mut progress,
        );
        let _ = tx.send(UiMessage::AppDataQuarantineFinished(Box::new(report)));
        ctx.request_repaint();
    });
}

fn start_appdata_cleanup(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.system.is_busy() || app.system.appdata_quarantine_folders == 0 {
        return;
    }
    app.system.appdata_cleaning = true;
    app.system.appdata_status = Some((
        "Отправка папок карантина в корзину Windows…".to_string(),
        false,
    ));
    let locations = app.system.locations.clone();
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = system::clean_appdata_quarantine(&locations);
        let _ = tx.send(UiMessage::AppDataCleanupFinished(Box::new(report)));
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
                || app.system.appdata_cleaning
            {
                show_appdata_progress(ui, app, &mut actions);
                ui.add_space(10.0);
            }
            let scanning = app.system.appdata_scanning;
            if let Some(scan) = app.system.appdata_scan.clone() {
                show_appdata_list(ui, app, &scan, &mut actions);
            } else if !scanning
                && !app.system.appdata_moving
                && !app.system.appdata_undoing
                && !app.system.appdata_cleaning
            {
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

    if app.system.appdata_cleanup_open {
        show_appdata_cleanup_modal(app, ctx, &mut actions);
    }
    if actions.close_cleanup {
        app.system.appdata_cleanup_open = false;
    }
    if actions.refresh_locations {
        let mut refreshed = SystemLocations::detect();
        refreshed.dev_roots = std::mem::take(&mut app.system.locations.dev_roots);
        app.system.locations = refreshed;
        app.system.appdata_scan = None;
        app.system.appdata_selected.clear();
        app.system.appdata_inspected = None;
        refresh_appdata_quarantine_state(app);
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
    if actions.start_cleanup {
        start_appdata_cleanup(app, ctx);
    }
    if actions.open_quarantine {
        actions.open_folder = Some(system::appdata_quarantine_open_root(&app.system.locations));
    }
    if let Some(path) = actions.open_selected.take() {
        if let Err(error) = open_in_explorer(&path) {
            let message = format!("Не удалось открыть папку в Проводнике: {error}");
            app.system.appdata_status = Some((message.clone(), true));
            app.set_status(message, true);
        }
    }
    if let Some(path) = actions.open_folder.take() {
        if let Err(error) = open_in_explorer(&path) {
            let message = format!("Не удалось открыть папку в Проводнике: {error}");
            app.system.appdata_status = Some((message.clone(), true));
            app.set_status(message, true);
        }
    }
}

/// Открывает именно указанную папку (без выделения родителя) в Проводнике.
#[cfg(windows)]
fn open_in_explorer(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // `canonicalize()` добавляет префикс `\\?\`, который ShellExecuteW и
    // cmd/start могут отвергать. Снимаем его.
    let text = path.to_string_lossy();
    let clean = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(rest)
    } else {
        path.to_path_buf()
    };
    // Если передан файл — берём его родителя; если путь уже не существует —
    // поднимаемся до ближайшего существующего каталога.
    let mut target = clean.clone();
    if std::fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_dir()) {
        if let Some(parent) = target.parent() {
            target = parent.to_path_buf();
        }
    }
    while !target.is_dir() {
        match target.parent() {
            Some(parent) if parent != target.as_path() => target = parent.to_path_buf(),
            _ => break,
        }
    }
    if !target.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "папка не найдена: {} (исходный путь: {})",
                target.display(),
                path.display()
            ),
        ));
    }

    let path_wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let verb_wide: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: строки нуль-терминированы и живут до конца вызова. COM
    // инициализируется в STA, как требует документация ShellExecuteW;
    // CoUninitialize вызывается только при успешной инициализации.
    let init = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb_wide.as_ptr(),
            path_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if init >= 0 {
        unsafe { CoUninitialize() };
    }
    // Значение > 32 — успех; иначе это код ошибки оболочки.
    if result as isize > 32 {
        return Ok(());
    }

    // Надёжный запасной путь: `cmd /C start "" "папка"` открывает каталог в
    // Проводнике. Важно: rundll32 url.dll,FileProtocolHandler с сырым путём
    // молча завершается, не открывая ничего, поэтому он больше не используется.
    let clean_text = target.to_string_lossy().into_owned();
    match std::process::Command::new("cmd.exe")
        .args(["/C", "start", "", &clean_text])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(error) => Err(std::io::Error::new(
            error.kind(),
            format!(
                "ShellExecuteW вернул код {}; cmd /C start не запустился ({error}); путь: {}",
                result as isize, clean_text
            ),
        )),
    }
}

#[cfg(not(windows))]
fn open_in_explorer(path: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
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
            // Резерв под полосу прокрутки, чтобы карточки не пересекали её.
            ui.set_width((ui.available_width() - 10.0).max(120.0));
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
                            .color(Color32::from_rgb(185, 190, 205)),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("Ничего не удаляется безвозвратно: только перенос в %LOCALAPPDATA%\\VOID_CLEANER\\_VOID_APPDATA_QUARANTINE с откатом.")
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
                        Color32::from_rgb(225, 42, 58)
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
    let now = ui.input(|input| input.time);
    let cancelling = app.system.is_cancelling();
    let (done, total) = app.system.appdata_progress;
    let title = if app.system.appdata_moving {
        "ПЕРЕНОС В КАРАНТИН"
    } else if app.system.appdata_undoing {
        "ВОССТАНОВЛЕНИЕ ИЗ КАРАНТИНА"
    } else if app.system.appdata_cleaning {
        "ОЧИСТКА КАРАНТИНА"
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
    } else if app.system.appdata_cleaning {
        "Безопасная отправка папок карантина в корзину Windows (FOF_ALLOWUNDO).".to_string()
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
                if !app.system.appdata_undoing && !app.system.appdata_cleaning {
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
            } else if app.system.appdata_moving {
                ui.add_space(6.0);
                let processed = app.system.appdata_move_processed;
                let moved = app.system.appdata_move_moved;
                let total = app.system.appdata_move_total;
                let fraction = if total > 0 {
                    (processed as f32 / total as f32).clamp(0.0, 1.0)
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
                    Color32::from_rgb(235, 24, 42),
                );
                if !app.system.appdata_move_current.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Текущая папка: {}",
                            app.system.appdata_move_current
                        ))
                        .size(11.0)
                        .color(TEXT),
                    );
                }
                ui.add_space(2.0);
                let elapsed = app
                    .system
                    .appdata_move_started
                    .map(|started| (now - started).max(0.0))
                    .unwrap_or(0.0);
                let remaining = total.saturating_sub(processed);
                let eta_text = if total > 0 && processed > 0 && elapsed > 0.0 {
                    let seconds = (elapsed / processed as f64 * remaining as f64).ceil() as u64;
                    format!("Осталось: ~{seconds} сек")
                } else {
                    "Осталось: оценка…".to_string()
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Перенесено: {moved} из {total}"))
                            .size(11.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(eta_text).size(11.5).color(TEXT));
                    });
                });
            } else if app.system.appdata_undoing || app.system.appdata_cleaning {
                ui.add_space(6.0);
                ui.add(egui::Spinner::new().size(14.0));
            }
        });
}

fn show_appdata_cleanup_modal(
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    actions: &mut AppDataUiActions,
) {
    let modal = egui::Modal::new(egui::Id::new("vd_appdata_cleanup_confirm"))
        .frame(
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, ACCENT_BRIGHT))
                .corner_radius(CornerRadius::ZERO)
                .inner_margin(Margin::symmetric(20, 16)),
        )
        .backdrop_color(Color32::from_black_alpha(210));
    let response = modal.show(ctx, |ui| {
        ui.set_width(680.0);
        ui.label(
            RichText::new("ВНИМАНИЕ: ОЧИСТКА КАРАНТИНА APPDATA")
                .size(17.0)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        ui.add_space(5.0);
        ui.label(
            RichText::new("Перед удалением настоятельно рекомендуется вручную открыть папку карантина и проверить её содержимое, чтобы убедиться, что в ней не остались нужные сохранения игр, профили или настройки программ.")
                .size(12.8)
                .color(TEXT),
        );
        ui.add_space(7.0);
        ui.label(
            RichText::new(format!(
                "Папок в карантине: {} · Объём: {}",
                app.system.appdata_quarantine_folders,
                format_size(app.system.appdata_quarantine_bytes)
            ))
            .size(12.8)
            .color(ACCENT_BRIGHT)
            .strong(),
        );
        ui.label(
            RichText::new(
                system::appdata_quarantine_open_root(&app.system.locations)
                    .display()
                    .to_string(),
            )
            .size(10.8)
            .color(MUTED),
        );
        ui.add_space(5.0);
        ui.label(
            RichText::new("Папки будут перемещены в корзину Windows (FOF_ALLOWUNDO), а не удалены безвозвратно. При необходимости их можно восстановить из корзины.")
                .size(12.0)
                .color(Color32::from_rgb(185, 190, 205)),
        );
        ui.add_space(10.0);
        draw_hrule(ui);
        ui.add_space(8.0);
        if app.system.appdata_cleaning {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("ОТПРАВКА В КОРЗИНУ…")
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
            });
        } else {
            ui.horizontal(|ui| {
                if outline_button(ui, "ОТМЕНА").clicked() {
                    actions.close_cleanup = true;
                }
                if outline_button(ui, "ОТКРЫТЬ ПАПКУ КАРАНТИНА").clicked() {
                    actions.open_quarantine = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if cut_button_sized(
                        ui,
                        "УДАЛИТЬ В КОРЗИНУ",
                        Some(220.0),
                        Color32::from_rgb(168, 24, 32),
                        WHITE,
                        true,
                        true,
                    )
                    .clicked()
                    {
                        actions.start_cleanup = true;
                    }
                });
            });
        }
    });
    if response.should_close() && !app.system.appdata_cleaning {
        actions.close_cleanup = true;
    }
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

/// Тёмная кнопка с crimson-рамкой для панели массового выбора.
fn appdata_toolbar_button(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    let width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), WHITE)
        .size()
        .x
        + 22.0;
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, 26.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        Color32::from_rgb(20, 17, 21)
    } else if hovered {
        Color32::from_rgb(92, 20, 28)
    } else {
        Color32::from_rgb(26, 17, 22)
    };
    let stroke = if !enabled {
        Color32::from_rgb(54, 32, 38)
    } else if hovered {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(0x8E, 0x18, 0x24)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.0),
        if enabled { WHITE } else { MUTED },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Компактная кнопка «ПАПКА» справа в строке результата.
fn appdata_folder_button(ui: &mut Ui, enabled: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(62.0, 22.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hovered = enabled && response.hovered();
    let fill = if hovered {
        Color32::from_rgb(104, 22, 31)
    } else {
        Color32::from_rgb(30, 17, 22)
    };
    let stroke = if hovered {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(0x8E, 0x18, 0x24)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        "ПАПКА",
        FontId::proportional(10.0),
        if enabled { WHITE } else { MUTED },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Тонкий скроллбар результатов в тёмно-бордовых тонах (вместо светлого).
fn style_appdata_results_scroll(ui: &mut Ui) {
    style_thin_scroll(ui);
    let mut style = (**ui.style()).clone();
    let idle = Color32::from_rgb(0x5A, 0x14, 0x1D);
    let hot = Color32::from_rgb(0x8C, 0x1E, 0x2B);
    style.visuals.widgets.inactive.bg_fill = idle;
    style.visuals.widgets.inactive.weak_bg_fill = idle;
    style.visuals.widgets.inactive.bg_stroke =
        Stroke::new(1.0_f32, Color32::from_rgb(0x7A, 0x1C, 0x27));
    style.visuals.widgets.hovered.bg_fill = hot;
    style.visuals.widgets.hovered.weak_bg_fill = hot;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    style.visuals.widgets.active.bg_fill = hot;
    style.visuals.widgets.active.weak_bg_fill = hot;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    style.visuals.widgets.open.bg_fill = idle;
    style.visuals.widgets.open.weak_bg_fill = idle;
    ui.set_style(style);
}

fn show_appdata_list(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    scan: &system::AppDataScan,
    actions: &mut AppDataUiActions,
) {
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
            // Массовый выбор: кнопки над списком, каждая с тёмно-бордовой
            // рамкой и светлым hover-состоянием.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                if appdata_toolbar_button(ui, "ВЫБРАТЬ ВСЁ", !busy).clicked() {
                    app.system.appdata_selected =
                        scan.folders.iter().map(|folder| folder.path.clone()).collect();
                }
                if appdata_toolbar_button(ui, "СНЯТЬ ВСЁ", !busy).clicked() {
                    app.system.appdata_selected.clear();
                }
                if appdata_toolbar_button(ui, "ВЫБРАТЬ LOCAL", !busy)
                    .on_hover_text(APPDATA_LOCAL_TOOLTIP)
                    .clicked()
                {
                    for folder in &scan.folders {
                        if matches!(folder.scope, system::AppDataScope::Local) {
                            app.system.appdata_selected.insert(folder.path.clone());
                        }
                    }
                }
                if appdata_toolbar_button(ui, "ВЫБРАТЬ ROAMING", !busy)
                    .on_hover_text(APPDATA_ROAMING_TOOLTIP)
                    .clicked()
                {
                    for folder in &scan.folders {
                        if matches!(folder.scope, system::AppDataScope::Roaming) {
                            app.system.appdata_selected.insert(folder.path.clone());
                        }
                    }
                }
            });
            ui.add_space(5.0);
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
                        RichText::new("ПРОВОДНИК")
                            .size(10.5)
                            .color(INSPECTOR_LABEL)
                            .strong(),
                    );
                    ui.add_space(8.0);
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
            ui.scope(|ui| {
                style_appdata_results_scroll(ui);
                egui::ScrollArea::vertical()
                    .id_salt("vd_appdata_results")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        ui.set_width(ui.available_width());
                        // Резерв 14 px справа: скроллбар не перекрывает рамки
                        // строк и правое выравнивание размеров.
                        let rows_width = (ui.available_width() - 14.0).max(120.0);
                        ui.scope(|ui| {
                            ui.set_width(rows_width);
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
                                    let name_width = (ui.available_width() - 300.0).max(72.0);
                                    let name_response = ui
                                        .add_sized(
                                            [name_width, 20.0],
                                            egui::Label::new(
                                                RichText::new(name.clone())
                                                    .size(12.5)
                                                    .color(if inspected { WHITE } else { TEXT })
                                                    .strong(),
                                            )
                                            .truncate()
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_text(folder.reason.clone());
                                    if name_response.clicked() {
                                        app.system.appdata_inspected = Some(path.clone());
                                    }
                                    if name_response.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    attribute_badges(ui, &path);
                                    let (scope_color, scope_fill, scope_tooltip) = match folder.scope {
                                        system::AppDataScope::Local => (
                                            Color32::from_rgb(225, 52, 68),
                                            Color32::from_rgb(42, 11, 16),
                                            APPDATA_LOCAL_TOOLTIP,
                                        ),
                                        system::AppDataScope::Roaming => (
                                            Color32::from_rgb(165, 180, 205),
                                            Color32::from_rgb(26, 31, 43),
                                            APPDATA_ROAMING_TOOLTIP,
                                        ),
                                    };
                                    // Бейдж области — самостоятельный
                                    // интерактивный элемент с Sense::hover():
                                    // его подсказка не перекрывается строкой.
                                    let (badge_rect, badge_response) = ui.allocate_exact_size(
                                        vec2(58.0, 20.0),
                                        Sense::hover(),
                                    );
                                    let badge_painter = ui.painter();
                                    badge_painter.rect_filled(
                                        badge_rect,
                                        CornerRadius::same(2),
                                        scope_fill,
                                    );
                                    badge_painter.rect_stroke(
                                        badge_rect,
                                        CornerRadius::same(2),
                                        Stroke::new(1.0_f32, scope_color.gamma_multiply(0.45)),
                                        egui::StrokeKind::Inside,
                                    );
                                    badge_painter.text(
                                        badge_rect.center(),
                                        Align2::CENTER_CENTER,
                                        folder.scope.label(),
                                        FontId::proportional(10.5),
                                        scope_color,
                                    );
                                    let _ = badge_response.on_hover_text(scope_tooltip);
                                    ui.add_sized(
                                        [56.0, 20.0],
                                        egui::Label::new(
                                            RichText::new(format!("{} дн.", folder.age_days))
                                                .size(11.5)
                                                .color(Color32::from_rgb(185, 190, 205)),
                                        ),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if appdata_folder_button(ui, !busy)
                                            .on_hover_text(
                                                "Открыть эту папку в Проводнике Windows",
                                            )
                                            .clicked()
                                        {
                                            actions.open_folder = Some(path.clone());
                                        }
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(format_size(folder.bytes))
                                                .size(12.5)
                                                .color(ACCENT_BRIGHT)
                                                .strong(),
                                        );
                                    });
                                });
                            });
                            }
                        });
                    });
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
            if app.system.appdata_quarantine_folders > 0 {
                ui.add_space(4.0);
                if cut_button_sized(
                    ui,
                    "ОЧИСТИТЬ КАРАНТИН",
                    Some(210.0),
                    Color32::from_rgb(48, 20, 26),
                    WHITE,
                    false,
                    !busy,
                )
                .on_hover_text(
                    "Открыть предупреждение и отправить папки карантина в корзину Windows",
                )
                .clicked()
                {
                    app.system.appdata_cleanup_open = true;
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
    ui.add(
        egui::Label::new(
            RichText::new(value)
                .size(11.5)
                .color(Color32::from_rgb(185, 190, 205)),
        )
        .wrap(),
    );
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
                        attribute_badges(ui, &folder.path);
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
                        .color(Color32::from_rgb(185, 190, 205)),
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
                        .color(Color32::from_rgb(185, 190, 205)),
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
                        .color(Color32::from_rgb(225, 42, 58))
                        .strong(),
                );
                ui.label(
                    RichText::new("Файлы будут удалены безвозвратно, минуя корзину Windows.")
                        .size(12.0)
                        .color(Color32::from_rgb(185, 190, 205)),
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
                // Резерв под полосу прокрутки: содержимое уже на 10 px, поэтому
                // ползунок остаётся в собственном правом канале.
                let content_width = (inner.x - 10.0).max(80.0);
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
                            ui.set_width(content_width);
                            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                            volume_card(ui, app);
                            ui.add_space(10.0);
                            if admin_card(ui, system::is_elevated(), content_width) {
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
                                age_filter_selector(ui, app.system.age_filter, content_width, busy)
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
                                content_width,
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
                                        Color32::from_rgb(225, 42, 58)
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
        .fill(Color32::from_rgb(28, 14, 18))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(110, 34, 44)))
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
                        .color(Color32::from_rgb(225, 42, 58))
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
    let clean_stage = if app.system.cleaning {
        app.system
            .clean_progress
            .as_ref()
            .and_then(|progress| progress.lock().ok().map(|text| text.clone()))
            .filter(|text| !text.is_empty())
    } else {
        None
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
                            "Останавливаем задачу…".to_string()
                        } else if let Some(stage) = clean_stage.clone() {
                            stage
                        } else {
                            "Идёт фоновая работа. Остановить можно в любой момент.".to_string()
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
                    attribute_badges(ui, &candidate.path);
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
        .color(Color32::from_rgb(185, 190, 205))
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
                        .color(Color32::from_rgb(185, 190, 205))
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
                attribute_badges(ui, &orphan.path);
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
                    Color32::from_rgb(225, 42, 58)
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
                        Color32::from_rgb(42, 11, 16)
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
                            Color32::from_rgb(110, 34, 44)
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
                if let Some(tooltip) = category.tooltip() {
                    let help_pos = pos2(badge_rect.right() + 9.0, rect.center().y);
                    painter.text(
                        help_pos,
                        Align2::CENTER_CENTER,
                        "[?]",
                        FontId::proportional(11.5),
                        if hovered { WHITE } else { MUTED },
                    );
                    let help_rect = Rect::from_center_size(help_pos, vec2(22.0, 20.0));
                    let _ = ui
                        .interact(
                            help_rect,
                            ui.id().with(("vd_system_toggle_help", index)),
                            Sense::hover(),
                        )
                        .on_hover_text(tooltip);
                }

                // Справа: объём и количество файлов.
                let bytes_text = match &scan {
                    Some(scan) if category == SystemCategory::Hibernation => {
                        format!("{:.1} ГБ", scan.bytes as f64 / GIB)
                    }
                    Some(_) if category == SystemCategory::ComponentStore => "DISM".to_owned(),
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
                    Some(scan) if category == SystemCategory::Hibernation => {
                        if scan.files > 0 {
                            "файл hiberfil.sys".to_owned()
                        } else {
                            "гибернация отключена".to_owned()
                        }
                    }
                    Some(_) if category == SystemCategory::ComponentStore => {
                        "очистка при запуске".to_owned()
                    }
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
                            if category == SystemCategory::Hibernation {
                                ui.label(
                                    RichText::new(
                                        "Команда: powercfg.exe /h off. Файл hiberfil.sys находится в корне системного диска.",
                                    )
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            } else if category == SystemCategory::ComponentStore {
                                ui.label(
                                    RichText::new(
                                        "Команда: Dism.exe /Online /Cleanup-Image /StartComponentCleanup.",
                                    )
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            } else {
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
                            }
                            if let Some(scan) = scan.as_ref() {
                                ui.add_space(5.0);
                                if category == SystemCategory::Hibernation {
                                    ui.label(
                                        RichText::new(if scan.bytes > 0 {
                                            format!(
                                                "Обнаружен hiberfil.sys размером {:.1} ГБ — это место освободится после отключения гибернации.",
                                                scan.bytes as f64 / GIB
                                            )
                                        } else {
                                            "hiberfil.sys не найден: гибернация уже отключена или файл недоступен.".to_string()
                                        })
                                        .size(11.5)
                                        .color(MUTED),
                                    );
                                } else if category == SystemCategory::ComponentStore {
                                    ui.label(
                                        RichText::new(
                                            "Точный объём неизвестен заранее: его определит и очистит DISM при запуске. Используются только штатные компоненты Windows.",
                                        )
                                        .size(11.5)
                                        .color(MUTED),
                                    );
                                } else if category == SystemCategory::RecycleBin {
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
                                            attribute_badges(ui, &entry.path);
                                            if ui
                                                .add_enabled(
                                                    !busy,
                                                    egui::Button::new(
                                                        RichText::new("Открыть").size(10.5),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                let folder = if entry.path.is_dir() {
                                                    entry.path.clone()
                                                } else {
                                                    entry
                                                        .path
                                                        .parent()
                                                        .map(std::path::Path::to_path_buf)
                                                        .unwrap_or_else(|| {
                                                            entry.path.clone()
                                                        })
                                                };
                                                if let Err(error) = open_in_explorer(&folder) {
                                                    let message = format!(
                                                        "Не удалось открыть папку в Проводнике: {error}"
                                                    );
                                                    app.system.status =
                                                        Some((message.clone(), true));
                                                    app.set_status(message, true);
                                                }
                                            }
                                            if excluded {
                                                ui.label(
                                                    RichText::new("В ИСКЛЮЧЕНИЯХ")
                                                        .size(10.5)
                                                        .color(Color32::from_rgb(185, 190, 205)),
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

// ---------------------------------------------------------------------------
// «МОНИТОР СИСТЕМЫ»: радиальные HUD-датчики, спарклайны и SMART-карточки
// ---------------------------------------------------------------------------

const MONITOR_GREEN: Color32 = Color32::from_rgb(0x2E, 0xCC, 0x71);
const MONITOR_AMBER: Color32 = Color32::from_rgb(0xF5, 0xA6, 0x23);
/// Критический алерт диагностики — фирменный crimson `#E50914`.
const DIAG_CRITICAL: Color32 = Color32::from_rgb(0xE5, 0x09, 0x14);
/// Предупреждение диагностики — янтарный `#F59E0B`.
const DIAG_WARNING: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
/// Информационная заметка — приглушённая сталь.
const DIAG_INFO: Color32 = Color32::from_rgb(0x8A, 0x96, 0xA8);
const MONITOR_TRACK: Color32 = Color32::from_rgb(31, 31, 40);
const MONITOR_PANEL: Color32 = Color32::from_rgb(10, 10, 14);
/// Единая высота всех трёх верхних HUD-карточек.
const MONITOR_TOP_CARD_HEIGHT: f32 = 318.0;
/// Чистый правый гуттер под плавающий скроллбар монитора.
const MONITOR_SCROLLBAR_GUTTER: f32 = 14.0;

#[derive(Default)]
struct MonitorUiActions {
    refresh_smart: bool,
    copy_spec: bool,
    copy_drive: Option<String>,
    select: Option<char>,
    analyze: Option<char>,
    clean_junk: bool,
    find_duplicates: bool,
    clean_tails: bool,
    open_explorer: Option<PathBuf>,
}

/// Сглаженные значения трёх верхних круговых датчиков, передаваемые в кадр.
#[derive(Clone, Copy, Default)]
struct MonitorGaugeAnim {
    cpu: f32,
    ram: f32,
    storage: f32,
}

/// Суммарное заполнение всех томов: (процент, занято байт, всего байт).
fn monitor_storage_usage(monitor: &DiskMonitorState) -> (f32, u64, u64) {
    let mut used = 0u64;
    let mut total = 0u64;
    for volume in &monitor.volumes {
        used = used.saturating_add(volume.used_bytes());
        total = total.saturating_add(volume.total_bytes);
    }
    let percent = if total == 0 {
        0.0
    } else {
        (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32
    };
    (percent, used, total)
}

/// Плавно подтягивает стрелки датчиков к целевым значениям. Шаг зависит от
/// длительности кадра (`dt * 6.5`), поэтому скорость анимации одинакова при
/// 30, 60 и 144 FPS. Возвращает `true`, пока стрелки ещё не догнали цель.
fn advance_monitor_gauge_animation(
    state: &mut SystemTabState,
    now: f64,
    cpu_target: f32,
    ram_target: f32,
    storage_target: f32,
) -> bool {
    let dt = state
        .monitor_anim_time
        .map(|previous| (now - previous).max(0.0) as f32)
        .unwrap_or(1.0 / 60.0)
        .min(0.25);
    state.monitor_anim_time = Some(now);
    let blend = (dt * 6.5).clamp(0.0, 1.0);
    let mut settling = false;
    for (value, target) in [
        (&mut state.monitor_anim_cpu, cpu_target),
        (&mut state.monitor_anim_ram, ram_target),
        (&mut state.monitor_anim_storage, storage_target),
    ] {
        let target = target.clamp(0.0, 100.0);
        *value += (target - *value) * blend;
        if (target - *value).abs() <= 0.05 {
            *value = target;
        } else {
            settling = true;
        }
    }
    settling
}

/// Левая колонка «МОНИТОРА СИСТЕМЫ» в геометрии остальных подвкладок:
/// быстрый выбор тома, сводка хранилища и ОЗУ, действия SMART и копирования.
fn show_monitor_sidebar(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut MonitorUiActions) {
    restore_content_visuals(ui);
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_monitor_summary_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            ui.label(
                RichText::new("СВОДКА УЗЛА // БЫСТРЫЙ ПЕРЕХОД")
                    .size(12.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new("ТОМА · ПАМЯТЬ · SMART")
                    .size(9.2)
                    .color(MUTED)
                    .strong(),
            );
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);

            let monitor = &app.system.monitor;
            let drives = monitor.drives();
            let (storage_percent, used, total) = monitor_storage_usage(monitor);
            let ram_percent = (monitor.memory.load_percent as f32).clamp(0.0, 100.0);
            let ram_detail = format!(
                "{:.1} / {:.1} ГБ",
                monitor.memory.used_gib(),
                monitor.memory.total_gib()
            );

            ui.label(
                RichText::new("БЫСТРЫЙ ПЕРЕХОД К ТОМУ")
                    .size(9.2)
                    .color(MUTED)
                    .strong(),
            );
            ui.add_space(6.0);
            if drives.is_empty() {
                ui.label(RichText::new("ТОМА НЕ ОБНАРУЖЕНЫ").size(11.0).color(MUTED));
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for drive in &drives {
                        let letter = drive.volume.letter;
                        let selected = monitor.selected == Some(letter);
                        let response = ui.add(
                            egui::Button::new(
                                RichText::new(format!("{letter}:\\"))
                                    .size(11.5)
                                    .color(if selected { WHITE } else { TEXT })
                                    .strong(),
                            )
                            .fill(if selected {
                                Color32::from_rgb(70, 17, 24)
                            } else {
                                CARD
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if selected { ACCENT_BRIGHT } else { BORDER },
                            ))
                            .corner_radius(CornerRadius::same(3))
                            .min_size(vec2(48.0, 26.0)),
                        );
                        if response.clicked() {
                            actions.select = Some(letter);
                        }
                    }
                });
            }

            ui.add_space(14.0);
            monitor_sidebar_meter(
                ui,
                "ОБЩЕЕ ХРАНИЛИЩЕ",
                storage_percent,
                &format!("{} / {}", format_size(used), format_size(total)),
            );
            ui.add_space(10.0);
            monitor_sidebar_meter(ui, "ОПЕРАТИВНАЯ ПАМЯТЬ", ram_percent, &ram_detail);

            ui.add_space(14.0);
            draw_hrule(ui);
            ui.add_space(12.0);
            if outline_button_full(ui, "↻ ОБНОВИТЬ SMART").clicked() {
                actions.refresh_smart = true;
            }
            ui.add_space(6.0);
            if outline_button_full(ui, "КОПИРОВАТЬ СПЕЦИФИКАЦИЮ ПК").clicked()
            {
                actions.copy_spec = true;
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("SMART опрашивается в фоне и не блокирует интерфейс.")
                    .size(11.0)
                    .color(Color32::from_rgb(104, 104, 116)),
            );
        });
}

/// Подпись, процент и тонкая полоса заполнения для сводки в левой колонке.
fn monitor_sidebar_meter(ui: &mut Ui, title: &str, percent: f32, detail: &str) {
    let percent = percent.clamp(0.0, 100.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(9.6).color(MUTED).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{percent:.0}%"))
                    .size(10.5)
                    .color(TEXT)
                    .strong(),
            );
        });
    });
    ui.add_space(4.0);
    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.0), Sense::hover());
    ui.painter()
        .rect_filled(bar, CornerRadius::same(1), Color32::from_rgb(24, 24, 30));
    let fill_width = bar.width() * percent / 100.0;
    if fill_width > 0.0 {
        let fill = Rect::from_min_size(bar.min, vec2(fill_width, bar.height()));
        ui.painter()
            .rect_filled(fill, CornerRadius::same(1), ACCENT_BRIGHT);
    }
    ui.add_space(4.0);
    ui.label(RichText::new(detail).size(10.0).color(MUTED));
}

/// Открывает подвкладку «МОНИТОР СИСТЕМЫ»: мгновенный Win32-снимок, живой
/// тик CPU/RAM и неблокирующий опрос SMART в фоне.
pub(super) fn show_monitor_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    app.system.monitor.ensure_baseline();
    // Один раз за сессию запускаем фоновый обход томов; повторный вход на
    // подвкладку использует уже готовый кэш.
    app.system.monitor.ensure_content_scan();
    app.system.monitor.tick();
    // Первый вход запускает фоновый воркер один раз; при ошибке он не
    // перезапускается каждый кадр, пока пользователь не нажмёт «ОБНОВИТЬ».
    if !app.system.monitor.smart_loaded && !app.system.monitor.worker_running {
        app.system.monitor.refresh_smart();
    }

    // Сглаживаем стрелки круговых датчиков по времени кадра: значения
    // догоняют реальные показатели CPU, RAM и суммарного заполнения дисков.
    let now = ctx.input(|input| input.time);
    let cpu_target = app.system.monitor.cpu_percent;
    let ram_target = app.system.monitor.memory.load_percent as f32;
    let (storage_target, _, _) = monitor_storage_usage(&app.system.monitor);
    let settling = advance_monitor_gauge_animation(
        &mut app.system,
        now,
        cpu_target,
        ram_target,
        storage_target,
    );
    let gauge_anim = MonitorGaugeAnim {
        cpu: app.system.monitor_anim_cpu,
        ram: app.system.monitor_anim_ram,
        storage: app.system.monitor_anim_storage,
    };

    let mut actions = MonitorUiActions::default();

    // Левая колонка 288 px — та же геометрия, что у «СИСТЕМЫ», «АНАЛИЗА МЕСТА»
    // и остальных подвкладок; центр и заголовок стартуют с той же координаты X.
    egui::SidePanel::left("vd_monitor_summary")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            show_monitor_sidebar(ui, app, &mut actions);
        });

    egui::SidePanel::right("vd_monitor_inspector")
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
            show_monitor_inspector(ui, app, &mut actions);
        });

    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 18,
            right: 18,
            top: 0,
            bottom: 16,
        }))
        .show(ctx, |ui| {
            render_center_subtab_bar(app, ui, ctx);
            let drives = app.system.monitor.drives();
            let animate_panels = app.config.animations == AnimationMode::Full;
            show_monitor_center(
                ui,
                &app.system.monitor,
                &mut app.system.monitor_diagnostics_expanded,
                &drives,
                gauge_anim,
                animate_panels,
                &mut actions,
            );
        });

    if let Some(letter) = actions.select.take() {
        app.system.monitor.select_drive(letter);
    }
    if actions.refresh_smart {
        app.system.monitor.refresh_smart();
        app.system.monitor.refresh_content_scan();
    }
    if actions.copy_spec {
        let text = app.system.monitor.specification_text();
        ctx.copy_text(text);
        app.system.monitor.status = Some((
            "Спецификация ПК скопирована в буфер обмена.".to_string(),
            false,
        ));
        app.set_status("Спецификация ПК скопирована в буфер обмена.", false);
    }
    if let Some(text) = actions.copy_drive.take() {
        ctx.copy_text(text);
        app.system.monitor.status = Some((
            "Диагностика накопителя скопирована в буфер обмена.".to_string(),
            false,
        ));
        app.set_status("Диагностика накопителя скопирована в буфер обмена.", false);
    }
    if let Some(letter) = actions.analyze.take() {
        let root = PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase()));
        // Единственный доступный из другого модуля способ выбрать корень
        // «Анализа места»: он сбрасывает устаревший результат и выделение.
        app.tools.adopt_space_dropped_folder(root.clone());
        app.last_clicked_drive = Some(root);
        app.activate_tab(ctx, AppTab::Space);
    }
    if actions.clean_junk {
        // «Очистка мусора» — соседняя подвкладка «ОЧИСТКИ СИСТЕМЫ».
        app.system.appdata_active = false;
        app.system.monitor_active = false;
        app.activate_tab(ctx, AppTab::System);
        ctx.request_repaint();
    }
    if actions.find_duplicates {
        app.activate_tab(ctx, AppTab::Video);
    }
    if actions.clean_tails {
        app.activate_tab(ctx, AppTab::Tails);
    }
    if let Some(root) = actions.open_explorer.take() {
        if let Err(error) = open_in_explorer(&root) {
            app.system.monitor.status = Some((
                format!("Не удалось открыть диск в Проводнике: {error}"),
                true,
            ));
        }
    }

    // Плавные стрелки и пульсация ретикла: при разгоне датчиков просим
    // немедленный кадр, в остальное время держим ~60 FPS, пока монитор открыт.
    if settling {
        ctx.request_repaint();
    } else {
        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

fn show_monitor_center(
    ui: &mut Ui,
    monitor: &DiskMonitorState,
    diagnostics_expanded: &mut bool,
    drives: &[DriveTelemetry],
    gauge_anim: MonitorGaugeAnim,
    animate: bool,
    actions: &mut MonitorUiActions,
) {
    restore_content_visuals(ui);
    ui.set_width(ui.available_width());

    // Заголовок в геометрии «АНАЛИЗА МЕСТА» и «СИСТЕМЫ»: та же вертикальная
    // позиция без верхнего отступа и тот же 34 px акцентный брусок.
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        ui.add_space(7.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
            ui.add(
                egui::Label::new(
                    RichText::new("АППАРАТНЫЙ МОНИТОР // ТЕЛЕМЕТРИЯ СИСТЕМЫ И SMART")
                        .size(18.0)
                        .color(WHITE)
                        .strong(),
                )
                .truncate(),
            );
            ui.label(
                RichText::new("ЖИВЫЕ ДАННЫЕ // RADIAL HUD // WIN32 + ФОНОВЫЙ SMART")
                    .size(9.6)
                    .color(MUTED),
            );
        });
    });
    ui.add_space(8.0);
    // Строка статуса — часть закреплённой шапки: она рисуется до разделителя
    // и никогда не прокручивается вместе с датчиками.
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(match &monitor.status {
                Some((text, true)) => text.as_str(),
                Some((text, false)) => text.as_str(),
                None => "Мгновенный снимок Win32 готов. SMART опрашивается в фоне.",
            })
            .size(11.0)
            .color(match &monitor.status {
                Some((_, true)) => MONITOR_AMBER,
                _ => MUTED,
            }),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let stamp = if monitor.worker_running {
                "● ОПРОС SMART…".to_string()
            } else if let Some(stamp) = &monitor.last_smart_update {
                format!("SMART ОБНОВЛЁН {stamp}")
            } else {
                "SMART: ОЖИДАНИЕ".to_string()
            };
            ui.label(RichText::new(stamp).size(10.5).color(MUTED));
        });
    });
    ui.add_space(8.0);
    draw_hrule(ui);
    ui.add_space(10.0);

    // Шаг A. Заголовок, строка статуса и разделитель уже отрисованы и
    // закреплены. Запоминаем точную верхнюю Y-координату области прокрутки:
    // всё, что ниже, физически не может быть нарисовано выше неё.
    let scroll_top = ui.cursor().top();
    // Шаг B. Явный ограниченный прямоугольник от `scroll_top` до низа
    // центральной панели. Дочерний Ui получает именно его как max_rect,
    // поэтому внешний вьюпорт ScrollArea заканчивается под шапкой.
    let scroll_rect = egui::Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), scroll_top),
        ui.max_rect().right_bottom(),
    );
    if scroll_rect.height() <= 1.0 {
        return;
    }
    ui.allocate_new_ui(
        egui::UiBuilder::new()
            .max_rect(scroll_rect)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            // Клип дочернего Ui ограничен тем же прямоугольником.
            ui.set_clip_rect(ui.clip_rect().intersect(scroll_rect));
            egui::ScrollArea::vertical()
                .id_salt("system_monitor_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Шаг C. Самое начало inner-замыкания: пересекаем клип,
                    // который ScrollArea выставил по своему вьюпорту, с нашим
                    // `scroll_rect` и жёстко фиксируем результат. Все дуги
                    // датчиков, риски, спарклайны, карточки и подписи рисуются
                    // через `ui.painter()` и наследуют этот клип, поэтому
                    // выше `scroll_top` не может появиться ни одна фигура.
                    let strict_clip = ui.clip_rect().intersect(scroll_rect);
                    ui.set_clip_rect(strict_clip);
                    restore_content_visuals(ui);
                    // 14 px справа — чистый гуттер под плавающий скроллбар:
                    // карточки и их рамки не заезжают под ползунок.
                    let content_width =
                        (ui.available_width() - MONITOR_SCROLLBAR_GUTTER).max(80.0);
                    ui.set_width(content_width);
                    ui.set_max_width(content_width);
                    ui.add_space(10.0);

                    // Строка 1 — три компактных радиальных HUD-датчика.
                    ui.columns(3, |columns| {
                        show_cpu_gauge_card(&mut columns[0], monitor, gauge_anim.cpu);
                        show_ram_gauge_card(&mut columns[1], monitor, gauge_anim.ram);
                        show_system_card(&mut columns[2], monitor, gauge_anim.storage);
                    });
                    ui.add_space(14.0);

                    // Строка 2 — накопители и SMART в две колонки. Сетка
                    // накопителей идёт сразу под радиальными датчиками.
                    section_plate(ui, "НАКОПИТЕЛИ // SMART-ТЕЛЕМЕТРИЯ");
                    ui.add_space(8.0);
                    if drives.is_empty() {
                        Frame::new()
                            .fill(CARD)
                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(14, 14))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("ЛОГИЧЕСКИЕ ТОМА НЕ НАЙДЕНЫ")
                                        .size(12.5)
                                        .color(TEXT)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(
                                        "Win32 не вернул ни одного доступного тома. Проверьте подключение накопителей и нажмите «ОБНОВИТЬ SMART».",
                                    )
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            });
                    } else {
                        ui.columns(2, |columns| {
                            for (index, drive) in drives.iter().enumerate() {
                                let column = &mut columns[index % 2];
                                show_drive_card(
                                    column,
                                    drive,
                                    monitor.selected == Some(drive.volume.letter),
                                    actions,
                                );
                            }
                        });
                    }
                    ui.add_space(14.0);

                    // Умная диагностика ниже накопителей; по умолчанию
                    // свёрнута в одну кликабельную строку.
                    show_diagnostics_panel(ui, monitor, actions, diagnostics_expanded, animate);
                    ui.add_space(8.0);
                });
        },
    );
}

/// Цвет и маркерная заливка уровня важности диагностики.
fn diagnostic_color(severity: Severity) -> Color32 {
    match severity {
        Severity::Critical => DIAG_CRITICAL,
        Severity::Warning => DIAG_WARNING,
        Severity::Info => DIAG_INFO,
    }
}

/// Короткая подпись кнопки быстрого перехода к инструменту VOID_CLEANER.
fn diagnostic_action_label(action: DiagnosticAction) -> &'static str {
    match action {
        DiagnosticAction::AnalyzeSpace => "АНАЛИЗ МЕСТА",
        DiagnosticAction::FindDuplicates => "ПОИСК ДУБЛИКАТОВ",
        DiagnosticAction::CleanJunk => "ОЧИСТКА МУСОРА",
        DiagnosticAction::CleanTails => "УБОРКА ХВОСТОВ",
    }
}

/// Всплывающая подсказка кнопки быстрого перехода.
fn diagnostic_action_hint(action: DiagnosticAction) -> &'static str {
    match action {
        DiagnosticAction::AnalyzeSpace => "Открыть «Анализ места»",
        DiagnosticAction::FindDuplicates => "Открыть «Поиск дубликатов»",
        DiagnosticAction::CleanJunk => "Открыть «Очистку мусора»",
        DiagnosticAction::CleanTails => "Открыть «Уборку хвостов»",
    }
}

/// Компактный бейдж уровня важности в тёмной HUD-рамке.
fn diagnostic_title_chip(ui: &mut Ui, title: &str, color: Color32) {
    egui::Frame::new()
        .fill(content_rgba(color, 24.0))
        .stroke(Stroke::new(1.0_f32, content_rgba(color, 105.0)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(title).size(8.5).color(color).strong());
        });
}

/// Буквенный бейдж диска (`C:\`) в цвете важности предупреждения.
fn diagnostic_drive_badge(ui: &mut Ui, letter: char, color: Color32) {
    egui::Frame::new()
        .fill(content_rgba(color, 26.0))
        .stroke(Stroke::new(1.0_f32, content_rgba(color, 115.0)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("{}:\\", letter.to_ascii_uppercase()))
                    .size(9.0)
                    .color(color)
                    .strong(),
            );
        });
}

/// Правильная русская форма слова «рекомендация» для счётчика в баре.
fn diagnostics_recommendations_word(count: usize) -> &'static str {
    let tail_two = count % 100;
    let tail_one = count % 10;
    if (11..=14).contains(&tail_two) {
        "РЕКОМЕНДАЦИЙ"
    } else if tail_one == 1 {
        "РЕКОМЕНДАЦИЯ"
    } else if (2..=4).contains(&tail_one) {
        "РЕКОМЕНДАЦИИ"
    } else {
        "РЕКОМЕНДАЦИЙ"
    }
}

/// Свёрнутая шапка «ДИАГНОСТИКИ И ПРЕДУПРЕЖДЕНИЙ»: вся полоса кликабельна,
/// поэтому панель разворачивается и сворачивается в один клик.
fn diagnostics_toggle_bar(
    ui: &mut Ui,
    health: Color32,
    recommendations: usize,
    expanded: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 34.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let fill = if hovered {
        Color32::from_rgb(20, 16, 20)
    } else {
        CARD
    };
    let border = if hovered {
        content_rgba(health, 150.0)
    } else {
        content_rgba(health, 90.0)
    };
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    // Вертикальный брусок состояния слева.
    let marker = Rect::from_min_size(
        pos2(rect.left() + 12.0, rect.center().y - 9.0),
        vec2(3.0, 18.0),
    );
    painter.rect_filled(marker, CornerRadius::same(1), health);

    let chevron = if expanded { "▾" } else { "▸" };
    let title = format!("{chevron} ДИАГНОСТИКА И ПРЕДУПРЕЖДЕНИЯ");
    let title_color = if hovered { WHITE } else { TEXT };
    let title_galley = painter.layout_no_wrap(title, FontId::proportional(11.5), title_color);
    painter.galley(
        pos2(
            rect.left() + 22.0,
            rect.center().y - title_galley.size().y / 2.0,
        ),
        title_galley.clone(),
        title_color,
    );

    // Правая подсказка действия.
    let right_label = if expanded {
        "СВЕРНУТЬ ▴"
    } else {
        "РАЗВЕРНУТЬ ▾"
    };
    let right_galley =
        painter.layout_no_wrap(right_label.to_owned(), FontId::proportional(9.5), MUTED);
    let right_w = right_galley.size().x;
    painter.galley(
        pos2(
            rect.right() - 12.0 - right_w,
            rect.center().y - right_galley.size().y / 2.0,
        ),
        right_galley,
        MUTED,
    );

    // Счётчик-пилюля сразу за заголовком: «СИСТЕМА В НОРМЕ» либо число
    // рекомендаций. Если места мало, пилюля опускается, но бар остаётся
    // читаемым и кликабельным.
    let pill = if recommendations == 0 {
        "СИСТЕМА В НОРМЕ".to_string()
    } else {
        format!(
            "{recommendations} {}",
            diagnostics_recommendations_word(recommendations)
        )
    };
    let pill_color = if recommendations == 0 {
        MONITOR_GREEN
    } else {
        health
    };
    let pill_galley = painter.layout_no_wrap(pill, FontId::proportional(9.0), pill_color);
    let pill_width = pill_galley.size().x + 14.0;
    let pill_left = rect.left() + 22.0 + title_galley.size().x + 10.0;
    let reserved_right = rect.right() - 12.0 - right_w - 10.0;
    if pill_left + pill_width <= reserved_right {
        let pill_rect = Rect::from_min_size(
            pos2(pill_left, rect.center().y - 8.0),
            vec2(pill_width, 16.0),
        );
        painter.rect_filled(
            pill_rect,
            CornerRadius::same(3),
            content_rgba(pill_color, 24.0),
        );
        painter.rect_stroke(
            pill_rect,
            CornerRadius::same(3),
            Stroke::new(1.0_f32, content_rgba(pill_color, 100.0)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            pos2(
                pill_rect.center().x - pill_galley.size().x / 2.0,
                pill_rect.center().y - pill_galley.size().y / 2.0,
            ),
            pill_galley,
            pill_color,
        );
    }
    response
}

/// Панель «ДИАГНОСТИКА И ПРЕДУПРЕЖДЕНИЯ»: агрегирует SMART, износ SSD,
/// нагрев, свободное место и ОЗУ. По умолчанию свёрнута в одну кликабельную
/// строку под сеткой накопителей; тело раскрывается по клику на всю полосу.
fn show_diagnostics_panel(
    ui: &mut Ui,
    monitor: &DiskMonitorState,
    actions: &mut MonitorUiActions,
    expanded: &mut bool,
    animate: bool,
) {
    let alerts = monitor.diagnostics();
    let critical = alerts
        .iter()
        .filter(|alert| alert.severity == Severity::Critical)
        .count();
    let warnings = alerts
        .iter()
        .filter(|alert| alert.severity == Severity::Warning)
        .count();
    let health = if critical > 0 {
        DIAG_CRITICAL
    } else if warnings > 0 {
        DIAG_WARNING
    } else {
        MONITOR_GREEN
    };

    let opacity = if animate {
        ui.ctx().animate_bool_with_time(
            egui::Id::new("vd_monitor_diagnostics_open"),
            *expanded,
            0.16,
        )
    } else if *expanded {
        1.0
    } else {
        0.0
    };
    if diagnostics_toggle_bar(ui, health, alerts.len(), *expanded).clicked() {
        *expanded = !*expanded;
        ui.ctx().request_repaint();
    }
    if opacity <= 0.001 {
        return;
    }

    ui.add_space(6.0);
    ui.scope(|ui| {
        ui.set_opacity(opacity);
        Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0_f32, content_rgba(health, 85.0)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if critical == 0 && warnings == 0 {
                    ui.label(
                        RichText::new(
                            "✓ ДИАГНОСТИКА: Критических проблем с дисками и SMART не выявлено",
                        )
                        .size(11.5)
                        .color(MONITOR_GREEN)
                        .strong(),
                    );
                    if !alerts.is_empty() {
                        ui.add_space(8.0);
                    }
                }
                for (index, alert) in alerts.iter().enumerate() {
                    if index > 0 {
                        ui.add_space(7.0);
                    }
                    show_diagnostic_row(ui, alert, actions);
                }
            });
    });
}

/// Одна строка диагностики: маркер важности, ярлык, бейдж диска, кнопка
/// быстрого перехода и развёрнутое пояснение под ними.
fn show_diagnostic_row(ui: &mut Ui, alert: &DiagnosticAlert, actions: &mut MonitorUiActions) {
    let color = diagnostic_color(alert.severity);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
        let (dot, _) = ui.allocate_exact_size(vec2(7.0, 14.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.0, color);
        diagnostic_title_chip(ui, alert.title, color);
        if let Some(letter) = alert.drive {
            diagnostic_drive_badge(ui, letter, color);
        }
        if alert.drive.is_some() && !alert.actions.is_empty() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
                for action in alert.actions {
                    let button = egui::Button::new(
                        RichText::new(diagnostic_action_label(*action))
                            .size(8.5)
                            .color(color)
                            .strong(),
                    )
                    .fill(content_rgba(color, 20.0))
                    .stroke(Stroke::new(1.0_f32, content_rgba(color, 110.0)))
                    .corner_radius(CornerRadius::same(3))
                    .min_size(vec2(0.0, 19.0));
                    if ui
                        .add(button)
                        .on_hover_text(diagnostic_action_hint(*action))
                        .clicked()
                    {
                        match action {
                            DiagnosticAction::AnalyzeSpace => actions.analyze = alert.drive,
                            DiagnosticAction::FindDuplicates => actions.find_duplicates = true,
                            DiagnosticAction::CleanJunk => actions.clean_junk = true,
                            DiagnosticAction::CleanTails => actions.clean_tails = true,
                        }
                    }
                }
            });
        }
    });
    ui.add_space(3.0);
    let text_color = match alert.severity {
        Severity::Critical => Color32::from_rgb(255, 186, 192),
        Severity::Warning => Color32::from_rgb(255, 214, 160),
        Severity::Info => Color32::from_rgb(166, 174, 188),
    };
    ui.add(egui::Label::new(RichText::new(&alert.message).size(11.0).color(text_color)).wrap());
}

fn show_cpu_gauge_card(ui: &mut Ui, monitor: &DiskMonitorState, anim_percent: f32) {
    monitor_card(ui, MONITOR_TOP_CARD_HEIGHT, |ui| {
        monitor_card_title(ui, "ПРОЦЕССОР (CPU)", "ЖИВАЯ НАГРУЗКА");
        paint_radial_gauge(ui, 132.0, anim_percent, "CPU", ACCENT_BRIGHT);
        ui.add_space(6.0);
        paint_sparkline(
            ui,
            44.0,
            &monitor.cpu_history,
            ACCENT_BRIGHT,
            monitor.sample_phase(),
        );
        ui.add_space(6.0);
        let (model, cores, threads) = if monitor.hardware.cpu_name.is_empty() {
            (
                "ОПРОС МОДЕЛИ ПРОЦЕССОРА…".to_string(),
                monitor.hardware.cpu_cores,
                monitor.hardware.cpu_threads,
            )
        } else {
            (
                monitor.hardware.cpu_name.clone(),
                monitor.hardware.cpu_cores,
                monitor.hardware.cpu_threads,
            )
        };
        let response = ui.add(
            egui::Label::new(RichText::new(&model).size(12.0).color(TEXT).strong()).truncate(),
        );
        response.on_hover_text(&model);
        ui.label(
            RichText::new(if cores == 0 && threads == 0 {
                "ОПРОС ЯДЕР И ПОТОКОВ…".to_string()
            } else {
                format!("{cores} ЯДЕР / {threads} ПОТОКОВ")
            })
            .size(10.0)
            .color(MUTED),
        );
    });
}

fn show_ram_gauge_card(ui: &mut Ui, monitor: &DiskMonitorState, anim_percent: f32) {
    monitor_card(ui, MONITOR_TOP_CARD_HEIGHT, |ui| {
        monitor_card_title(ui, "ПАМЯТЬ (RAM)", "ОЗУ / ПОДКАЧКА");
        paint_radial_gauge(ui, 132.0, anim_percent, "RAM", ACCENT_BRIGHT);
        ui.add_space(6.0);
        paint_sparkline(
            ui,
            44.0,
            &monitor.ram_history,
            ACCENT_BRIGHT,
            monitor.sample_phase(),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "Занято {:.1} / {:.1} ГБ",
                monitor.memory.used_gib(),
                monitor.memory.total_gib()
            ))
            .size(12.0)
            .color(TEXT)
            .strong(),
        );
        let pagefile = if monitor.memory.pagefile_total_bytes == 0 {
            "Файл подкачки: не используется".to_string()
        } else {
            format!(
                "Файл подкачки: {:.1} / {:.1} ГБ",
                monitor.memory.pagefile_used_gib(),
                monitor.memory.pagefile_total_gib()
            )
        };
        ui.label(RichText::new(pagefile).size(10.5).color(MUTED));
    });
}

fn show_system_card(ui: &mut Ui, monitor: &DiskMonitorState, anim_percent: f32) {
    monitor_card(ui, MONITOR_TOP_CARD_HEIGHT, |ui| {
        monitor_card_title(ui, "СИСТЕМА И СРЕДА", "WIN32 / HOST");
        // Тот же круговой HUD-датчик, что у CPU и RAM: суммарное заполнение
        // всех дисков (занято / всего по всем томам).
        paint_radial_gauge(ui, 132.0, anim_percent, "ДИСКИ", ACCENT_BRIGHT);
        ui.add_space(2.0);
        let (_, used_storage, total_storage) = monitor_storage_usage(monitor);
        ui.label(
            RichText::new(format!(
                "Свободно {} из {}",
                format_drive_bytes(total_storage.saturating_sub(used_storage)),
                format_drive_bytes(total_storage)
            ))
            .size(10.5)
            .color(MUTED),
        );
        ui.add_space(1.0);
        let hardware = &monitor.hardware;
        let os_name = if hardware.os_name.is_empty() {
            "ОПРОС ОПЕРАЦИОННОЙ СИСТЕМЫ…".to_string()
        } else {
            hardware.os_name.clone()
        };
        let os_build = if hardware.os_build.is_empty() {
            "—"
        } else {
            hardware.os_build.as_str()
        };
        let os_line = format!("{os_name} · {os_build}");
        let response = ui.add(
            egui::Label::new(RichText::new(&os_line).size(11.5).color(TEXT).strong()).truncate(),
        );
        response.on_hover_text(&os_line);
        let (days, hours, minutes) = monitor.memory.uptime_parts();
        ui.label(
            RichText::new(format!("Аптайм: {days:02} дн {hours:02} ч {minutes:02} м"))
                .size(10.5)
                .color(INSPECTOR_VALUE),
        )
        .on_hover_text("Аптайм: дни : часы : минуты");

        let gpu = if hardware.gpu_name.is_empty() {
            "GPU: опрос…".to_string()
        } else if hardware.gpu_vram_bytes > 0 {
            format!(
                "GPU: {} ({:.1} ГБ)",
                hardware.gpu_name,
                hardware.gpu_vram_gib()
            )
        } else {
            format!("GPU: {}", hardware.gpu_name)
        };
        let response =
            ui.add(egui::Label::new(RichText::new(&gpu).size(10.5).color(MUTED)).truncate());
        response.on_hover_text(&gpu);
        ui.add_space(1.0);
        if monitor.elevated {
            monitor_badge(
                ui,
                "ПРАВА: АДМИНИСТРАТОР",
                MONITOR_GREEN,
                Color32::from_rgb(15, 38, 27),
                Color32::from_rgb(31, 92, 61),
            );
        } else {
            monitor_badge(
                ui,
                "СТАНДАРТ",
                MONITOR_AMBER,
                Color32::from_rgb(42, 32, 12),
                Color32::from_rgb(104, 78, 24),
            );
        }
    });
}

/// Карточка строго заданной высоты: все три верхних датчика получают
/// одинаковый внешний прямоугольник независимо от длины содержимого.
fn monitor_card<R>(ui: &mut Ui, height: f32, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(6), CARD);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(12.0);
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(inner.width());
            ui.set_clip_rect(inner);
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            add_contents(ui)
        },
    )
    .inner
}

fn monitor_card_title(ui: &mut Ui, title: &str, hint: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(12.5).color(WHITE).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(hint).size(9.5).color(MUTED)).truncate());
        });
    });
    ui.add_space(4.0);
}

fn gauge_arc_points(center: Pos2, radius: f32, from: f32, to: f32, steps: usize) -> Vec<Pos2> {
    let steps = steps.max(1);
    (0..=steps)
        .map(|index| {
            let t = index as f32 / steps as f32;
            let angle = from + (to - from) * t;
            center + vec2(angle.cos(), angle.sin()) * radius
        })
        .collect()
}

/// Радиальный HUD-датчик: подложка, шкала 270°, светящаяся дуга значения,
/// многослойное crimson-свечение, пульсирующий ретикл на конце дуги и
/// крупное показание в центре. `value` — уже сглаженное значение 0…100.
fn paint_radial_gauge(ui: &mut Ui, diameter: f32, value: f32, caption: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), diameter), Sense::hover());
    let now = ui.input(|input| input.time);
    let painter = ui.painter();
    let center = rect.center();
    let radius = (diameter * 0.5 - 13.0).max(8.0);
    let value = value.clamp(0.0, 100.0);
    let start = 0.75 * std::f32::consts::PI;
    let sweep = 1.5 * std::f32::consts::PI;

    painter.circle_stroke(
        center,
        radius + 9.0,
        Stroke::new(1.0_f32, Color32::from_rgb(32, 32, 42)),
    );
    painter.circle_stroke(
        center,
        (radius - 13.0).max(1.0),
        Stroke::new(1.0_f32, Color32::from_rgb(26, 26, 34)),
    );
    painter.add(Shape::line(
        gauge_arc_points(center, radius, start, start + sweep, 72),
        Stroke::new(6.0_f32, MONITOR_TRACK),
    ));

    let fraction = value / 100.0;
    if fraction > 0.004 {
        let end = start + sweep * fraction;
        // Мягкое многослойное свечение: широкий прозрачный ореол, затем
        // средний слой 10 px и чёткая основная дуга 5.5 px поверх них.
        painter.add(Shape::line(
            gauge_arc_points(center, radius, start, end, 64),
            Stroke::new(16.0_f32, content_rgba(color, 20.0)),
        ));
        painter.add(Shape::line(
            gauge_arc_points(center, radius, start, end, 64),
            Stroke::new(10.0_f32, content_rgba(color, 56.0)),
        ));
        painter.add(Shape::line(
            gauge_arc_points(center, radius, start, end, 64),
            Stroke::new(5.5_f32, color),
        ));

        // Пульсирующий ретикл-цель на острие дуги: мягкий ореол, тонкое
        // кольцо и яркое ядро. Пульсация плавная, на синусоиде времени.
        let pulse = (0.5 + 0.5 * (now * 3.2).sin()) as f32;
        let tip = center + vec2(end.cos(), end.sin()) * radius;
        painter.circle_filled(
            tip,
            8.5 + pulse * 2.5,
            content_rgba(color, 22.0 + pulse * 20.0),
        );
        painter.circle_stroke(
            tip,
            5.0 + pulse * 2.2,
            Stroke::new(1.2_f32, content_rgba(color, 105.0 + pulse * 95.0)),
        );
        painter.circle_filled(tip, 3.4, Color32::from_rgb(255, 210, 214));
        painter.circle_filled(tip, 1.8, color);
    }

    // Риски по внешнему кольцу: 37 меток, каждая четвёртая — длиннее.
    // Пройденные метки мягко подсвечиваются цветом дуги.
    for index in 0..37 {
        let t = index as f32 / 36.0;
        let angle = start + sweep * t;
        let direction = vec2(angle.cos(), angle.sin());
        let major = index % 4 == 0;
        let inner = radius + if major { 4.0 } else { 6.0 };
        let outer = radius + 9.0;
        let passed = t <= fraction;
        let tick_color = if passed {
            content_rgba(color, if major { 150.0 } else { 85.0 })
        } else if major {
            Color32::from_rgb(78, 78, 96)
        } else {
            Color32::from_rgb(48, 48, 60)
        };
        painter.line_segment(
            [center + direction * inner, center + direction * outer],
            Stroke::new(if major { 1.4_f32 } else { 1.0_f32 }, tick_color),
        );
    }

    painter.text(
        center + vec2(0.0, -7.0),
        Align2::CENTER_CENTER,
        format!("{value:.0}%"),
        FontId::monospace(27.0),
        WHITE,
    );
    painter.text(
        center + vec2(0.0, 17.0),
        Align2::CENTER_CENTER,
        caption,
        FontId::proportional(9.5),
        MUTED,
    );
}

/// Точка кубической интерполяции Catmull-Rom между `p1` и `p2`.
fn catmull_rom(p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, t: f32) -> Pos2 {
    let t2 = t * t;
    let t3 = t2 * t;
    let x = 0.5
        * (2.0 * p1.x
            + (-p0.x + p2.x) * t
            + (2.0 * p0.x - 5.0 * p1.x + 4.0 * p2.x - p3.x) * t2
            + (-p0.x + 3.0 * p1.x - 3.0 * p2.x + p3.x) * t3);
    let y = 0.5
        * (2.0 * p1.y
            + (-p0.y + p2.y) * t
            + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2
            + (-p0.y + 3.0 * p1.y - 3.0 * p2.y + p3.y) * t3);
    pos2(x, y)
}

/// Мини-спарклайн на 30 слотов: сетка, градиентная заливка под сглаженной
/// кривой Catmull-Rom, crimson-линия и светящаяся последняя точка. `slide` —
/// фаза между сэмплами (0…1), сдвигающая кривую влево без рывков.
fn paint_sparkline(ui: &mut Ui, height: f32, values: &VecDeque<f32>, color: Color32, slide: f32) {
    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), MONITOR_PANEL);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, Color32::from_rgb(27, 27, 35)),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(vec2(4.0, 4.0));
    if inner.width() <= 2.0 || inner.height() <= 2.0 {
        return;
    }
    for step in 1..4 {
        let y = inner.top() + inner.height() * step as f32 / 4.0;
        painter.line_segment(
            [pos2(inner.left(), y), pos2(inner.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgb(21, 21, 28)),
        );
    }
    if values.len() < 2 {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "НАКОПЛЕНИЕ СЭМПЛОВ…",
            FontId::proportional(9.5),
            MUTED,
        );
        return;
    }

    let count = values.len().min(HISTORY_LEN);
    let start = values.len() - count;
    let step = if HISTORY_LEN > 1 {
        inner.width() / (HISTORY_LEN - 1) as f32
    } else {
        inner.width()
    };
    const SPARK_SUBDIV: usize = 8;
    let baseline = inner.bottom();
    let mut points = Vec::with_capacity(count);
    for (index, value) in values.iter().skip(start).enumerate() {
        let x = inner.right() - (count - 1 - index) as f32 * step - slide.clamp(0.0, 1.0) * step;
        let normalized = (value.clamp(0.0, 100.0) / 100.0).clamp(0.0, 1.0);
        let y = baseline - normalized * inner.height();
        points.push(pos2(x, y));
    }

    // Сглаживание: каждый отрезок между сэмплами заменяется кубической
    // кривой Catmull-Rom из SPARK_SUBDIV подотрезков.
    let mut curve = Vec::with_capacity((count.saturating_sub(1)) * SPARK_SUBDIV + 1);
    if count == 1 {
        curve.push(points[0]);
    } else {
        for index in 0..count - 1 {
            let p0 = points[index.saturating_sub(1)];
            let p1 = points[index];
            let p2 = points[index + 1];
            let p3 = points[(index + 2).min(count - 1)];
            for substep in 0..SPARK_SUBDIV {
                let t = substep as f32 / SPARK_SUBDIV as f32;
                let mut point = catmull_rom(p0, p1, p2, p3, t);
                point.y = point.y.clamp(inner.top(), inner.bottom());
                curve.push(point);
            }
        }
        let mut last = points[count - 1];
        last.y = last.y.clamp(inner.top(), inner.bottom());
        curve.push(last);
    }

    let mut mesh = egui::epaint::Mesh::default();
    for point in &curve {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *point,
            uv: pos2(0.0, 0.0),
            color: Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 86),
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: pos2(point.x, baseline),
            uv: pos2(0.0, 0.0),
            color: Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 0),
        });
    }
    for index in 0..curve.len().saturating_sub(1) {
        let base = (index * 2) as u32;
        mesh.indices
            .extend_from_slice(&[base, base + 1, base + 2, base + 2, base + 1, base + 3]);
    }
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::line(curve.clone(), Stroke::new(1.7_f32, color)));
    if let Some(last) = curve.last() {
        painter.circle_filled(
            *last,
            4.0,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 70),
        );
        painter.circle_filled(*last, 2.2, Color32::from_rgb(255, 205, 210));
    }
}

fn monitor_badge(ui: &mut Ui, text: &str, foreground: Color32, fill: Color32, border: Color32) {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::proportional(10.0), foreground);
    let (rect, _) = ui.allocate_exact_size(vec2(galley.size().x + 14.0, 19.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.left() + 7.0, rect.center().y - galley.size().y * 0.5),
        galley,
        foreground,
    );
}

/// Цвет и подложка бейджа SMART-статуса.
fn smart_badge_colors(health: SmartHealth) -> (Color32, Color32, Color32) {
    match health {
        SmartHealth::Ok => (
            MONITOR_GREEN,
            Color32::from_rgb(14, 38, 26),
            Color32::from_rgb(30, 90, 60),
        ),
        SmartHealth::Warning => (
            MONITOR_AMBER,
            Color32::from_rgb(42, 32, 12),
            Color32::from_rgb(104, 78, 24),
        ),
        SmartHealth::Critical => (
            ACCENT_BRIGHT,
            Color32::from_rgb(48, 14, 20),
            Color32::from_rgb(128, 30, 42),
        ),
        SmartHealth::Unknown => (MUTED, CARD_ALT, Color32::from_rgb(48, 48, 60)),
    }
}

/// Цвет температурного бейджа: ≥ 60 °C — crimson, ≥ 50 °C — amber.
fn temperature_colors(celsius: u32) -> (Color32, Color32, Color32) {
    if celsius >= 60 {
        (
            ACCENT_BRIGHT,
            Color32::from_rgb(48, 14, 20),
            Color32::from_rgb(128, 30, 42),
        )
    } else if celsius >= 50 {
        (
            MONITOR_AMBER,
            Color32::from_rgb(42, 32, 12),
            Color32::from_rgb(104, 78, 24),
        )
    } else {
        (INSPECTOR_VALUE, CARD_ALT, Color32::from_rgb(48, 48, 60))
    }
}

/// Бейдж состояния ёмкости тома: «СВОБОДНО N%», «МАЛО МЕСТА», «ЗАПОЛНЕН».
fn capacity_status_badge(volume: &VolumeTelemetry) -> (String, Color32, Color32, Color32) {
    let used = volume.used_percent();
    if volume.total_bytes == 0 {
        (
            "НЕТ ДАННЫХ".to_string(),
            MUTED,
            CARD_ALT,
            Color32::from_rgb(48, 48, 60),
        )
    } else if used >= 95.0 {
        (
            "ЗАПОЛНЕН".to_string(),
            ACCENT_BRIGHT,
            Color32::from_rgb(48, 14, 20),
            Color32::from_rgb(128, 30, 42),
        )
    } else if used >= 85.0 {
        (
            "МАЛО МЕСТА".to_string(),
            MONITOR_AMBER,
            Color32::from_rgb(42, 32, 12),
            Color32::from_rgb(104, 78, 24),
        )
    } else {
        (
            format!("СВОБОДНО {:.0}%", 100.0 - used),
            MONITOR_GREEN,
            Color32::from_rgb(14, 38, 26),
            Color32::from_rgb(30, 90, 60),
        )
    }
}

fn paint_capacity_bar(ui: &mut Ui, used_percent: f32) {
    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 12.0), Sense::hover());
    let painter = ui.painter();
    let fraction = (used_percent / 100.0).clamp(0.0, 1.0);
    painter.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(23, 23, 30));
    if fraction > 0.001 {
        let filled = Rect::from_min_size(rect.min, vec2(rect.width() * fraction, rect.height()));
        let color = if used_percent >= 90.0 {
            ACCENT_BRIGHT
        } else {
            Color32::from_rgb(0xB8, 0x1D, 0x24)
        };
        painter.rect_filled(filled, CornerRadius::same(3), color);
    }
    for segment in 1..10 {
        let x = rect.left() + rect.width() * segment as f32 / 10.0;
        painter.line_segment(
            [pos2(x, rect.top() + 1.0), pos2(x, rect.bottom() - 1.0)],
            Stroke::new(1.5_f32, Color32::from_rgb(9, 9, 13)),
        );
    }
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, Color32::from_rgb(42, 42, 54)),
        egui::StrokeKind::Inside,
    );
}

fn show_drive_card(
    ui: &mut Ui,
    drive: &DriveTelemetry,
    selected: bool,
    actions: &mut MonitorUiActions,
) {
    let volume = &drive.volume;
    let smart = drive.smart.as_ref();
    let border = if selected { ACCENT_BRIGHT } else { CARD_BORDER };
    let frame = Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Заголовок: буква диска и метка + медиа-пилюля.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(volume.mount_name())
                        .size(16.0)
                        .color(WHITE)
                        .strong(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(if volume.label.is_empty() {
                            "БЕЗ МЕТКИ"
                        } else {
                            volume.label.as_str()
                        })
                        .size(11.5)
                        .color(MUTED),
                    )
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (status, fg, fill, outline) = capacity_status_badge(volume);
                    monitor_badge(ui, &status, fg, fill, outline);
                });
            });

            // Модель накопителя и файловая система.
            ui.horizontal(|ui| {
                let model = smart
                    .map(|info| info.model_or_placeholder())
                    .unwrap_or("ОЖИДАНИЕ SMART…");
                let response = ui
                    .add(egui::Label::new(RichText::new(model).size(11.5).color(TEXT)).truncate());
                response.on_hover_text(model);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    monitor_badge(
                        ui,
                        if volume.filesystem.is_empty() {
                            "ФС Н/Д"
                        } else {
                            volume.filesystem.as_str()
                        },
                        INSPECTOR_VALUE,
                        CARD_ALT,
                        Color32::from_rgb(54, 54, 68),
                    );
                });
            });
            ui.add_space(4.0);

            // Телеметрия SMART: статус, температура, ресурс, наработка.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                let media = smart.map_or(MediaKind::Unknown, |info| info.media);
                let (fg, fill, outline) = match media {
                    MediaKind::Nvme => (
                        ACCENT_BRIGHT,
                        Color32::from_rgb(46, 15, 21),
                        Color32::from_rgb(120, 30, 42),
                    ),
                    MediaKind::Unknown => (MUTED, CARD_ALT, Color32::from_rgb(48, 48, 60)),
                    _ => (INSPECTOR_VALUE, CARD_ALT, Color32::from_rgb(54, 54, 68)),
                };
                monitor_badge(ui, media.label(), fg, fill, outline);
                if let Some(partition) = smart
                    .map(|info| info.partition_style.trim())
                    .filter(|style| !style.is_empty())
                {
                    monitor_badge(
                        ui,
                        partition,
                        INSPECTOR_VALUE,
                        CARD_ALT,
                        Color32::from_rgb(54, 54, 68),
                    );
                }
                if let Some(bus) = smart
                    .map(|info| info.bus.trim())
                    .filter(|bus| !bus.is_empty())
                {
                    monitor_badge(
                        ui,
                        bus,
                        INSPECTOR_VALUE,
                        CARD_ALT,
                        Color32::from_rgb(54, 54, 68),
                    );
                }
                let health = smart.map_or(SmartHealth::Unknown, |info| info.health);
                let (fg, fill, outline) = smart_badge_colors(health);
                monitor_badge(ui, &format!("SMART: {}", health.label()), fg, fill, outline);
                if let Some(temperature) = smart.and_then(|info| info.temperature_c) {
                    let (fg, fill, outline) = temperature_colors(temperature);
                    monitor_badge(ui, &format!("{temperature} °C"), fg, fill, outline);
                }
                if let Some(remaining) = smart.and_then(|info| info.wear_remaining_percent) {
                    let (fg, fill, outline) = if remaining <= 10 {
                        smart_badge_colors(SmartHealth::Critical)
                    } else if remaining <= 20 {
                        smart_badge_colors(SmartHealth::Warning)
                    } else {
                        smart_badge_colors(SmartHealth::Ok)
                    };
                    monitor_badge(ui, &format!("РЕСУРС {remaining}%"), fg, fill, outline);
                }
                if let Some(hours) = smart.and_then(|info| info.power_on_hours) {
                    monitor_badge(
                        ui,
                        &format!("{hours} Ч"),
                        INSPECTOR_VALUE,
                        CARD_ALT,
                        Color32::from_rgb(54, 54, 68),
                    );
                }
            });
            ui.add_space(6.0);

            // Сегментированная полоса занятости тома.
            let used = volume.used_percent();
            paint_capacity_bar(ui, used);
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Свободно {:.1} ГБ из {:.0} ГБ",
                        volume.free_gib(),
                        volume.total_gib()
                    ))
                    .size(10.5)
                    .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("ЗАНЯТО {used:.1}%"))
                            .size(10.5)
                            .color(if used >= 90.0 {
                                ACCENT_BRIGHT
                            } else {
                                INSPECTOR_VALUE
                            })
                            .strong(),
                    );
                });
            });
            ui.add_space(8.0);
            show_drive_content_hud(
                ui,
                volume.letter,
                &drive.content,
                volume.used_bytes(),
                drive.content_scanning,
            );
        });

    let click = ui.interact(
        frame.response.rect,
        ui.id().with(("vd_monitor_drive", volume.letter)),
        Sense::click(),
    );
    if click.hovered() {
        if !selected {
            ui.painter().rect_stroke(
                frame.response.rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, ACCENT),
                egui::StrokeKind::Inside,
            );
        }
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if click.clicked() {
        actions.select = Some(volume.letter);
    }
    ui.add_space(8.0);
}

/// Высота ряда из пяти HUD-плиток содержимого диска.
const MONITOR_CONTENT_TILE_HEIGHT: f32 = 88.0;
/// Цвета пульсации рамки и иконок: тёмный crimson <-> яркий crimson для
/// пользовательских категорий и стально-янтарная пара для «Системы».
const TILE_CRIMSON_LOW: Color32 = Color32::from_rgb(0x5A, 0x16, 0x20);
const TILE_CRIMSON_HIGH: Color32 = Color32::from_rgb(0xC8, 0x1E, 0x2E);
const TILE_AMBER_LOW: Color32 = Color32::from_rgb(0x5A, 0x3C, 0x16);
const TILE_AMBER_HIGH: Color32 = Color32::from_rgb(0xD9, 0x8A, 0x2B);
/// Шаг фазы между соседними плитками: `phase = tile_index * 0.55`.
const TILE_WAVE_PHASE: f64 = 0.55;
/// Тёмный обсидиановый фон HUD-подсказки категории.
const TILE_TOOLTIP_BG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x13);
/// Рамка подсказки: crimson для пользовательских категорий и янтарная для
/// изолированного системного раздела.
const TILE_TOOLTIP_BORDER_USER: Color32 = Color32::from_rgb(0x9E, 0x1B, 0x28);
const TILE_TOOLTIP_BORDER_SYSTEM: Color32 = Color32::from_rgb(0xC4, 0x7A, 0x26);

/// Описание одной HUD-плитки для отрисовки.
struct ContentTileSpec {
    category: ContentCategory,
    bytes: u64,
    share_percent: f32,
    scanning: bool,
    /// Том уже просканирован: все пять плиток пульсируют.
    settled: bool,
    /// На плитку наведён курсор: рамка, свечение и иконка ярче.
    hovered: bool,
    index: usize,
}

/// Палитра пяти категорий: четыре оттенка crimson и приглушённый
/// стально-янтарный акцент для «Системы».
fn content_category_color(category: ContentCategory) -> Color32 {
    match category {
        ContentCategory::Video => Color32::from_rgb(229, 9, 20),
        ContentCategory::Pictures => Color32::from_rgb(236, 104, 124),
        ContentCategory::Music => Color32::from_rgb(202, 60, 124),
        ContentCategory::Documents => Color32::from_rgb(180, 96, 114),
        ContentCategory::System => Color32::from_rgb(186, 146, 84),
    }
}

fn content_rgba(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        alpha.clamp(0.0, 255.0).round() as u8,
    )
}

/// Линейная интерполяция цветов для пульсации рамки.
fn lerp_color(from: Color32, to: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| -> u8 {
        (a as f32 + (b as f32 - a as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        channel(from.r(), to.r()),
        channel(from.g(), to.g()),
        channel(from.b(), to.b()),
    )
}

/// Подбирает кегль под ширину плитки без дорогой раскладки текста:
/// средняя ширина символа Segoe UI для кириллицы и цифр ~0.62 em.
fn fitted_font_size(text: &str, max_width: f32, max_size: f32, min_size: f32) -> f32 {
    let chars = text.chars().count().max(1) as f32;
    (max_width / (chars * 0.62)).clamp(min_size, max_size)
}

/// Размер в человекочитаемом виде: `0 Б`, `12.8 ГБ`, `340 ГБ`, `1.42 ТБ`.
fn format_drive_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    if bytes == 0 {
        return "0 Б".to_string();
    }
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} Б")
    } else if value < KIB * KIB {
        format!("{:.0} КБ", value / KIB)
    } else if value < KIB * KIB * KIB {
        let mb = value / (KIB * KIB);
        if mb < 100.0 {
            format!("{mb:.1} МБ")
        } else {
            format!("{mb:.0} МБ")
        }
    } else if value < KIB * KIB * KIB * KIB {
        let gb = value / (KIB * KIB * KIB);
        if gb < 100.0 {
            format!("{gb:.1} ГБ")
        } else {
            format!("{gb:.0} ГБ")
        }
    } else {
        let tb = value / (KIB * KIB * KIB * KIB);
        if tb < 100.0 {
            format!("{tb:.2} ТБ")
        } else {
            format!("{tb:.1} ТБ")
        }
    }
}

/// Доля занятого места в процентах для плитки (компактно).
fn format_content_share(percent: f32) -> String {
    if percent <= 0.0 {
        "0%".to_string()
    } else if percent < 1.0 {
        "<1%".to_string()
    } else if percent < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// Пять векторных HUD-плиток внутри карточки диска: заголовок с индикатором
/// сканирования и ряд из 5 плиток фиксированной высоты.
fn show_drive_content_hud(
    ui: &mut Ui,
    drive_letter: char,
    content: &DriveContentUsage,
    used_bytes: u64,
    scanning: bool,
) {
    let now = ui.input(|input| input.time);
    let settled = content.done && !scanning;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
        ui.label(RichText::new("СОДЕРЖИМОЕ ДИСКА").size(9.5).color(MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (text, color) = if scanning {
                let dots = ((now * 2.5) as usize) % 4;
                (format!("• СКАН{}", ".".repeat(dots)), ACCENT_BRIGHT)
            } else if content.done {
                ("● ГОТОВО".to_string(), MONITOR_GREEN)
            } else {
                ("○ ОЖИДАНИЕ".to_string(), MUTED)
            };
            ui.label(RichText::new(text).size(9.5).color(color));
        });
    });
    ui.add_space(4.0);

    let gap = 4.0;
    let (row_rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), MONITOR_CONTENT_TILE_HEIGHT),
        Sense::hover(),
    );
    let tile_width = ((row_rect.width() - gap * 4.0) / 5.0).max(8.0);
    let painter = ui.painter().clone();
    for (index, category) in ContentCategory::ALL.into_iter().enumerate() {
        let tile_rect = Rect::from_min_size(
            pos2(
                row_rect.left() + index as f32 * (tile_width + gap),
                row_rect.top(),
            ),
            vec2(tile_width, row_rect.height()),
        );
        let spec = ContentTileSpec {
            category,
            bytes: content.bytes_for(category),
            share_percent: content.share_percent(category, used_bytes),
            scanning,
            settled,
            hovered: false,
            index,
        };
        let response = ui.interact(
            tile_rect,
            ui.id()
                .with(("vd_monitor_content_tile", drive_letter, category)),
            Sense::hover(),
        );
        let spec = ContentTileSpec {
            hovered: response.hovered(),
            ..spec
        };
        paint_content_tile(&painter, tile_rect, &spec, now);
        show_content_tile_tooltip(response, spec.category, spec.bytes, spec.share_percent);
    }
}

/// Наборы, показываемые в HUD-подсказке: расширения пользовательских
/// категорий и изолированные системные пути/файлы.
fn content_tooltip_items(category: ContentCategory) -> &'static [&'static str] {
    match category {
        ContentCategory::Video => &[
            ".MP4", ".MKV", ".AVI", ".MOV", ".WMV", ".WEBM", ".FLV", ".M4V", ".TS", ".MPG", ".MPEG",
        ],
        ContentCategory::Pictures => &[
            ".JPG", ".JPEG", ".PNG", ".WEBP", ".GIF", ".BMP", ".HEIC", ".HEIF", ".RAW", ".CR2",
            ".NEF", ".ARW", ".TIFF", ".SVG",
        ],
        ContentCategory::Music => &[
            ".MP3", ".FLAC", ".WAV", ".OGG", ".AAC", ".M4A", ".WMA", ".OPUS", ".ALAC",
        ],
        ContentCategory::Documents => &[
            ".PDF", ".DOC", ".DOCX", ".XLS", ".XLSX", ".PPT", ".PPTX", ".TXT", ".RTF", ".MD",
            ".EPUB", ".FB2", ".CSV",
        ],
        ContentCategory::System => &[
            "Windows",
            "WinSxS",
            "Program Files",
            "ProgramData",
            "AppData",
            "$RECYCLE.BIN",
            "System Volume Info",
            "Recovery",
            "pagefile.sys",
            "hiberfil.sys",
            "swapfile.sys",
            "FILE_ATTRIBUTE_SYSTEM",
        ],
    }
}

/// Кастомная тёмно-обсидиановая HUD-подсказка плитки: заголовок с размером,
/// пояснение и обёрнутые pill-чипы расширений либо системных путей.
fn show_content_tile_tooltip(
    response: egui::Response,
    category: ContentCategory,
    bytes: u64,
    share_percent: f32,
) {
    let accent = content_category_color(category);
    let is_system = category == ContentCategory::System;
    let border = if is_system {
        TILE_TOOLTIP_BORDER_SYSTEM
    } else {
        TILE_TOOLTIP_BORDER_USER
    };
    let size_color = if is_system {
        TILE_AMBER_HIGH
    } else {
        Color32::from_rgb(255, 138, 150)
    };
    let title = if is_system {
        "СИСТЕМНЫЙ РАЗДЕЛ // СИСТЕМА".to_string()
    } else {
        format!("КАТЕГОРИЯ // {}", category.label().to_uppercase())
    };
    let explanation = if is_system {
        "Изолированный объём системных папок и скрытых файлов ОС на этом диске:"
    } else {
        "Учитываются только пользовательские файлы (системные каталоги исключены):"
    };
    let items = content_tooltip_items(category);
    let body_color = Color32::from_rgb(184, 184, 198);

    response.on_hover_ui(|ui| {
        ui.set_max_width(300.0);
        egui::Frame::new()
            .fill(TILE_TOOLTIP_BG)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(5))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(280.0);
                ui.spacing_mut().item_spacing = vec2(0.0, 6.0);

                // Заголовок: цветной маркер, название раздела и размер справа.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                    let (marker, _) = ui.allocate_exact_size(vec2(3.0, 12.0), Sense::hover());
                    ui.painter()
                        .rect_filled(marker, CornerRadius::same(1), accent);
                    ui.add(
                        egui::Label::new(RichText::new(&title).size(10.5).color(WHITE).strong())
                            .truncate(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format_drive_bytes(bytes))
                                .size(11.0)
                                .color(size_color)
                                .strong(),
                        );
                    });
                });

                // Тонкая тонированная линия-разделитель.
                let (divider, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                ui.painter()
                    .rect_filled(divider, CornerRadius::ZERO, content_rgba(border, 85.0));
                ui.label(
                    RichText::new(format!(
                        "ДОЛЯ ОТ ЗАНЯТОГО МЕСТА // {}",
                        format_content_share(share_percent)
                    ))
                    .size(8.5)
                    .color(content_rgba(accent, 220.0)),
                );

                ui.add(
                    egui::Label::new(RichText::new(explanation).size(9.5).color(body_color)).wrap(),
                );

                // Pill-чипы расширений или исключённых системных путей.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                    ui.set_max_width(280.0);
                    for item in items {
                        egui::Frame::new()
                            .fill(Color32::from_rgb(17, 18, 25))
                            .stroke(Stroke::new(1.0_f32, content_rgba(border, 115.0)))
                            .corner_radius(CornerRadius::same(3))
                            .inner_margin(Margin::symmetric(5, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(*item)
                                        .size(9.0)
                                        .color(Color32::from_rgb(210, 210, 224)),
                                );
                            });
                    }
                });
            });
    });
}

/// Рисует одну плитку: тёмный фон с вуалью, верхний бейдж с векторной
/// иконкой и крупным размером, подпись, долю и бегущую полосу заполнения.
fn paint_content_tile(painter: &egui::Painter, rect: Rect, spec: &ContentTileSpec, now: f64) {
    let accent = content_category_color(spec.category);
    let wave_color = ACCENT_BRIGHT;
    // Сдвиг фазы на 0.55 рад на плитку: волна идёт слева направо по всем
    // пяти категориям, а не только по одной «главной».
    let phase = spec.index as f64 * TILE_WAVE_PHASE;
    let wave = ((now * 1.9 - phase).sin() * 0.5 + 0.5) as f32;
    let pulse = ((now * 2.2 - phase).sin() * 0.5 + 0.5) as f32;
    let (border_low, border_high) = if spec.category == ContentCategory::System {
        (TILE_AMBER_LOW, TILE_AMBER_HIGH)
    } else {
        (TILE_CRIMSON_LOW, TILE_CRIMSON_HIGH)
    };
    let pulse_color = lerp_color(border_low, border_high, pulse);
    let hover_glow = lerp_color(border_high, Color32::WHITE, 0.22);
    let corner = CornerRadius::same(5);

    // 1. Обсидиановый фон и цветная вуаль.
    painter.rect_filled(rect, corner, Color32::from_rgb(11, 11, 16));
    let veil_alpha = if spec.scanning {
        8.0 + wave * 26.0
    } else if spec.settled {
        6.0 + pulse * 22.0
    } else {
        0.0
    };
    if veil_alpha > 0.5 {
        let veil = if spec.scanning {
            wave_color
        } else if spec.settled {
            pulse_color
        } else {
            accent
        };
        painter.rect_filled(rect, corner, content_rgba(veil, veil_alpha));
    }
    // Наведение: лёгкая тёплая вуаль, чтобы плитка отзывалась на курсор.
    if spec.hovered {
        painter.rect_filled(rect, corner, content_rgba(border_high, 24.0));
    }

    // 2. Во время сканирования — бегущий crimson-блик внутри плитки.
    if spec.scanning && rect.width() > 10.0 {
        let sweep = ((now * 0.55 + spec.index as f64 * 0.2) % 1.0) as f32;
        let x = rect.left() + rect.width() * sweep;
        let sheen = Rect::from_min_max(
            pos2((x - 5.0).max(rect.left() + 1.0), rect.top() + 2.0),
            pos2((x + 5.0).min(rect.right() - 1.0), rect.bottom() - 2.0),
        );
        painter.rect_filled(sheen, CornerRadius::same(3), content_rgba(wave_color, 16.0));
    }

    // 3. Верхний бейдж: иконка и крупный размер внутри одного прямоугольника.
    let pad = (rect.width() * 0.075).clamp(2.5, 5.0);
    let badge = Rect::from_min_size(
        rect.min + vec2(pad, pad),
        vec2((rect.width() - pad * 2.0).max(4.0), 38.0),
    );
    painter.rect_filled(badge, CornerRadius::same(3), Color32::from_rgb(7, 7, 11));
    let badge_tint = if spec.settled {
        10.0 + pulse * 16.0
    } else {
        14.0
    };
    painter.rect_filled(
        badge,
        CornerRadius::same(3),
        content_rgba(accent, badge_tint),
    );
    let badge_border = if spec.hovered {
        border_high
    } else if spec.scanning {
        lerp_color(TILE_CRIMSON_LOW, TILE_CRIMSON_HIGH, wave)
    } else if spec.settled {
        pulse_color
    } else {
        content_rgba(accent, 90.0)
    };
    painter.rect_stroke(
        badge,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, badge_border),
        egui::StrokeKind::Inside,
    );
    let icon_side = (badge.width() * 0.38).clamp(13.0, 20.0);
    let icon_rect = Rect::from_center_size(
        pos2(badge.center().x, badge.top() + 3.0 + icon_side * 0.5),
        vec2(icon_side, icon_side),
    );
    let icon_alpha = if spec.hovered {
        240.0
    } else if spec.scanning {
        185.0 + wave * 60.0
    } else if spec.settled {
        180.0 + pulse * 75.0
    } else {
        205.0
    };
    paint_content_icon(
        painter,
        icon_rect,
        spec.category,
        content_rgba(accent, icon_alpha),
        now,
        spec.scanning || spec.settled || spec.hovered,
    );

    let size_text = format_drive_bytes(spec.bytes);
    let size_font = fitted_font_size(&size_text, (badge.width() - 6.0).max(6.0), 11.5, 7.0);
    painter.text(
        pos2(badge.center().x, badge.bottom() - 10.5),
        Align2::CENTER_CENTER,
        &size_text,
        FontId::proportional(size_font),
        Color32::from_rgb(246, 246, 250),
    );

    // 4. Подпись категории и доля занятого места.
    let label = spec.category.label();
    let label_font = fitted_font_size(label, (rect.width() - 5.0).max(6.0), 10.0, 6.5);
    let label_color = if spec.settled || spec.hovered {
        WHITE
    } else {
        Color32::from_rgb(206, 206, 218)
    };
    painter.text(
        pos2(rect.center().x, badge.bottom() + 10.5),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(label_font),
        label_color,
    );

    let share_text = format_content_share(spec.share_percent);
    let share_font = fitted_font_size(&share_text, (rect.width() - 6.0).max(6.0), 9.0, 7.0);
    let share_color = if spec.settled || spec.hovered {
        content_rgba(accent, 245.0)
    } else {
        MUTED
    };
    painter.text(
        pos2(rect.center().x, rect.bottom() - 18.0),
        Align2::CENTER_CENTER,
        &share_text,
        FontId::proportional(share_font),
        share_color,
    );

    // 5. Полоса заполнения внизу плитки: доля от занятого места тома
    // с бегущим бликом.
    let track = Rect::from_min_max(
        pos2(rect.left() + 4.0, rect.bottom() - 7.0),
        pos2(rect.right() - 4.0, rect.bottom() - 4.0),
    );
    if track.width() > 2.0 {
        painter.rect_filled(track, CornerRadius::same(1), Color32::from_rgb(26, 26, 35));
        let fraction = (spec.share_percent / 100.0).clamp(0.0, 1.0);
        let mut fill_width = track.width() * fraction;
        // Даже очень маленькая, но ненулевая категория остаётся видимой.
        if spec.bytes > 0 {
            fill_width = fill_width.max(1.6_f32.min(track.width()));
        }
        if fill_width > 0.5 {
            let fill_rect = Rect::from_min_size(track.min, vec2(fill_width, track.height()));
            // Плавная пульсация яркости полосы синхронно с рамкой плитки.
            let fill_color = if spec.hovered {
                lerp_color(accent, Color32::WHITE, 0.28)
            } else if spec.settled {
                lerp_color(accent, Color32::WHITE, 0.05 + pulse * 0.22)
            } else {
                accent
            };
            painter.rect_filled(fill_rect, CornerRadius::same(1), fill_color);
            let travel = (fill_width - 2.4).max(0.0);
            let shimmer_x =
                track.left() + ((now * 0.45 + spec.index as f64 * 0.23) % 1.0) as f32 * travel;
            let shimmer_alpha = if spec.settled {
                120.0 + pulse * 80.0
            } else {
                140.0
            };
            painter.rect_filled(
                Rect::from_min_size(pos2(shimmer_x, track.top()), vec2(2.4, track.height())),
                CornerRadius::same(1),
                content_rgba(Color32::from_rgb(255, 226, 230), shimmer_alpha),
            );
        }
    }

    // 6. Рамка и внешнее свечение: после сканирования пульсируют ВСЕ пять
    // плиток (crimson у медиа, стально-янтарный у «Системы»), во время
    // сканирования по ним идёт общая crimson-волна.
    let border = if spec.hovered {
        border_high
    } else if spec.scanning {
        lerp_color(TILE_CRIMSON_LOW, TILE_CRIMSON_HIGH, wave)
    } else if spec.settled {
        pulse_color
    } else {
        Color32::from_rgb(33, 33, 45)
    };
    let halo_alpha = if spec.hovered {
        95.0 + pulse * 26.0
    } else if spec.scanning {
        16.0 + wave * 44.0
    } else if spec.settled {
        10.0 + pulse * 36.0
    } else {
        0.0
    };
    if halo_alpha > 0.5 {
        let halo_color = if spec.hovered {
            hover_glow
        } else if spec.scanning {
            wave_color
        } else {
            border_high
        };
        painter.rect_stroke(
            rect.expand(1.5),
            CornerRadius::same(6),
            Stroke::new(1.5_f32, content_rgba(halo_color, halo_alpha)),
            egui::StrokeKind::Middle,
        );
    }
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
}

/// Минималистичные векторные иконки категорий, нарисованные только
/// средствами `egui::Painter`: без растровых ассетов и шрифтовых глифов.
fn paint_content_icon(
    painter: &egui::Painter,
    rect: Rect,
    category: ContentCategory,
    color: Color32,
    now: f64,
    animate: bool,
) {
    let side = rect.width().min(rect.height());
    let stroke = Stroke::new((side * 0.07).clamp(1.1, 1.7), color);
    let center = rect.center();
    match category {
        ContentCategory::Video => {
            let frame = rect.shrink(side * 0.06);
            painter.rect_stroke(
                frame,
                CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            let play = vec![
                center + vec2(-side * 0.11, -side * 0.15),
                center + vec2(-side * 0.11, side * 0.15),
                center + vec2(side * 0.17, 0.0),
            ];
            painter.add(Shape::convex_polygon(play, color, Stroke::NONE));
            // Перфорация киноплёнки по краям кадра.
            for offset in [-0.26_f32, 0.26] {
                let x = center.x + side * offset;
                painter.line_segment(
                    [
                        pos2(x, frame.top() + side * 0.06),
                        pos2(x, frame.top() + side * 0.14),
                    ],
                    Stroke::new(stroke.width * 0.8, color),
                );
                painter.line_segment(
                    [
                        pos2(x, frame.bottom() - side * 0.14),
                        pos2(x, frame.bottom() - side * 0.06),
                    ],
                    Stroke::new(stroke.width * 0.8, color),
                );
            }
        }
        ContentCategory::Pictures => {
            let frame = rect.shrink(side * 0.06);
            painter.rect_stroke(
                frame,
                CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            // Солнце в правом верхнем углу.
            painter.circle_filled(
                pos2(frame.right() - side * 0.22, frame.top() + side * 0.23),
                (side * 0.075).max(1.2),
                color,
            );
            // Горы: две вершины с заливкой у нижней кромки кадра.
            let base = frame.bottom() - side * 0.08;
            let mountains = vec![
                pos2(frame.left() + side * 0.08, base),
                pos2(frame.left() + side * 0.36, frame.top() + side * 0.42),
                pos2(frame.left() + side * 0.52, base - side * 0.12),
                pos2(frame.left() + side * 0.66, frame.top() + side * 0.5),
                pos2(frame.right() - side * 0.06, base),
            ];
            painter.add(Shape::convex_polygon(
                mountains,
                content_rgba(color, 190.0),
                Stroke::NONE,
            ));
        }
        ContentCategory::Music => {
            // Эквалайзер: пять столбиков, слегка дышащих при анимации.
            let pattern = [0.34_f32, 0.62, 0.46, 0.82, 0.52];
            for (index, base) in pattern.into_iter().enumerate() {
                let breathe = if animate {
                    (now * 4.2 + index as f64 * 0.85).sin() as f32 * 0.12
                } else {
                    0.0
                };
                let height = side * (base + breathe).clamp(0.18, 0.9);
                let x = center.x + side * (-0.34 + index as f32 * 0.17);
                painter.line_segment(
                    [
                        pos2(x, center.y + height * 0.5),
                        pos2(x, center.y - height * 0.5),
                    ],
                    Stroke::new((side * 0.1).clamp(1.4, 2.4), color),
                );
            }
        }
        ContentCategory::Documents => {
            // Лист с загнутым уголком.
            let left = center.x - side * 0.28;
            let right = center.x + side * 0.28;
            let top = center.y - side * 0.36;
            let bottom = center.y + side * 0.36;
            let fold = side * 0.2;
            let sheet = vec![
                pos2(left, top),
                pos2(right - fold, top),
                pos2(right, top + fold),
                pos2(right, bottom),
                pos2(left, bottom),
            ];
            painter.add(Shape::closed_line(sheet, stroke));
            painter.add(Shape::line(
                vec![
                    pos2(right - fold, top),
                    pos2(right - fold, top + fold),
                    pos2(right, top + fold),
                ],
                stroke,
            ));
            for row in 0..3 {
                let y = top + side * (0.42 + row as f32 * 0.14);
                let end = if row == 2 {
                    right - side * 0.2
                } else {
                    right - side * 0.1
                };
                painter.line_segment(
                    [pos2(left + side * 0.1, y), pos2(end, y)],
                    Stroke::new(stroke.width * 0.8, color),
                );
            }
        }
        ContentCategory::System => {
            // Тактический щит с шестерёнкой внутри.
            let top = center.y - side * 0.38;
            let bottom = center.y + side * 0.38;
            let half = side * 0.3;
            let shield = vec![
                pos2(center.x, top),
                pos2(center.x + half, top + side * 0.14),
                pos2(center.x + half, center.y + side * 0.04),
                pos2(center.x, bottom),
                pos2(center.x - half, center.y + side * 0.04),
                pos2(center.x - half, top + side * 0.14),
            ];
            painter.add(Shape::closed_line(shield, stroke));
            let gear_center = pos2(center.x, center.y + side * 0.01);
            let gear_radius = side * 0.115;
            painter.circle_stroke(
                gear_center,
                gear_radius,
                Stroke::new(stroke.width * 0.85, color),
            );
            let tooth = (side * 0.2).max(1.8);
            for step in 0..8 {
                let angle = step as f32 * std::f32::consts::TAU / 8.0;
                let direction = vec2(angle.cos(), angle.sin());
                painter.line_segment(
                    [
                        gear_center + direction * gear_radius,
                        gear_center + direction * tooth,
                    ],
                    Stroke::new(stroke.width * 0.85, color),
                );
            }
            painter.circle_filled(gear_center, (side * 0.035).max(0.9), color);
        }
    }
}

fn show_monitor_inspector(ui: &mut Ui, app: &mut VideoDupesApp, actions: &mut MonitorUiActions) {
    let selected = app.system.monitor.selected_drive();
    let monitor = &app.system.monitor;
    let total_drives = monitor.volumes.len();
    let smart_count = monitor.smart.len();
    let problems = monitor.problem_drives();
    let mut telemetry: Vec<(&str, String, bool)> = vec![
        ("ДИСКОВ В СИСТЕМЕ", total_drives.to_string(), false),
        ("SMART-ОТВЕТОВ", smart_count.to_string(), smart_count > 0),
        ("ПРОБЛЕМНЫХ SMART", problems.to_string(), problems > 0),
        (
            "ПРАВА",
            if monitor.elevated {
                "АДМИНИСТРАТОР".to_string()
            } else {
                "СТАНДАРТ".to_string()
            },
            monitor.elevated,
        ),
    ];
    if let Some(updated) = &monitor.last_smart_update {
        telemetry.push(("ОБНОВЛЕНО", updated.clone(), false));
    }
    let spec = SharedInspectorSpec {
        badge: if selected.is_some() {
            "● ДИСК ВЫБРАН"
        } else {
            "○ ДИСК НЕ ВЫБРАН"
        },
        selected: selected.is_some(),
        monitor_mode: "SMART / ТЕЛЕМЕТРИЯ",
        cache_present: smart_count > 0,
        is_scanning: monitor.worker_running,
        scroll_id: "vd_monitor_inspector_scroll",
        telemetry: &telemetry,
        help_title: "SMART: Get-PhysicalDisk + Get-StorageReliabilityCounter",
        help_body: "Фоновый PowerShell-воркер с CREATE_NO_WINDOW сопоставляет буквы томов с физическими дисками. Показания температуры, остатка ресурса, наработки и ошибок зависят от поддержки счётчиков конкретным накопителем; отсутствующие значения помечаются «Н/Д», а не нулём.",
    };

    let mut analyze = None;
    let mut open = None;
    let mut copy = None;
    let elevated = monitor.elevated;
    shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |ui| {
        if let Some(drive) = &selected {
            show_monitor_inspector_details(ui, drive, elevated, &mut analyze, &mut open, &mut copy);
        }
    });
    if let Some(letter) = analyze {
        actions.analyze = Some(letter);
    }
    if let Some(root) = open {
        actions.open_explorer = Some(root);
    }
    if let Some(text) = copy {
        actions.copy_drive = Some(text);
    }
}

/// Строка диагностики: пустые и недоступные значения не выводятся вовсе,
/// чтобы в Инспекторе не оставалось строк «Н/Д».
fn monitor_detail_row(ui: &mut Ui, label: &str, value: Option<String>) {
    if let Some(value) = value.filter(|text| !text.trim().is_empty()) {
        appdata_inspector_row(ui, label, &value);
    }
}

/// Текстовая сводка выбранного тома для буфера обмена. Включает только
/// реально полученные поля.
fn monitor_drive_diagnostics(drive: &DriveTelemetry) -> String {
    let volume = &drive.volume;
    let smart = drive.smart.as_ref();
    let mut out = String::new();
    out.push_str(&format!(
        "ТОМ {} {}\n",
        volume.mount_name(),
        if volume.label.is_empty() {
            "БЕЗ МЕТКИ"
        } else {
            volume.label.as_str()
        }
    ));
    if let Some(info) = smart
        && info.has_model()
    {
        out.push_str(&format!("МОДЕЛЬ: {}\n", info.model));
    }
    if !volume.filesystem.trim().is_empty() {
        out.push_str(&format!("ФАЙЛОВАЯ СИСТЕМА: {}\n", volume.filesystem));
    }
    if let Some(style) = smart
        .map(|info| info.partition_style.trim())
        .filter(|style| !style.is_empty())
    {
        out.push_str(&format!("ТАБЛИЦА РАЗДЕЛОВ: {style}\n"));
    }
    if let Some(bus) = smart
        .map(|info| info.bus.trim())
        .filter(|bus| !bus.is_empty())
    {
        out.push_str(&format!("ШИНА: {bus}\n"));
    }
    if volume.cluster_bytes > 0 {
        out.push_str(&format!("КЛАСТЕР: {}\n", format_size(volume.cluster_bytes)));
    }
    if volume.sector_bytes > 0 {
        out.push_str(&format!("СЕКТОР: {}\n", format_size(volume.sector_bytes)));
    }
    if volume.serial != 0 {
        out.push_str(&format!(
            "СЕРИЙНЫЙ НОМЕР: {:04X}-{:04X}\n",
            volume.serial >> 16,
            volume.serial & 0xFFFF
        ));
    }
    out.push_str(&format!(
        "ОБЪЁМ: {}; свободно {}; занято {:.1}%\n",
        format_size(volume.total_bytes),
        format_size(volume.free_bytes),
        volume.used_percent()
    ));
    if let Some(info) = smart {
        if let Some(size) = info.size_bytes {
            out.push_str(&format!("ФИЗИЧЕСКИЙ ОБЪЁМ: {}\n", format_size(size)));
        }
        if !info.firmware.trim().is_empty() {
            out.push_str(&format!("ПРОШИВКА: {}\n", info.firmware));
        }
        out.push_str(&format!("SMART: {}\n", info.health.label()));
        if let Some(value) = info.temperature_c {
            out.push_str(&format!("ТЕМПЕРАТУРА: {value} °C\n"));
        }
        if let Some(value) = info.wear_remaining_percent {
            out.push_str(&format!("ОСТАТОК РЕСУРСА SSD: {value}%\n"));
        }
        if let Some(value) = info.power_on_hours {
            out.push_str(&format!("НАРАБОТКА: {value} ч\n"));
        }
        if info.read_errors.is_some() || info.write_errors.is_some() {
            out.push_str(&format!(
                "ОШИБКИ ЧТЕНИЯ / ЗАПИСИ: {} / {}\n",
                info.read_errors
                    .map_or_else(|| "—".to_string(), |v| v.to_string()),
                info.write_errors
                    .map_or_else(|| "—".to_string(), |v| v.to_string())
            ));
        }
        if info.uncorrected_read_errors.is_some() || info.uncorrected_write_errors.is_some() {
            out.push_str(&format!(
                "НЕИСПРАВЛЕННЫЕ ОШИБКИ: {} / {}\n",
                info.uncorrected_read_errors
                    .map_or_else(|| "—".to_string(), |v| v.to_string()),
                info.uncorrected_write_errors
                    .map_or_else(|| "—".to_string(), |v| v.to_string())
            ));
        }
    }
    out
}

fn show_monitor_inspector_details(
    ui: &mut Ui,
    drive: &DriveTelemetry,
    elevated: bool,
    analyze: &mut Option<char>,
    open: &mut Option<PathBuf>,
    copy: &mut Option<String>,
) {
    let volume = &drive.volume;
    let smart = drive.smart.as_ref();
    ui.add_space(3.0);
    ui.label(
        RichText::new(format!(
            "{} {}",
            volume.mount_name(),
            if volume.label.is_empty() {
                "БЕЗ МЕТКИ"
            } else {
                volume.label.as_str()
            }
        ))
        .size(14.0)
        .color(WHITE)
        .strong(),
    );
    let model = smart.map_or("ОЖИДАНИЕ SMART…", |info| {
        info.model_or_placeholder()
    });
    ui.add(egui::Label::new(RichText::new(model).size(11.0).color(MUTED)).wrap());
    ui.add_space(3.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
        let health = smart.map_or(SmartHealth::Unknown, |info| info.health);
        let (fg, fill, outline) = smart_badge_colors(health);
        monitor_badge(ui, &format!("SMART: {}", health.label()), fg, fill, outline);
        let media = smart.map_or(MediaKind::Unknown, |info| info.media);
        monitor_badge(
            ui,
            media.label(),
            ACCENT_BRIGHT,
            Color32::from_rgb(46, 15, 21),
            Color32::from_rgb(120, 30, 42),
        );
        if let Some(temperature) = smart.and_then(|info| info.temperature_c) {
            let (fg, fill, outline) = temperature_colors(temperature);
            monitor_badge(ui, &format!("{temperature} °C"), fg, fill, outline);
        }
    });
    if smart.is_none() {
        ui.add_space(3.0);
        ui.label(
            RichText::new(if elevated {
                "SMART-счётчики недоступны для этого накопителя."
            } else {
                "SMART-счётчики недоступны: запустите программу от имени администратора."
            })
            .size(10.5)
            .color(MONITOR_AMBER),
        );
    }
    ui.add_space(4.0);

    monitor_info_rows(ui, drive);
    ui.add_space(4.0);
    if outline_button_full(ui, "АНАЛИЗ МЕСТА НА ДИСКЕ").clicked() {
        *analyze = Some(volume.letter);
    }
    ui.add_space(4.0);
    if outline_button_full(ui, "ОТКРЫТЬ В ПРОВОДНИКЕ").clicked() {
        *open = Some(PathBuf::from(&volume.root));
    }
    ui.add_space(4.0);
    if outline_button_full(ui, "КОПИРОВАТЬ ДИАГНОСТИКУ").clicked() {
        *copy = Some(monitor_drive_diagnostics(drive));
    }
}

/// Реальные диагностические строки тома и накопителя. Каждая строка
/// добавляется только при наличии значения.
fn monitor_info_rows(ui: &mut Ui, drive: &DriveTelemetry) {
    let volume = &drive.volume;
    let smart = drive.smart.as_ref();
    monitor_detail_row(
        ui,
        "ФАЙЛОВАЯ СИСТЕМА",
        Some(volume.filesystem.clone()).filter(|value| !value.trim().is_empty()),
    );
    monitor_detail_row(
        ui,
        "ТАБЛИЦА РАЗДЕЛОВ",
        smart.and_then(|info| {
            let style = info.partition_style.trim();
            (!style.is_empty()).then(|| style.to_string())
        }),
    );
    monitor_detail_row(
        ui,
        "ШИНА / ИНТЕРФЕЙС",
        smart.and_then(|info| {
            let bus = info.bus.trim();
            (!bus.is_empty()).then(|| bus.to_string())
        }),
    );
    monitor_detail_row(
        ui,
        "ОБЪЁМ",
        Some(format!(
            "{}; свободно {}; занято {:.1}%",
            format_size(volume.total_bytes),
            format_size(volume.free_bytes),
            volume.used_percent()
        )),
    );
    monitor_detail_row(
        ui,
        "РАЗМЕР КЛАСТЕРА",
        (volume.cluster_bytes > 0).then(|| format_size(volume.cluster_bytes)),
    );
    monitor_detail_row(
        ui,
        "РАЗМЕР СЕКТОРА",
        (volume.sector_bytes > 0).then(|| format_size(volume.sector_bytes)),
    );
    monitor_detail_row(
        ui,
        "СЕРИЙНЫЙ НОМЕР ТОМА",
        (volume.serial != 0)
            .then(|| format!("{:04X}-{:04X}", volume.serial >> 16, volume.serial & 0xFFFF)),
    );
    if let Some(info) = smart {
        monitor_detail_row(ui, "ФИЗИЧЕСКИЙ ОБЪЁМ", info.size_bytes.map(format_size));
        monitor_detail_row(
            ui,
            "ПРОШИВКА",
            (!info.firmware.trim().is_empty()).then(|| info.firmware.clone()),
        );
        monitor_detail_row(
            ui,
            "ТЕМПЕРАТУРА",
            info.temperature_c.map(|value| format!("{value} °C")),
        );
        monitor_detail_row(
            ui,
            "ОСТАТОК РЕСУРСА SSD",
            info.wear_remaining_percent.map(|value| format!("{value}%")),
        );
        monitor_detail_row(
            ui,
            "ИЗНОС",
            info.wear_used_percent().map(|value| format!("{value}%")),
        );
        monitor_detail_row(
            ui,
            "НАРАБОТКА",
            info.power_on_hours.map(|value| format!("{value} ч")),
        );
        match (info.read_errors, info.write_errors) {
            (Some(read), Some(write)) => monitor_detail_row(
                ui,
                "ОШИБКИ ЧТЕНИЯ / ЗАПИСИ",
                Some(format!("{read} / {write}")),
            ),
            (Some(read), None) => monitor_detail_row(ui, "ОШИБКИ ЧТЕНИЯ", Some(read.to_string())),
            (None, Some(write)) => monitor_detail_row(ui, "ОШИБКИ ЗАПИСИ", Some(write.to_string())),
            (None, None) => {}
        }
        match (info.uncorrected_read_errors, info.uncorrected_write_errors) {
            (Some(read), Some(write)) => monitor_detail_row(
                ui,
                "НЕИСПРАВЛЕННЫЕ ОШИБКИ",
                Some(format!("{read} / {write}")),
            ),
            (Some(read), None) => {
                monitor_detail_row(ui, "НЕИСПРАВЛЕННЫЕ ОШИБКИ ЧТЕНИЯ", Some(read.to_string()))
            }
            (None, Some(write)) => {
                monitor_detail_row(ui, "НЕИСПРАВЛЕННЫЕ ОШИБКИ ЗАПИСИ", Some(write.to_string()))
            }
            (None, None) => {}
        }
    }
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
        assert!(!state.selected[SystemCategory::Hibernation.index()]);
        assert!(!state.selected[SystemCategory::ComponentStore.index()]);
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

    #[test]
    fn monitor_workspace_renders_gauges_cards_and_inspector() {
        let ctx = egui::Context::default();
        let mut app = crate::gui::tests::empty_test_app();
        app.active_tab = AppTab::System;
        app.last_sys_tab = AppTab::System;
        app.system.appdata_active = false;
        app.system.monitor_active = true;
        app.system.monitor.ensure_baseline();
        // В тесте не запускаем реальный PowerShell-воркер.
        app.system.monitor.smart_loaded = true;
        app.system.monitor.worker_running = false;

        app.system.monitor.volumes = vec![
            crate::disk_health::VolumeTelemetry {
                letter: 'Q',
                root: r"Q:\".to_string(),
                label: "SYSTEM".to_string(),
                filesystem: "NTFS".to_string(),
                total_bytes: 1_000_000_000_000,
                free_bytes: 120_000_000_000,
                cluster_bytes: 4096,
                sector_bytes: 512,
                serial: 0x1234_5678,
            },
            crate::disk_health::VolumeTelemetry {
                letter: 'R',
                root: r"R:\".to_string(),
                label: "ARCHIVE".to_string(),
                filesystem: "exFAT".to_string(),
                total_bytes: 2_000_000_000_000,
                free_bytes: 1_500_000_000_000,
                ..Default::default()
            },
        ];
        app.system.monitor.smart.clear();
        app.system.monitor.smart.insert(
            'Q',
            crate::disk_health::SmartInfo {
                model: "Test NVMe 1TB".to_string(),
                bus: "NVMe".to_string(),
                media: MediaKind::Nvme,
                health: SmartHealth::Ok,
                temperature_c: Some(38),
                wear_remaining_percent: Some(95),
                power_on_hours: Some(1234),
                read_errors: Some(0),
                write_errors: Some(0),
                ..Default::default()
            },
        );
        app.system.monitor.smart.insert(
            'R',
            crate::disk_health::SmartInfo {
                model: "Test HDD 2TB".to_string(),
                bus: "USB".to_string(),
                media: MediaKind::Usb,
                health: SmartHealth::Warning,
                temperature_c: Some(52),
                ..Default::default()
            },
        );
        app.system.monitor.selected = Some('Q');
        app.system.monitor.status = None;

        for time in [0.05, 0.4, 0.9] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1700.0, 1200.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                system_gui::show_monitor_workspace(&mut app, ctx);
            });
        }
        assert!(app.system.monitor_active);
        assert_eq!(app.system.monitor.selected, Some('Q'));
        assert_eq!(app.system.monitor.volumes.len(), 2);
        assert_eq!(app.system.monitor.smart.len(), 2);
    }

    #[test]
    fn monitor_storage_gauge_sums_all_drives() {
        let mut monitor = DiskMonitorState::new();
        monitor.volumes = vec![
            VolumeTelemetry {
                total_bytes: 1000,
                free_bytes: 400,
                ..Default::default()
            },
            VolumeTelemetry {
                total_bytes: 3000,
                free_bytes: 1000,
                ..Default::default()
            },
        ];
        let (percent, used, total) = monitor_storage_usage(&monitor);
        assert_eq!((used, total), (2600, 4000));
        assert!((percent - 65.0).abs() < 0.001);

        let empty = DiskMonitorState::new();
        assert_eq!(monitor_storage_usage(&empty), (0.0, 0, 0));
    }

    #[test]
    fn monitor_gauge_animation_is_frame_rate_independent_and_converges() {
        let mut at_30_fps = SystemTabState::new();
        let mut at_60_fps = SystemTabState::new();
        let mut now_30 = 0.0;
        let mut now_60 = 0.0;
        for _ in 0..30 {
            now_30 += 1.0 / 30.0;
            advance_monitor_gauge_animation(&mut at_30_fps, now_30, 100.0, 0.0, 50.0);
        }
        for _ in 0..60 {
            now_60 += 1.0 / 60.0;
            advance_monitor_gauge_animation(&mut at_60_fps, now_60, 100.0, 0.0, 50.0);
        }
        // Одинаковое прошедшее время — почти одинаковое положение стрелки
        // независимо от частоты кадров.
        assert!((at_30_fps.monitor_anim_cpu - at_60_fps.monitor_anim_cpu).abs() < 0.5);
        assert!((at_30_fps.monitor_anim_ram - at_60_fps.monitor_anim_ram).abs() < 0.5);
        assert!((at_30_fps.monitor_anim_storage - at_60_fps.monitor_anim_storage).abs() < 0.5);

        // За конечное время стрелка доходит до цели и перестаёт просить кадры.
        let mut now = 1.0;
        for _ in 0..600 {
            now += 1.0 / 60.0;
            advance_monitor_gauge_animation(&mut at_30_fps, now, 100.0, 0.0, 50.0);
        }
        assert!((at_30_fps.monitor_anim_cpu - 100.0).abs() <= 0.05);
        assert!(at_30_fps.monitor_anim_ram.abs() <= 0.05);
        assert!((at_30_fps.monitor_anim_storage - 50.0).abs() <= 0.05);
        assert!(!advance_monitor_gauge_animation(
            &mut at_30_fps,
            now + 0.1,
            100.0,
            0.0,
            50.0
        ));
    }
}
