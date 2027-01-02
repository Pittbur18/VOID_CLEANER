//! Системные инструменты: «Анализ места (Пожиратели места)» и «Уборка
//! хвостов и пустых папок».

use super::*;
use crate::config::ToolsConfig;
use crate::removal::{RemovalMode, recycle_empty_directory, remove_scanned_file};
use crate::space::{self, SpaceScan};
use crate::tails::{self, TailItem, TailKind, TailScan};

fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(' ');
        }
        grouped.push(character);
    }
    grouped
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpaceView {
    Folders,
    Files,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpaceAgeFilter {
    Under30Days,
    Months1To12,
    OverYear,
}

impl SpaceAgeFilter {
    fn bucket(self) -> usize {
        match self {
            Self::Under30Days => 0,
            Self::Months1To12 => 1,
            Self::OverYear => 2,
        }
    }

    fn label(self) -> &'static str {
        charts::AGE_BUCKET_LABELS[self.bucket()]
    }

    fn matches(
        self,
        last_activity: Option<std::time::SystemTime>,
        now: std::time::SystemTime,
    ) -> bool {
        space::file_age_days(last_activity, now)
            .is_some_and(|days| charts::age_bucket(days) == self.bucket())
    }
}

pub(super) struct SpaceState {
    scanning: bool,
    deleting: bool,
    cancel: Option<Arc<AtomicBool>>,
    result: Option<SpaceScan>,
    view: SpaceView,
    selected: HashSet<PathBuf>,
    inspected: Option<PathBuf>,
    status: Option<(String, bool)>,
    pub(super) charts: charts::ChartsState,
    age_filter: Option<SpaceAgeFilter>,
}

pub(super) struct TailsState {
    scanning: bool,
    deleting: bool,
    cancel: Option<Arc<AtomicBool>>,
    result: Option<TailScan>,
    selected: HashSet<PathBuf>,
    inspected: Option<PathBuf>,
    status: Option<(String, bool)>,
    pub(super) charts: charts::ChartsState,
}

pub(super) struct ToolsState {
    space_root: Option<PathBuf>,
    space_threshold_mb: f64,
    tails_root: Option<PathBuf>,
    tails_enabled: [bool; 4],
    pub(super) space: SpaceState,
    pub(super) tails: TailsState,
}

/// Итог перемещения выбранных инструментами элементов в корзину.
pub(super) struct TailDeleteReport {
    pub(super) space: bool,
    pub(super) removed: Vec<PathBuf>,
    pub(super) trashed_files: usize,
    pub(super) trashed_dirs: usize,
    pub(super) freed_bytes: u64,
    pub(super) failed: Vec<String>,
}

fn default_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(drive) = std::env::var_os("SystemDrive") {
            let drive = drive.to_string_lossy();
            let mut text = drive.trim_end_matches('\\').to_string();
            text.push('\\');
            return PathBuf::from(text);
        }
        PathBuf::from(r"C:\")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
}

impl ToolsState {
    pub(super) fn new(config: &ToolsConfig) -> Self {
        Self {
            space_root: config.space_root.clone().or_else(|| Some(default_root())),
            space_threshold_mb: if config.space_threshold_mb.is_finite() {
                config.space_threshold_mb
            } else {
                100.0
            },
            tails_root: config.tails_root.clone().or_else(|| Some(default_root())),
            tails_enabled: config.tails_enabled,
            space: SpaceState {
                scanning: false,
                deleting: false,
                cancel: None,
                result: None,
                view: SpaceView::Folders,
                selected: HashSet::new(),
                inspected: None,
                status: None,
                charts: charts::ChartsState::default(),
                age_filter: None,
            },
            tails: TailsState {
                scanning: false,
                deleting: false,
                cancel: None,
                result: None,
                selected: HashSet::new(),
                inspected: None,
                status: None,
                charts: charts::ChartsState::default(),
            },
        }
    }

    pub(super) fn to_config(&self) -> ToolsConfig {
        ToolsConfig {
            space_root: self.space_root.clone(),
            space_threshold_mb: self.space_threshold_mb,
            tails_root: self.tails_root.clone(),
            tails_enabled: self.tails_enabled,
        }
    }

    /// Папка, брошенная в окно, становится единственным источником
    /// «Анализа места»; прежние результаты устарели и сбрасываются.
    pub(super) fn adopt_space_dropped_folder(&mut self, folder: PathBuf) {
        self.space_root = Some(folder);
        self.space.result = None;
        self.space.selected.clear();
        self.space.inspected = None;
        self.space.age_filter = None;
        self.space.status = Some((
            "Папка добавлена перетаскиванием. Запустите анализ места.".to_string(),
            false,
        ));
    }

    /// Папка, брошенная в окно, становится единственным источником
    /// «Уборки хвостов»; прежние результаты устарели и сбрасываются.
    pub(super) fn adopt_tails_dropped_folder(&mut self, folder: PathBuf) {
        self.tails_root = Some(folder);
        self.tails.result = None;
        self.tails.selected.clear();
        self.tails.inspected = None;
        self.tails.status = Some((
            "Папка добавлена перетаскиванием. Запустите уборку хвостов.".to_string(),
            false,
        ));
    }

    pub(super) fn is_busy(&self) -> bool {
        self.space.scanning || self.space.deleting || self.tails.scanning || self.tails.deleting
    }

    pub(super) fn space_scanning(&self) -> bool {
        self.space.scanning
    }

    pub(super) fn tails_scanning(&self) -> bool {
        self.tails.scanning
    }

    pub(super) fn is_animating(&self, _now: f64) -> bool {
        self.is_busy()
    }
}

// ---------------------------------------------------------------------------
// Фоновые задачи
// ---------------------------------------------------------------------------

fn start_space_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.tools.space.scanning || app.tools.space.deleting {
        return;
    }
    let Some(root) = app.tools.space_root.clone() else {
        app.tools.space.status = Some(("Выберите диск или папку.".into(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    };
    if !root.is_dir() {
        app.tools.space.status = Some((format!("Папка недоступна: {}", root.display()), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let threshold = app.tools.space_threshold_mb.max(0.0);
    let min_file_bytes = (threshold * 1024.0 * 1024.0).round() as u64;
    app.tools.space.scanning = true;
    app.tools.space.status = None;
    app.tools.space.selected.clear();
    app.tools.space.inspected = None;
    app.tools.space.age_filter = None;
    let cancel = Arc::new(AtomicBool::new(false));
    app.tools.space.cancel = Some(cancel.clone());
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let scan = space::scan_space_with_cancel(&root, min_file_bytes, cancel);
        let _ = tx.send(UiMessage::ToolsSpaceFinished(Box::new(scan)));
        ctx.request_repaint();
    });
}

pub(super) fn handle_space_finished(app: &mut VideoDupesApp, scan: SpaceScan) -> bool {
    let cancelled = app
        .tools
        .space
        .cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    app.tools.space.scanning = false;
    if cancelled {
        app.tools.space.status = Some(("Анализ места отменён.".to_string(), false));
        return false;
    }
    app.tools.space.selected.clear();
    let message = if scan.errors > 0 {
        Some((
            format!(
                "Готово за {} мс; часть файлов и папок недоступна (ошибок: {}).",
                scan.elapsed_ms, scan.errors
            ),
            false,
        ))
    } else {
        None
    };
    app.tools.space.status = message;
    let sound = if scan.errors > 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ScanComplete
    };
    app.tools.space.result = Some(scan);
    app.play_sound(sound);
    true
}

fn start_tails_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.tools.tails.scanning || app.tools.tails.deleting {
        return;
    }
    let Some(root) = app.tools.tails_root.clone() else {
        app.tools.tails.status = Some(("Выберите диск или папку.".into(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    };
    if !root.is_dir() {
        app.tools.tails.status = Some((format!("Папка недоступна: {}", root.display()), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let enabled = app.tools.tails_enabled;
    if !enabled.iter().any(|value| *value) {
        app.tools.tails.status = Some(("Отметьте хотя бы одну категорию поиска.".into(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    app.tools.tails.scanning = true;
    app.tools.tails.status = None;
    app.tools.tails.selected.clear();
    app.tools.tails.inspected = None;
    let cancel = Arc::new(AtomicBool::new(false));
    app.tools.tails.cancel = Some(cancel.clone());
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let scan =
            tails::scan_tails_with_cancel(&root, &enabled, std::time::SystemTime::now(), cancel);
        let _ = tx.send(UiMessage::ToolsTailsFinished(Box::new(scan)));
        ctx.request_repaint();
    });
}

pub(super) fn handle_tails_finished(app: &mut VideoDupesApp, scan: TailScan) -> bool {
    let cancelled = app
        .tools
        .tails
        .cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    app.tools.tails.scanning = false;
    if cancelled {
        app.tools.tails.status = Some(("Поиск отменён.".to_string(), false));
        return false;
    }
    app.tools.tails.selected = scan.items.iter().map(|item| item.path.clone()).collect();
    if scan.protected_root {
        app.tools.tails.status = Some((
            "Это системный защищённый каталог — выберите пользовательскую папку или диск без входа в системные директории."
                .into(),
            true,
        ));
        app.tools.tails.result = None;
        app.play_sound(SoundEvent::Warning);
        return false;
    }
    let found = scan.items.len();
    app.tools.tails.status = Some((
        if found == 0 {
            "Хвосты не найдены — папка чистая.".to_string()
        } else {
            format!("Найдено элементов: {found}. Отметьте нужные и отправьте в корзину.")
        },
        false,
    ));
    app.tools.tails.result = Some(scan);
    app.play_sound(SoundEvent::ScanComplete);
    true
}

fn start_files_delete(
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    space_items: bool,
    paths: Vec<PathBuf>,
) {
    start_files_delete_with_folder_fallback(app, ctx, space_items, paths, true);
}

fn start_files_delete_with_folder_fallback(
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    space_items: bool,
    paths: Vec<PathBuf>,
    folder_fallback: bool,
) {
    if space_items {
        if app.tools.space.scanning || app.tools.space.deleting || paths.is_empty() {
            return;
        }
    } else if app.tools.tails.scanning || app.tools.tails.deleting || paths.is_empty() {
        return;
    }
    if space_items {
        app.tools.space.deleting = true;
        app.tools.space.status = Some(("Перемещение в корзину…".into(), false));
    } else {
        app.tools.tails.deleting = true;
        app.tools.tails.status = Some(("Перемещение в корзину…".into(), false));
    }
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let report = delete_worker_with_folder_fallback(space_items, &paths, folder_fallback);
        let _ = tx.send(UiMessage::ToolsDeleteFinished(report));
        ctx.request_repaint();
    });
}

/// Одиночное действие из контекстного меню: только корзина Windows, без
/// безвозвратного удаления при её недоступности.
fn start_single_tail_delete(app: &mut VideoDupesApp, ctx: &egui::Context, path: PathBuf) {
    start_files_delete_with_folder_fallback(app, ctx, false, vec![path], false);
}

/// Удаляет выбранные элементы. `folder_fallback` разрешает безвозвратное
/// удаление уже опустевшей папки, если корзина недоступна; для одиночного
/// действия из контекстного меню он всегда `false`.
fn delete_worker_with_folder_fallback(
    space_items: bool,
    paths: &[PathBuf],
    folder_fallback: bool,
) -> TailDeleteReport {
    let mut report = TailDeleteReport {
        space: space_items,
        removed: Vec::new(),
        trashed_files: 0,
        trashed_dirs: 0,
        freed_bytes: 0,
        failed: Vec::new(),
    };
    let now = std::time::SystemTime::now();
    for path in paths {
        let is_folder = fs::symlink_metadata(path)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        if is_folder {
            // Пустая папка-матрёшка перепроверяется прямо перед удалением.
            if !tails::is_empty_folder_tree(path) {
                report.failed.push(format!(
                    "{}: папка уже не пуста или недоступна",
                    path.display()
                ));
                continue;
            }
            let _ = crate::removal::clear_readonly_for_removal(path);
            match recycle_empty_directory(path) {
                Ok(()) => {
                    report.removed.push(path.clone());
                    report.trashed_dirs += 1;
                }
                Err(error) if folder_fallback => match fs::remove_dir_all(path) {
                    Ok(()) => {
                        report.removed.push(path.clone());
                        report.trashed_dirs += 1;
                    }
                    Err(remove_error) => report.failed.push(format!(
                        "{}: корзина — {error}; удаление — {remove_error}",
                        path.display()
                    )),
                },
                Err(error) => report
                    .failed
                    .push(format!("{}: корзина — {error}", path.display())),
            }
            continue;
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                report.failed.push(format!(
                    "{}: файл уже отсутствует или недоступен",
                    path.display()
                ));
                continue;
            }
        };
        let modified = metadata.modified().unwrap_or(now);
        let info = FileInfo {
            path: path.clone(),
            size: metadata.len(),
            modified,
        };
        let _ = crate::removal::clear_readonly_for_removal(path);
        match remove_scanned_file(&info, RemovalMode::Trash, false) {
            Ok(_) => {
                report.removed.push(path.clone());
                report.trashed_files += 1;
                report.freed_bytes += info.size;
            }
            Err(error) => report.failed.push(format!("{}: {error}", path.display())),
        }
    }
    report
}

pub(super) fn handle_delete_finished(
    app: &mut VideoDupesApp,
    report: TailDeleteReport,
    ctx: &egui::Context,
) {
    let removed: HashSet<&PathBuf> = report.removed.iter().collect();
    let total_removed = report.trashed_files + report.trashed_dirs;
    let text = if report.failed.is_empty() {
        format!(
            "В корзину перемещено: {total_removed} (файлов: {}, папок: {}); освобождено {}.",
            report.trashed_files,
            report.trashed_dirs,
            format_size(report.freed_bytes)
        )
    } else {
        format!(
            "Перемещено в корзину: {total_removed} (файлов: {}, папок: {}); не удалось: {}. {}",
            report.trashed_files,
            report.trashed_dirs,
            report.failed.len(),
            report.failed.first().cloned().unwrap_or_default()
        )
    };
    let warning = !report.failed.is_empty();
    let removed_any = total_removed > 0;
    if report.space {
        app.tools.space.deleting = false;
        app.tools.space.selected.clear();
        if let Some(scan) = app.tools.space.result.as_mut() {
            scan.files.retain(|file| !removed.contains(&file.path));
            scan.total_bytes = scan.total_bytes.saturating_sub(report.freed_bytes);
            scan.total_files = scan.total_files.saturating_sub(report.trashed_files as u64);
        }
        app.tools.space.status = Some((text.clone(), warning));
        app.set_status(text, warning);
        // Пересчитываем дерево папок в фоне, чтобы цифры и шкалы были точными.
        if total_removed > 0 {
            start_space_scan(app, ctx);
        }
    } else {
        app.tools.tails.deleting = false;
        app.tools.tails.selected.clear();
        if let Some(scan) = app.tools.tails.result.as_mut() {
            scan.items.retain(|item| !removed.contains(&item.path));
        }
        app.tools.tails.status = Some((text.clone(), warning));
        app.set_status(text, warning);
    }
    app.play_sound(if warning || !removed_any {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
}

// ---------------------------------------------------------------------------
// Общие элементы интерфейса
// ---------------------------------------------------------------------------

fn page_header(ui: &mut Ui, title: &str, subtitle: &str, add_right: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        ui.add_space(7.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
            ui.label(RichText::new(title).size(18.0).color(WHITE).strong());
            ui.label(RichText::new(subtitle).size(9.6).color(MUTED));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_right(ui);
        });
    });
    ui.add_space(8.0);
    draw_hrule(ui);
    ui.add_space(10.0);
}

fn tool_button(ui: &mut Ui, label: &str, primary: bool, enabled: bool) -> egui::Response {
    let fill = if !enabled {
        Color32::from_rgb(30, 22, 26)
    } else if primary {
        Color32::from_rgb(132, 16, 24)
    } else {
        Color32::from_rgb(24, 20, 24)
    };
    let stroke = if !enabled {
        CARD_BORDER
    } else if primary {
        ACCENT_BRIGHT
    } else {
        BORDER
    };
    let text_color = if enabled { WHITE } else { MUTED };
    let button = egui::Button::new(
        RichText::new(label)
            .size(if primary { 12.5 } else { 10.5 })
            .color(text_color)
            .strong(),
    )
    .fill(fill)
    .stroke(Stroke::new(1.0_f32, stroke))
    .corner_radius(CornerRadius::ZERO)
    .min_size(vec2(0.0, if primary { 38.0 } else { 28.0 }));
    let response = ui.add_enabled(enabled, button);
    if response.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn chip_button(ui: &mut Ui, label: &str, active: bool, enabled: bool) -> egui::Response {
    let fill = if active {
        Color32::from_rgb(64, 14, 20)
    } else {
        Color32::from_rgb(20, 18, 22)
    };
    let stroke = if active { ACCENT_BRIGHT } else { BORDER };
    let button = egui::Button::new(
        RichText::new(label)
            .size(10.0)
            .color(if active { WHITE } else { TEXT })
            .strong(),
    )
    .fill(fill)
    .stroke(Stroke::new(1.0_f32, stroke))
    .corner_radius(CornerRadius::ZERO)
    .min_size(vec2(0.0, 24.0));
    let response = ui.add_enabled(enabled, button);
    if response.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn status_line(ui: &mut Ui, status: Option<&(String, bool)>) {
    if let Some((text, error)) = status {
        ui.add_space(4.0);
        ui.label(RichText::new(text).size(10.0).color(if *error {
            Color32::from_rgb(222, 150, 130)
        } else {
            TEXT
        }));
    }
}

fn scan_status_label(
    scanning: bool,
    cancelling: bool,
    moving: bool,
    has_result: bool,
) -> &'static str {
    if scanning {
        if cancelling {
            "ОСТАНОВКА"
        } else {
            "ИДЁТ СКАНИРОВАНИЕ"
        }
    } else if moving {
        "ПЕРЕНОС В КОРЗИНУ"
    } else if has_result {
        "РЕЗУЛЬТАТ ГОТОВ"
    } else {
        "ОЖИДАНИЕ"
    }
}

// ---------------------------------------------------------------------------
// «Анализ места (Пожиратели места)»
// ---------------------------------------------------------------------------

fn show_space_charts(
    ui: &mut Ui,
    state: &mut SpaceState,
    scan: Option<&SpaceScan>,
    now: f64,
    animate: bool,
) {
    let scan = scan.cloned();
    let age_filter = state.age_filter;
    let visible = state.charts.factor(now, animate) > 0.002;
    let has_data = scan
        .as_ref()
        .is_some_and(|scan| !scan.files.is_empty() || !scan.folders.is_empty());
    if !has_data {
        if visible {
            render_charts_empty_state(ui, "АНАЛИЗ МЕСТА");
            ui.add_space(8.0);
        }
        return;
    }
    let mut age_choice: Option<usize> = None;
    let mut view_choice: Option<SpaceView> = None;
    let height = 224.0;
    let _ = charts::panel(ui, &state.charts, now, animate, height, |ui, grow| {
        let Some(scan) = scan.as_ref() else {
            return;
        };
        let age_now = std::time::SystemTime::now();
        let use_folders = !scan.folders.is_empty();
        let total_width = ui.available_width();
        let left_width = (total_width * 0.56).clamp(230.0, (total_width - 170.0).max(230.0));
        let right_width = (total_width - left_width - 6.0).max(140.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
            ui.allocate_ui_with_layout(
                vec2(left_width, 184.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(left_width);
                    charts::card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        charts::caption(ui, "ТОП-8 ПОЖИРАТЕЛЕЙ МЕСТА // ДОЛЯ В ОБЩЕМ ОБЪЁМЕ");
                        let hog_data: Vec<charts::BarDatum> = if use_folders {
                            scan.folders
                                .iter()
                                .take(8)
                                .map(|folder| {
                                    let name = folder
                                        .path
                                        .file_name()
                                        .map(|name| name.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| folder.path.display().to_string());
                                    charts::BarDatum {
                                        label: name,
                                        value: folder.bytes as f64,
                                        value_text: format_size(folder.bytes),
                                        details: vec![
                                            folder.path.display().to_string(),
                                            format!("Файлов: {}", group_digits(folder.files)),
                                            format!(
                                                "Доля общего объёма: {:.1}%",
                                                space::folder_percent(
                                                    folder.bytes,
                                                    scan.total_bytes
                                                )
                                            ),
                                            "Клик — открыть список тяжёлых папок".into(),
                                        ],
                                        active: false,
                                    }
                                })
                                .collect()
                        } else {
                            scan.files
                                .iter()
                                .take(8)
                                .map(|file| charts::BarDatum {
                                    label: file
                                        .path
                                        .file_name()
                                        .map(|name| name.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| file.path.display().to_string()),
                                    value: file.size as f64,
                                    value_text: format_size(file.size),
                                    details: vec![
                                        file.path.display().to_string(),
                                        format!(
                                            "Доля общего объёма: {:.1}%",
                                            space::folder_percent(file.size, scan.total_bytes)
                                        ),
                                        "Клик — открыть список тяжёлых файлов".into(),
                                    ],
                                    active: false,
                                })
                                .collect()
                        };
                        if charts::bars(ui, "space_hogs", &hog_data, 150.0, grow).is_some() {
                            view_choice = Some(if use_folders {
                                SpaceView::Folders
                            } else {
                                SpaceView::Files
                            });
                        }
                    });
                },
            );
            ui.allocate_ui_with_layout(
                vec2(right_width, 184.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(right_width);
                    charts::card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        charts::caption(ui, "ВОЗРАСТ ФАЙЛОВ // КЛИК — ФИЛЬТР СПИСКА");
                        let mut counts = [0_usize; 3];
                        let mut bytes = [0_u64; 3];
                        for file in &scan.files {
                            if let Some(days) = space::file_age_days(file.last_activity, age_now) {
                                let bucket = charts::age_bucket(days);
                                counts[bucket] += 1;
                                bytes[bucket] = bytes[bucket].saturating_add(file.size);
                            }
                        }
                        let total_count: usize = counts.iter().sum();
                        let total_bytes: u64 = bytes.iter().sum();
                        let age_data: Vec<charts::BarDatum> = (0..3)
                            .map(|bucket| charts::BarDatum {
                                label: charts::AGE_BUCKET_LABELS[bucket].to_string(),
                                value: counts[bucket] as f64,
                                value_text: format!("{} ф.", counts[bucket]),
                                details: vec![
                                    format!("Файлов: {}", counts[bucket]),
                                    format!("Объём: {}", format_size(bytes[bucket])),
                                    format!(
                                        "Доля по количеству: {:.1}%",
                                        charts::share_percent(
                                            counts[bucket] as f64,
                                            total_count as f64
                                        )
                                    ),
                                    format!(
                                        "Доля по объёму: {:.1}%",
                                        charts::share_percent(
                                            bytes[bucket] as f64,
                                            total_bytes as f64
                                        )
                                    ),
                                    if age_filter.map(SpaceAgeFilter::bucket) == Some(bucket) {
                                        "Фильтр включён — клик снимет его".into()
                                    } else {
                                        "Клик — показать файлы этой возрастной группы".into()
                                    },
                                ],
                                active: age_filter.map(SpaceAgeFilter::bucket) == Some(bucket),
                            })
                            .collect();
                        if let Some(bucket) = charts::bars(ui, "space_age", &age_data, 150.0, grow)
                        {
                            age_choice = Some(bucket);
                        }
                    });
                },
            );
        });
        charts::caption(
            ui,
            "ВОЗРАСТ РАССЧИТАН ДЛЯ ТЯЖЁЛЫХ ФАЙЛОВ (ТОП-100), ПОПАВШИХ В ТАБЛИЦУ",
        );
    });
    if let Some(bucket) = age_choice {
        let filter = match bucket {
            0 => SpaceAgeFilter::Under30Days,
            1 => SpaceAgeFilter::Months1To12,
            _ => SpaceAgeFilter::OverYear,
        };
        if state.age_filter == Some(filter) {
            state.age_filter = None;
        } else {
            state.age_filter = Some(filter);
            state.view = SpaceView::Files;
        }
    }
    if let Some(view) = view_choice {
        state.view = view;
        if view == SpaceView::Folders {
            state.age_filter = None;
        }
    }
    if visible {
        ui.add_space(9.0);
    }
}

pub(super) fn show_space_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let busy = app.tools.is_busy();
    let scanning = app.tools.space.scanning;
    let cancelling = cancel_flag_set(&app.tools.space.cancel);
    let mut start_scan = false;
    let mut cancel_clicked = false;
    let mut delete_checked = Vec::new();
    let mut select_all = false;
    let mut clear_all = false;
    let mut pick_folder = false;
    let mut new_root: Option<PathBuf> = None;
    let mut clicked_drive: Option<PathBuf> = None;
    // Выбор диска карточкой только меняет корень анализа. Сканирование
    // запускается исключительно явной кнопкой «ЗАПУСТИТЬ АНАЛИЗ».
    let mut drive_selection: Option<PathBuf> = None;
    let drives = app.drives.clone();
    let custom_space_roots: Vec<PathBuf> = app
        .tools
        .space_root
        .clone()
        .filter(|root| !config::is_drive_root(root))
        .into_iter()
        .collect();

    // Левая панель — конфигурация анализа, по ширине как в «Дубликатах».
    egui::SidePanel::left("vd_space_settings")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            let has_root = app
                .tools
                .space_root
                .as_ref()
                .is_some_and(|root| root.is_dir());
            let (label, enabled) = if scanning {
                if cancelling {
                    ("ОСТАНОВКА…", false)
                } else {
                    ("■ ОСТАНОВИТЬ АНАЛИЗ", true)
                }
            } else {
                ("ЗАПУСТИТЬ АНАЛИЗ", has_root && !busy)
            };
            settings_shell(
                ui,
                "КОНФИГУРАЦИЯ",
                "АНАЛИЗ МЕСТА  //  ОБЛАСТЬ · ФИЛЬТРЫ",
                "vd_space_left_scroll",
                |ui| {
                    config_card_icon(ui, Some(CardIcon::Sources), "ОБЛАСТЬ АНАЛИЗА", |ui| {
                        ui.label(
                            RichText::new("ДИСК")
                                .size(9.2)
                                .color(MUTED)
                                .strong(),
                        );
                        let gap = 8.0_f32;
                        let width = ((ui.available_width() - gap) / 2.0).floor().max(96.0);
                        egui::Grid::new("vd_space_drive_grid")
                            .num_columns(2)
                            .spacing(vec2(gap, gap))
                            .show(ui, |ui| {
                                for (index, drive) in drives.iter().enumerate() {
                                    let selected = app
                                        .tools
                                        .space_root
                                        .as_ref()
                                        .is_some_and(|root| same_path(root, drive));
                                    let response = drive_tile(
                                        ui,
                                        egui::Id::new(("vd_space_drive", index)),
                                        drive,
                                        selected,
                                        width,
                                    );
                                    if response.clicked() {
                                        clicked_drive = Some(drive.clone());
                                        if !busy && !selected {
                                            drive_selection = Some(drive.clone());
                                        }
                                    }
                                    if index % 2 == 1 {
                                        ui.end_row();
                                    }
                                }
                                if drives.len() % 2 == 1 {
                                    ui.end_row();
                                }
                            });
                        if soft_add_button(ui, "ВЫБРАТЬ ПАПКУ", false).clicked() && !busy {
                            pick_folder = true;
                        }
                        // Чип выбранной вручную папки — сразу под кнопкой.
                        if let Some(root) = app
                            .tools
                            .space_root
                            .clone()
                            .filter(|root| !config::is_drive_root(root))
                        {
                            if folder_row(
                                ui,
                                "vd_space_custom_root",
                                &root,
                                "Сбросить выбор папки",
                            ) {
                                // Сброс на первый диск — тоже только выбор,
                                // без автоматического старта анализа.
                                drive_selection = drives.first().cloned();
                            }
                        }
                    });

                    config_card_icon(ui, Some(CardIcon::Filters), "ФИЛЬТРЫ", |ui| {
                        ui.label(
                            RichText::new("ПОРОГ ТЯЖЁЛОГО ФАЙЛА")
                                .size(9.2)
                                .color(MUTED)
                                .strong(),
                        );
                        ui.horizontal_wrapped(|ui| {
                            for preset in [10.0_f64, 100.0, 500.0, 1024.0] {
                                let active =
                                    (app.tools.space_threshold_mb - preset).abs() < 0.01;
                                let chip = if preset >= 1024.0 {
                                    "1 ГБ".to_string()
                                } else {
                                    format!("{preset:.0} МБ")
                                };
                                if chip_button(ui, &chip, active, !busy).clicked() {
                                    app.tools.space_threshold_mb = preset;
                                    app.config_dirty = true;
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("СВОЙ ПОРОГ, МБ")
                                    .size(9.4)
                                    .color(MUTED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add_enabled(
                                        !busy,
                                        egui::DragValue::new(
                                            &mut app.tools.space_threshold_mb,
                                        )
                                        .speed(1.0)
                                        .range(0.0..=1_000_000.0)
                                        .suffix(" МБ"),
                                    )
                                    .changed()
                                {
                                    app.config_dirty = true;
                                }
                            });
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("РЕЖИМ ОТОБРАЖЕНИЯ")
                                .size(9.2)
                                .color(MUTED)
                                .strong(),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
                            if chip_button(
                                ui,
                                "[ ТЯЖЁЛЫЕ ПАПКИ ]",
                                app.tools.space.view == SpaceView::Folders,
                                !busy,
                            )
                            .clicked()
                            {
                                app.tools.space.view = SpaceView::Folders;
                                app.tools.space.age_filter = None;
                            }
                            if chip_button(
                                ui,
                                "[ ТЯЖЁЛЫЕ ФАЙЛЫ ]",
                                app.tools.space.view == SpaceView::Files,
                                !busy,
                            )
                            .clicked()
                            {
                                app.tools.space.view = SpaceView::Files;
                            }
                        });
                        ui.label(
                            RichText::new(
                                "Размер — это объём файла или суммарный объём папки. Тяжёлыми считаются файлы не меньше выбранного порога.",
                            )
                            .size(9.0)
                            .color(MUTED),
                        );
                    });
                },
                |ui| {
                    if cut_button_full(ui, label, ACCENT, WHITE, true, enabled).clicked() {
                        if scanning {
                            cancel_clicked = true;
                        } else {
                            start_scan = true;
                        }
                    }
                },
            );
        });

    if let Some(drive) = clicked_drive {
        app.last_clicked_drive = Some(drive);
    }
    if let Some(drive) = drive_selection {
        app.tools.space_root = Some(drive);
        app.tools.space.result = None;
    }
    if pick_folder {
        if let Some(folder) = pick_folder_for_drive(
            "Выберите папку для анализа места",
            &drives,
            app.last_clicked_drive
                .as_deref()
                .or(app.tools.space_root.as_deref()),
            app.tools.space_root.as_slice(),
        ) {
            announce_folder_picked(ctx, &folder);
            new_root = Some(folder);
        }
    }
    if cancel_clicked {
        if let Some(flag) = &app.tools.space.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        app.tools.space.status = Some(("Остановка анализа…".to_string(), false));
    }
    if let Some(root) = new_root.take() {
        app.tools.space_root = Some(root);
        app.tools.space.result = None;
        start_scan = true;
    }

    let scan_opt = app.tools.space.result.clone();
    let view = app.tools.space.view;
    let selected_set = app.tools.space.selected.clone();

    // Правая панель «ИНСПЕКТОР»: общий монитор, телеметрия области и
    // детали выбранной строки. Панель добавляется до CentralPanel.
    {
        let root = app.tools.space_root.clone();
        let root_list: Vec<PathBuf> = root.clone().into_iter().collect();
        let (total, free) = selected_volume_space(&root_list);
        let total_text = if total > 0 {
            format_capacity(total)
        } else {
            "—".to_string()
        };
        let free_text = if total > 0 {
            format_capacity(free)
        } else {
            "—".to_string()
        };
        let inspected_path = app.tools.space.inspected.clone();
        let details = inspected_path.as_ref().and_then(|path| {
            let scan = scan_opt.as_ref()?;
            if let Some(folder) = scan.folders.iter().find(|folder| folder.path == *path) {
                let title = folder
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| folder.path.display().to_string());
                Some(InspectorDetails {
                    title,
                    subtitle: format!(
                        "ПАПКА  •  {}  •  {:.1}% объёма",
                        format_size(folder.bytes),
                        space::folder_percent(folder.bytes, scan.total_bytes)
                    ),
                    rows: vec![
                        ("ПОЛНЫЙ ПУТЬ".to_string(), folder.path.display().to_string()),
                        ("РАЗМЕР".to_string(), format_size(folder.bytes)),
                        ("ФАЙЛОВ".to_string(), group_digits(folder.files)),
                        ("ГЛУБИНА".to_string(), format!("{}", folder.depth)),
                    ],
                })
            } else if let Some(file) = scan.files.iter().find(|file| file.path == *path) {
                let title = file
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.path.display().to_string());
                let extension = file
                    .path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_else(|| "БЕЗ РАСШИРЕНИЯ".into());
                let mut rows = vec![
                    ("ПОЛНЫЙ ПУТЬ".to_string(), file.path.display().to_string()),
                    ("РАЗМЕР".to_string(), format_size(file.size)),
                    ("ФОРМАТ".to_string(), extension),
                ];
                if let Some(modified) = file.modified {
                    rows.push(("ИЗМЕНЁН".to_string(), format_timestamp(modified)));
                }
                if let Some(accessed) = file.accessed {
                    rows.push(("ПОСЛЕДНИЙ ДОСТУП".to_string(), format_timestamp(accessed)));
                }
                Some(InspectorDetails {
                    title,
                    subtitle: "ТЯЖЁЛЫЙ ФАЙЛ".to_string(),
                    rows,
                })
            } else {
                None
            }
        });
        let has_selection = details.is_some();
        let telemetry = vec![
            ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
            ("СВОБОДНО НА НИХ", free_text, true),
            (
                "РЕЖИМ ОТОБРАЖЕНИЯ",
                if view == SpaceView::Folders {
                    "ТЯЖЁЛЫЕ ПАПКИ".to_string()
                } else {
                    "ТЯЖЁЛЫЕ ФАЙЛЫ".to_string()
                },
                false,
            ),
            (
                "ФИЛЬТР ВОЗРАСТА",
                app.tools
                    .space
                    .age_filter
                    .map(|filter| filter.label().to_string())
                    .unwrap_or_else(|| "НЕ ВЫБРАН".to_string()),
                false,
            ),
            (
                "ПОРОГ ТЯЖЁЛОГО ФАЙЛА",
                format!("{:.0} МБ", app.tools.space_threshold_mb),
                false,
            ),
            (
                "СОСТОЯНИЕ",
                scan_status_label(scanning, cancelling, busy, scan_opt.is_some()).to_string(),
                true,
            ),
        ];
        egui::SidePanel::right("vd_space_inspector")
            .exact_width(RIGHT_INSPECTOR_WIDTH)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                let spec = SharedInspectorSpec {
                    badge: if has_selection {
                        "● СТРОКА ВЫБРАНА"
                    } else {
                        "○ ФАЙЛ НЕ ВЫБРАН"
                    },
                    selected: has_selection,
                    monitor_mode: if view == SpaceView::Folders {
                        "АНАЛИЗ МЕСТА / ПАПКИ"
                    } else {
                        "АНАЛИЗ МЕСТА / ФАЙЛЫ"
                    },
                    cache_present: scan_opt.is_some(),
                    is_scanning: scanning,
                    scroll_id: "vd_space_inspector_scroll",
                    telemetry: &telemetry,
                    help_title: "Где занято место и что можно удалить",
                    help_body: "Анализ суммирует размеры файлов в выбранной папке или на диске, находит самые тяжёлые папки и файлы выше порога. Возраст считается по времени последнего изменения или доступа. Ничего не удаляется без вашего явного выбора; выбранные файлы отправляются в корзину Windows.",
                };
                shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |ui| {
                    if let Some(details) = &details {
                        draw_inspector_details(ui, details);
                    }
                    if let Some(path) = inspected_path.as_ref() {
                        ui.add_space(4.0);
                        super::system_gui::attribute_badges(ui, path);
                    }
                });
            });
    }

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
            page_header(
                ui,
                "АНАЛИЗ МЕСТА",
                "ПОЖИРАТЕЛИ МЕСТА  //  ЧЕМ ЗАБИТ ВЫБРАННЫЙ ДИСК ИЛИ ПАПКА",
                |_ui| {},
            );
            ui.add_space(12.0);
            {
                let chart_now = ui.input(|input| input.time);
                let chart_animate = app.config.animations == AnimationMode::Full;
                show_space_charts(
                    ui,
                    &mut app.tools.space,
                    scan_opt.as_ref(),
                    chart_now,
                    chart_animate,
                );
            }

            if scanning {
                show_space_progress(ui, cancelling, &mut cancel_clicked);
                ui.add_space(10.0);
            }

            let Some(scan) = scan_opt.as_ref().filter(|_| !scanning) else {
                if !scanning {
                    if custom_space_roots.is_empty() {
                        ui.add_space(34.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("АНАЛИЗ МЕСТА ЕЩЁ НЕ ВЫПОЛНЯЛСЯ")
                                    .size(17.0)
                                    .color(TEXT)
                                    .strong(),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Выберите диск или папку слева и нажмите «ЗАПУСТИТЬ АНАЛИЗ».\nПокажем тяжёлые папки и топ-100 самых крупных файлов с форматом и возрастом.",
                                )
                                .size(11.5)
                                .color(MUTED),
                            );
                        });
                    } else {
                        ui.add_space(8.0);
                        render_selected_folders_showcase(
                            ui,
                            &custom_space_roots,
                            &mut app.folder_showcase,
                        );
                    }
                }
                return;
            };

            // Одна компактная сводная полоса с четырьмя ключевыми показателями.
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let metrics = [
                        ("ОБЩИЙ ОБЪЁМ", format_size(scan.total_bytes)),
                        ("ВСЕГО ФАЙЛОВ", group_digits(scan.total_files)),
                        ("ПАПОК", group_digits(scan.total_dirs)),
                        ("НАЙДЕНО ТЯЖЁЛЫХ", group_digits(scan.heavy_files_total)),
                    ];
                    ui.columns(4, |cols| {
                        for (index, (label, value)) in metrics.iter().enumerate() {
                            cols[index].vertical(|ui| {
                                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                                ui.label(
                                    RichText::new(*label)
                                        .size(9.0)
                                        .color(MUTED)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(value.as_str())
                                        .size(17.0)
                                        .color(WHITE)
                                        .strong(),
                                );
                            });
                        }
                    });
                });
            ui.add_space(10.0);

            if scan.errors > 0 {
                ui.label(
                    RichText::new(format!("ОШИБОК ДОСТУПА: {}", scan.errors))
                        .size(9.6)
                        .color(ACCENT_BRIGHT),
                );
                ui.add_space(4.0);
            }

            let age_now = std::time::SystemTime::now();
            let age_filter = app.tools.space.age_filter;
            let visible_files: Vec<&space::SpaceFile> = scan
                .files
                .iter()
                .filter(|file| {
                    age_filter.is_none_or(|filter| {
                        filter.matches(file.last_activity, age_now)
                    })
                })
                .collect();
            if let Some(filter) = age_filter {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("ФИЛЬТР ВОЗРАСТА: {}", filter.label()))
                            .size(10.0)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                    if tool_button(ui, "× СБРОСИТЬ", false, !busy).clicked() {
                        app.tools.space.age_filter = None;
                    }
                });
                ui.add_space(4.0);
            }

            if view == SpaceView::Folders {
                ui.label(
                    RichText::new(format!(
                        "ТОП-{} САМЫХ ТЯЖЁЛЫХ ПАПОК  //  КЛИК — ВОЙТИ В ПАПКУ",
                        scan.folders.len()
                    ))
                    .size(10.4)
                    .color(MUTED)
                    .strong(),
                );
            } else {
                ui.label(
                    RichText::new(format!(
                        "ТОП-{} САМЫХ ТЯЖЁЛЫХ ФАЙЛОВ  //  ПОРОГ {}{}",
                        visible_files.len(),
                        format_size(scan.min_file_bytes)
                        ,
                        age_filter
                            .map(|filter| format!(
                                "  //  ВОЗРАСТ: {}",
                                filter.label()
                            ))
                            .unwrap_or_default()
                    ))
                    .size(10.4)
                    .color(MUTED)
                    .strong(),
                );
            }
            ui.add_space(6.0);

            // Строка заголовка колонок.
            let (header_rect, _) = ui.allocate_exact_size(
                vec2(ui.available_width(), 24.0),
                Sense::hover(),
            );
            let mut header = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(header_rect.shrink2(vec2(8.0, 0.0)))
                    .layout(Layout::left_to_right(Align::Center)),
            );
            header.spacing_mut().item_spacing = vec2(8.0, 0.0);
            space_column_header(&mut header, view == SpaceView::Folders);
            ui.add_space(4.0);

            style_thin_scroll(ui);
            if view == SpaceView::Folders {
                egui::ScrollArea::vertical()
                    .id_salt("vd_space_folders")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        let mut drill_into: Option<PathBuf> = None;
                        let mut show_files: Option<PathBuf> = None;
                        if scan.folders.is_empty() {
                            ui.label(
                                RichText::new("В выбранном корне нет папок с файлами.")
                                    .size(11.5)
                                    .color(MUTED),
                            );
                        }
                        let max_bytes = scan
                            .folders
                            .iter()
                            .map(|folder| folder.bytes)
                            .max()
                            .unwrap_or(1)
                            .max(1);
                        for folder in &scan.folders {
                            let relative = folder
                                .path
                                .strip_prefix(&scan.root)
                                .unwrap_or(&folder.path);
                            let display = format!(
                                "{}{}",
                                "  ".repeat(folder.depth.saturating_sub(1).min(6)),
                                relative.display()
                            );
                            let percent = space::folder_percent(folder.bytes, scan.total_bytes);
                            let (row_rect, row_response) = space_row_shell(
                                ui,
                                folder.bytes,
                                max_bytes,
                                false,
                            );
                            let _ = row_response;
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(row_rect.shrink2(vec2(8.0, 7.0)))
                                    .layout(Layout::left_to_right(Align::Center)),
                            );
                            child.spacing_mut().item_spacing = vec2(8.0, 0.0);
                            space_fixed_cell(&mut child, 24.0, |ui| {
                                ui.label("");
                            });
                            space_fixed_cell(&mut child, 96.0, |ui| {
                                ui.label(
                                    RichText::new(format_size(folder.bytes))
                                        .size(12.0)
                                        .color(ACCENT_BRIGHT)
                                        .strong(),
                                );
                            });
                            space_fixed_cell(&mut child, 86.0, |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} ф.",
                                        group_digits(folder.files)
                                    ))
                                    .size(10.0)
                                    .color(TEXT),
                                );
                            });
                            space_fixed_cell(&mut child, 78.0, |ui| {
                                ui.label(
                                    RichText::new(format!("{:.1}%", percent))
                                    .size(10.0)
                                    .color(ACCENT_BRIGHT),
                                );
                            });
                            child.allocate_ui_with_layout(
                                vec2(child.available_width(), 20.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    let label = ui.add(
                                        egui::Label::new(
                                            RichText::new(display)
                                                .size(11.4)
                                                .color(TEXT),
                                        )
                                        .truncate()
                                        .sense(Sense::click()),
                                    );
                                    if label.clicked() {
                                        app.tools.space.inspected = Some(folder.path.clone());
                                        drill_into = Some(folder.path.clone());
                                    }
                                    if label.double_clicked() {
                                        let _ = open_in_player(&folder.path);
                                    }
                                    label
                                        .on_hover_text(format!(
                                            "{}\nКлик — войти в папку · двойной клик — открыть в проводнике",
                                            folder.path.display()
                                        ))
                                        .context_menu(|ui| {
                                            if ui
                                                .button("📂 Показать в проводнике")
                                                .clicked()
                                            {
                                                let _ = reveal_in_explorer(&folder.path);
                                                ui.close_menu();
                                            }
                                            if ui
                                                .button("📄 Показать тяжёлые файлы папки")
                                                .clicked()
                                            {
                                                show_files = Some(folder.path.clone());
                                                ui.close_menu();
                                            }
                                        });
                                    super::system_gui::attribute_badges(ui, &folder.path);
                                },
                            );
                            ui.add_space(6.0);
                        }
                        if let Some(path) = drill_into {
                            new_root = Some(path);
                            app.tools.space.view = SpaceView::Folders;
                            start_scan = true;
                        }
                        if let Some(path) = show_files {
                            new_root = Some(path);
                            app.tools.space.view = SpaceView::Files;
                            start_scan = true;
                        }
                    });
                ui.add_space(8.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(
                            "Клик по папке — войти в неё. Двойной клик — открыть в проводнике. ПКМ — показать её тяжёлые файлы.",
                        )
                        .size(9.4)
                        .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if tool_button(ui, "ПЕРЕМЕСТИТЬ В КОРЗИНУ (0)", true, false).clicked() {
                        }
                    });
                });
            } else {
                let list_height = (ui.available_height() - 52.0).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("vd_space_files")
                    .auto_shrink([false, false])
                    .max_height(list_height)
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        if visible_files.is_empty() {
                            ui.label(
                                RichText::new(
                                    if age_filter.is_some() {
                                        "В этой возрастной группе нет тяжёлых файлов. Снимите фильтр или выберите другую группу."
                                    } else {
                                        "Файлов тяжелее выбранного порога не найдено. Уменьшите порог и повторите анализ."
                                    },
                                )
                                .size(11.5)
                                .color(MUTED),
                            );
                        }
                        let max_bytes = visible_files
                            .iter()
                            .map(|file| file.size)
                            .max()
                            .unwrap_or(1)
                            .max(1);
                        for file in visible_files.iter().copied() {
                            let checked = selected_set.contains(&file.path);
                            let extension = file
                                .path
                                .extension()
                                .and_then(|extension| extension.to_str())
                                .map(str::to_ascii_uppercase)
                                .unwrap_or_else(|| "БЕЗ РАСШИРЕНИЯ".into());
                            let age = match space::file_age_days(
                                file.last_activity,
                                std::time::SystemTime::now(),
                            ) {
                                Some(days) => format!("{days} дн."),
                                None => "—".to_string(),
                            };
                            let (row_rect, _) =
                                space_row_shell(ui, file.size, max_bytes, checked);
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(row_rect.shrink2(vec2(8.0, 7.0)))
                                    .layout(Layout::left_to_right(Align::Center)),
                            );
                            child.spacing_mut().item_spacing = vec2(8.0, 0.0);
                            space_fixed_cell(&mut child, 24.0, |ui| {
                                let mut is_checked = checked;
                                if ui.checkbox(&mut is_checked, "").changed() {
                                    if is_checked {
                                        app.tools.space.selected.insert(file.path.clone());
                                    } else {
                                        app.tools.space.selected.remove(&file.path);
                                    }
                                }
                            });
                            space_fixed_cell(&mut child, 96.0, |ui| {
                                ui.label(
                                    RichText::new(format_size(file.size))
                                        .size(12.0)
                                        .color(ACCENT_BRIGHT)
                                        .strong(),
                                );
                            });
                            space_fixed_cell(&mut child, 86.0, |ui| {
                                ui.label(
                                    RichText::new(format!("[{extension}]"))
                                        .size(10.0)
                                        .color(TEXT),
                                );
                            });
                            space_fixed_cell(&mut child, 78.0, |ui| {
                                ui.label(
                                    RichText::new(&age).size(10.0).color(MUTED),
                                );
                            });
                            child.allocate_ui_with_layout(
                                vec2(child.available_width(), 20.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    let path_label = ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                file.path.display().to_string(),
                                            )
                                            .size(11.4)
                                            .color(TEXT),
                                        )
                                        .truncate()
                                        .sense(Sense::click()),
                                    );
                                    if path_label.double_clicked() {
                                        let _ = open_in_player(&file.path);
                                    }
                                    if path_label.clicked() {
                                        app.tools.space.inspected = Some(file.path.clone());
                                    }
                                    path_label
                                        .on_hover_text(format!(
                                            "{}\nДвойной клик — открыть файл\nИзменён: {}\nПоследний доступ: {}",
                                            file.path.display(),
                                            file.modified
                                                .map(format_timestamp)
                                                .unwrap_or_else(|| "—".into()),
                                            file.accessed
                                                .map(format_timestamp)
                                                .unwrap_or_else(|| "—".into())
                                        ))
                                        .context_menu(|ui| {
                                            if ui
                                                .button("📂 Показать в папке")
                                                .clicked()
                                            {
                                                let _ = reveal_in_explorer(&file.path);
                                                ui.close_menu();
                                            }
                                            if ui
                                                .button("📋 Копировать путь")
                                                .clicked()
                                            {
                                                ui.ctx().copy_text(
                                                    file.path.display().to_string(),
                                                );
                                                ui.close_menu();
                                            }
                                            ui.separator();
                                            if ui
                                                .button("🗑 В корзину")
                                                .on_hover_text(
                                                    "Переместить файл в корзину Windows ($I/$R)",
                                                )
                                                .clicked()
                                            {
                                                delete_checked.push(file.path.clone());
                                                ui.close_menu();
                                            }
                                        });
                                    super::system_gui::attribute_badges(ui, &file.path);
                                },
                            );
                            ui.add_space(6.0);
                        }
                    });
                ui.add_space(8.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                let selected_files: Vec<&space::SpaceFile> = scan
                    .files
                    .iter()
                    .filter(|file| app.tools.space.selected.contains(&file.path))
                    .collect();
                let selected_bytes: u64 =
                    selected_files.iter().map(|file| file.size).sum();
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                        ui.label(
                            RichText::new(format!(
                                "ВЫБРАНО: {}  ·  {}",
                                selected_files.len(),
                                format_size(selected_bytes)
                            ))
                            .size(11.0)
                            .color(TEXT)
                            .strong(),
                        );
                        ui.label(
                            RichText::new(
                                "Выбранные файлы будут перемещены в корзину Windows.",
                            )
                            .size(9.2)
                            .color(MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if tool_button(
                            ui,
                            &format!(
                                "ПЕРЕМЕСТИТЬ В КОРЗИНУ ({})",
                                selected_files.len()
                            ),
                            true,
                            !busy && !selected_files.is_empty(),
                        )
                        .clicked()
                        {
                            delete_checked.extend(
                                selected_files
                                    .iter()
                                    .map(|file| file.path.clone()),
                            );
                        }
                        if tool_button(ui, "ВЫБРАТЬ ВСЕ", false, !busy).clicked() {
                            select_all = true;
                        }
                        if tool_button(ui, "СНЯТЬ ВСЕ", false, !busy).clicked() {
                            clear_all = true;
                        }
                    });
                });
            }
        });

    if cancel_clicked {
        if let Some(flag) = &app.tools.space.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        app.tools.space.status = Some(("Остановка анализа…".to_string(), false));
    }
    if let Some(root) = new_root {
        app.tools.space_root = Some(root);
        app.tools.space.result = None;
        start_scan = true;
    }
    if select_all {
        if let Some(scan) = app.tools.space.result.as_ref() {
            let paths: Vec<PathBuf> = scan.files.iter().map(|file| file.path.clone()).collect();
            app.tools.space.selected = paths.into_iter().collect();
        }
    }
    if clear_all {
        app.tools.space.selected.clear();
    }

    if !delete_checked.is_empty() {
        delete_checked.sort();
        delete_checked.dedup();
        start_files_delete(app, ctx, true, delete_checked);
    } else if start_scan && !scanning {
        start_space_scan(app, ctx);
    }
}

/// Заголовок колонок таблицы «Размер / Формат / Возраст / Путь».
fn space_column_header(ui: &mut Ui, folders: bool) {
    space_fixed_cell(ui, 24.0, |ui| {
        ui.label("");
    });
    space_fixed_cell(ui, 96.0, |ui| {
        ui.label(RichText::new("РАЗМЕР").size(9.0).color(MUTED).strong());
    });
    space_fixed_cell(ui, 86.0, |ui| {
        ui.label(
            RichText::new(if folders {
                "ФАЙЛОВ"
            } else {
                "ФОРМАТ"
            })
            .size(9.0)
            .color(MUTED)
            .strong(),
        );
    });
    space_fixed_cell(ui, 78.0, |ui| {
        ui.label(
            RichText::new(if folders {
                "ДОЛЯ"
            } else {
                "ВОЗРАСТ"
            })
            .size(9.0)
            .color(MUTED)
            .strong(),
        );
    });
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 20.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(RichText::new("ПУТЬ").size(9.0).color(MUTED).strong());
        },
    );
}

fn space_fixed_cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(width, 20.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            add(ui);
        },
    );
}

/// Рисует фон строки таблицы с горизонтальной полосой-индикатором размера.
/// Возвращает прямоугольник строки, внутри которого рисуется содержимое.
fn space_row_shell(
    ui: &mut Ui,
    bytes: u64,
    max_bytes: u64,
    checked: bool,
) -> (Rect, egui::Response) {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
    let painter = ui.painter();
    let base = if checked {
        Color32::from_rgb(37, 18, 22)
    } else if response.hovered() {
        CARD_ALT
    } else {
        Color32::from_rgb(15, 15, 19)
    };
    painter.rect_filled(rect, CornerRadius::same(2), base);
    let fraction = if max_bytes > 0 {
        (bytes as f64 / max_bytes as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    if fraction > 0.0 {
        painter.rect_filled(
            Rect::from_min_size(
                rect.min,
                vec2((rect.width() * fraction).max(2.0), rect.height()),
            ),
            CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(229, 9, 20, 30),
        );
    }
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, CARD_BORDER),
    );
    (rect, response)
}

/// Центральная панель прогресса анализа места с кнопкой остановки.
fn show_space_progress(ui: &mut Ui, cancelling: bool, cancel_clicked: &mut bool) {
    let now = ui.input(|input| input.time) as f32;
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("АНАЛИЗ МЕСТА  //  ВЫПОЛНЯЕТСЯ")
                            .size(12.5)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(if cancelling {
                            "Останавливаем обход папок…"
                        } else {
                            "Идёт обход выбранной области. Результат появится автоматически."
                        })
                        .size(10.0)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if cancelling {
                        "ОСТАНОВКА…"
                    } else {
                        "■ ОСТАНОВИТЬ АНАЛИЗ"
                    };
                    if cut_button_sized(
                        ui,
                        label,
                        Some(250.0_f32.min(ui.available_width())),
                        ACCENT,
                        WHITE,
                        true,
                        !cancelling,
                    )
                    .clicked()
                    {
                        *cancel_clicked = true;
                    }
                });
            });
            ui.add_space(8.0);
            let (bar_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
            ui.painter()
                .rect_filled(bar_rect, CornerRadius::ZERO, CARD_ALT);
            let fill_width = bar_rect.width() * 0.24;
            let sweep = (now * 0.43).fract();
            let left = bar_rect.left() + (bar_rect.width() - fill_width) * sweep;
            ui.painter().rect_filled(
                Rect::from_min_size(pos2(left, bar_rect.top()), vec2(fill_width, 4.0)),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
        });
}

// ---------------------------------------------------------------------------
// «Уборка хвостов и пустых папок»
// ---------------------------------------------------------------------------

fn show_tails_charts(
    ui: &mut Ui,
    state: &mut TailsState,
    enabled: [bool; 4],
    now: f64,
    animate: bool,
) -> Option<usize> {
    let scan = state.result.clone();
    let visible = state.charts.factor(now, animate) > 0.002;
    let has_data = scan.as_ref().is_some_and(|scan| !scan.items.is_empty());
    if !has_data {
        if visible {
            render_charts_empty_state(ui, "УБОРКА ХВОСТОВ");
            ui.add_space(9.0);
        }
        return None;
    }
    let height = 205.0;
    let clicked = charts::panel(ui, &state.charts, now, animate, height, |ui, grow| {
        let scan = scan.as_ref()?;
        let mut clicked = None;
        charts::card(ui, |ui| {
            ui.set_width(ui.available_width());
            charts::caption(
                ui,
                "ТИПЫ МУСОБРА // КЛИК ПО СТОЛБЦУ ПЕРЕКЛЮЧАЕТ ВЫБОР КАТЕГОРИИ",
            );
            let total_count = scan.items.len();
            let total_bytes: u64 = scan.items.iter().map(|item| item.bytes).sum();
            let bars: Vec<charts::BarDatum> = TailKind::ALL
                .iter()
                .map(|kind| {
                    let index = kind.index();
                    let count = scan.items.iter().filter(|item| item.kind == *kind).count();
                    let bytes: u64 = scan
                        .items
                        .iter()
                        .filter(|item| item.kind == *kind)
                        .map(|item| item.bytes)
                        .sum();
                    charts::BarDatum {
                        label: kind.title().to_string(),
                        value: count as f64,
                        value_text: format!("{count} шт."),
                        details: vec![
                            format!("Объём: {}", format_size(bytes)),
                            format!(
                                "Доля по количеству: {:.1}%",
                                charts::share_percent(count as f64, total_count as f64)
                            ),
                            format!(
                                "Доля по объёму: {:.1}%",
                                charts::share_percent(bytes as f64, total_bytes as f64)
                            ),
                            if enabled[index] {
                                "Категория включена — клик выключит её".into()
                            } else {
                                "Категория выключена — клик включит её".into()
                            },
                        ],
                        active: enabled[index],
                    }
                })
                .collect();
            if let Some(index) = charts::bars(ui, "tails_types", &bars, 145.0, grow) {
                clicked = Some(index);
            }
        });
        clicked
    });
    if visible {
        ui.add_space(9.0);
    }
    clicked.flatten()
}

pub(super) fn show_tails_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut start_scan = false;
    let mut delete_paths: Vec<PathBuf> = Vec::new();
    let mut single_delete_paths: Vec<PathBuf> = Vec::new();
    let mut config_changed = false;
    let mut cancel_clicked = false;
    let mut new_root: Option<PathBuf> = None;
    let mut pick_folder = false;
    let mut clicked_drive: Option<PathBuf> = None;
    let busy = app.tools.is_busy();
    let scanning = app.tools.tails.scanning;
    let cancelling = cancel_flag_set(&app.tools.tails.cancel);
    let drives = app.drives.clone();
    let custom_tails_roots: Vec<PathBuf> = app
        .tools
        .tails_root
        .clone()
        .filter(|root| !config::is_drive_root(root))
        .into_iter()
        .collect();

    // Левая панель: конфигурация уборки, источники, категории и кнопка запуска.
    egui::SidePanel::left("vd_tails_settings")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            let tools = &mut app.tools;
            let (label, enabled) = if tools.tails.scanning {
                if cancelling {
                    ("ОСТАНОВКА…", false)
                } else {
                    ("■ ОСТАНОВИТЬ СКАНИРОВАНИЕ", true)
                }
            } else {
                ("НАЙТИ ХВОСТЫ И ПУСТЫЕ ПАПКИ", !busy)
            };
            settings_shell(
                ui,
                "КОНФИГУРАЦИЯ",
                "УБОРКА ХВОСТОВ // ИСТОЧНИКИ · КАТЕГОРИИ",
                "vd_tails_left_scroll",
                |ui| {
                    config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
                        let gap = 8.0_f32;
                        let width = ((ui.available_width() - gap) / 2.0).floor().max(96.0);
                        egui::Grid::new("vd_tails_drive_grid")
                            .num_columns(2)
                            .spacing(vec2(gap, gap))
                            .show(ui, |ui| {
                                for (index, drive) in drives.iter().enumerate() {
                                    let selected = tools
                                        .tails_root
                                        .as_ref()
                                        .is_some_and(|root| same_path(root, drive));
                                    let response = drive_tile(
                                        ui,
                                        egui::Id::new(("vd_tails_drive", index)),
                                        drive,
                                        selected,
                                        width,
                                    );
                                    if response.clicked() {
                                        clicked_drive = Some(drive.clone());
                                        if !busy && !selected {
                                            new_root = Some(drive.clone());
                                        }
                                    }
                                    if index % 2 == 1 {
                                        ui.end_row();
                                    }
                                }
                                if drives.len() % 2 == 1 {
                                    ui.end_row();
                                }
                            });
                        if soft_add_button(ui, "ВЫБРАТЬ ПАПКУ", false).clicked() && !busy
                        {
                            pick_folder = true;
                        }
                        // Чип выбранной вручную папки — сразу под кнопкой.
                        if let Some(root) = tools
                            .tails_root
                            .clone()
                            .filter(|root| !config::is_drive_root(root))
                        {
                            if folder_row(ui, "vd_tails_custom_root", &root, "Сбросить выбор папки")
                            {
                                new_root = drives.first().cloned();
                            }
                        }
                    });

                    config_card_icon(
                        ui,
                        Some(CardIcon::Filters),
                        "КАТЕГОРИИ ПОИСКА",
                        |ui| {
                            let result = tools.tails.result.as_ref();
                            for kind in TailKind::ALL {
                                let index = kind.index();
                                let count = result.map_or(0, |scan| {
                                    scan.items.iter().filter(|item| item.kind == kind).count()
                                });
                                let bytes: u64 = result.map_or(0, |scan| {
                                    scan.items
                                        .iter()
                                        .filter(|item| item.kind == kind)
                                        .map(|item| item.bytes)
                                        .sum()
                                });
                                ui.horizontal(|ui| {
                                    let mut enabled_kind = tools.tails_enabled[index];
                                    if ui
                                        .add_enabled(
                                            !busy,
                                            egui::Checkbox::new(&mut enabled_kind, ""),
                                        )
                                        .changed()
                                    {
                                        tools.tails_enabled[index] = enabled_kind;
                                        config_changed = true;
                                    }
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                                        ui.label(
                                            RichText::new(format!(
                                                "{}{}",
                                                kind.title(),
                                                if result.is_some() {
                                                    format!(
                                                        "  —  {count} шт.  ·  {}",
                                                        format_size(bytes)
                                                    )
                                                } else {
                                                    String::new()
                                                }
                                            ))
                                            .size(11.2)
                                            .color(if enabled_kind { TEXT } else { MUTED })
                                            .strong(),
                                        );
                                        ui.label(
                                            RichText::new(kind.description())
                                                .size(9.6)
                                                .color(MUTED),
                                        );
                                    });
                                });
                                ui.add_space(3.0);
                            }
                        },
                    );
                },
                |ui| {
                    if cut_button_full(ui, label, ACCENT, WHITE, true, enabled).clicked() {
                        if tools.tails.scanning {
                            cancel_clicked = true;
                        } else {
                            start_scan = true;
                        }
                    }
                    status_line(ui, tools.tails.status.as_ref());
                },
            );
        });

    if let Some(drive) = clicked_drive {
        app.last_clicked_drive = Some(drive);
    }
    if pick_folder {
        if let Some(folder) = pick_folder_for_drive(
            "Выберите папку для уборки хвостов",
            &drives,
            app.last_clicked_drive
                .as_deref()
                .or(app.tools.tails_root.as_deref()),
            app.tools.tails_root.as_slice(),
        ) {
            announce_folder_picked(ctx, &folder);
            new_root = Some(folder);
        }
    }
    if let Some(root) = new_root {
        app.tools.tails_root = Some(root);
        app.tools.tails.result = None;
        app.tools.tails.inspected = None;
        start_scan = true;
    }

    // Правая панель «ИНСПЕКТОР».
    {
        let root = app.tools.tails_root.clone();
        let root_list: Vec<PathBuf> = root.into_iter().collect();
        let (total, free) = selected_volume_space(&root_list);
        let total_text = if total > 0 {
            format_capacity(total)
        } else {
            "—".to_string()
        };
        let free_text = if total > 0 {
            format_capacity(free)
        } else {
            "—".to_string()
        };
        let enabled_count = app
            .tools
            .tails_enabled
            .iter()
            .filter(|value| **value)
            .count();
        let inspected = app.tools.tails.inspected.clone();
        let details = inspected.as_ref().and_then(|path| {
            let scan = app.tools.tails.result.as_ref()?;
            let item = scan.items.iter().find(|item| item.path == *path)?;
            let title = item
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| item.path.display().to_string());
            Some(InspectorDetails {
                title,
                subtitle: format!("{}  •  {}", item.kind.title(), format_size(item.bytes)),
                rows: vec![
                    ("ПОЛНЫЙ ПУТЬ".to_string(), item.path.display().to_string()),
                    ("КАТЕГОРИЯ".to_string(), item.kind.title().to_string()),
                    ("ПОДРОБНОСТИ".to_string(), item.detail.clone()),
                    ("РАЗМЕР".to_string(), format_size(item.bytes)),
                ],
            })
        });
        let has_selection = details.is_some();
        let telemetry = vec![
            ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
            ("СВОБОДНО НА НИХ", free_text, true),
            (
                "АКТИВНЫХ КАТЕГОРИЙ",
                format!("{enabled_count} из {}", TailKind::ALL.len()),
                false,
            ),
            (
                "НАЙДЕНО ЭЛЕМЕНТОВ",
                app.tools
                    .tails
                    .result
                    .as_ref()
                    .map_or_else(|| "—".to_string(), |scan| scan.items.len().to_string()),
                false,
            ),
            (
                "СОСТОЯНИЕ",
                scan_status_label(
                    scanning,
                    cancelling,
                    app.tools.tails.deleting,
                    app.tools.tails.result.is_some(),
                )
                .to_string(),
                true,
            ),
        ];
        egui::SidePanel::right("vd_tails_inspector")
            .exact_width(RIGHT_INSPECTOR_WIDTH)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                let spec = SharedInspectorSpec {
                    badge: if has_selection {
                        "● ЭЛЕМЕНТ ВЫБРАН"
                    } else {
                        "○ ФАЙЛ НЕ ВЫБРАН"
                    },
                    selected: has_selection,
                    monitor_mode: "УБОРКА ХВОСТОВ",
                    cache_present: app.tools.tails.result.is_some(),
                    is_scanning: scanning,
                    scroll_id: "vd_tails_inspector_scroll",
                    telemetry: &telemetry,
                    help_title: "Что считается хвостом",
                    help_body: "Поиск находит пустые папки, файлы нулевого размера, недокачанные и временные хвосты, а также битые ярлыки. Системные каталоги защищены и не обходятся. Ничего не удаляется без отметки: выбранные элементы перемещаются в корзину Windows с возможностью восстановления.",
                };
                shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |ui| {
                    if let Some(details) = &details {
                        draw_inspector_details(ui, details);
                    }
                    if let Some(path) = inspected.as_ref() {
                        ui.add_space(4.0);
                        super::system_gui::attribute_badges(ui, path);
                    }
                });
            });
    }

    // Центральная колонка: шаги до поиска, результаты после.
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
            page_header(
                ui,
                "УБОРКА ХВОСТОВ И ПУСТЫХ ПАПОК",
                "СТРУКТУРНЫЙ МУСОР ПОСЛЕ ПЕРЕЕЗДА АРХИВОВ И СОРТИРОВКИ",
                |_ui| {},
            );
            {
                let chart_now = ui.input(|input| input.time);
                let chart_animate = app.config.animations == AnimationMode::Full;
                let enabled = app.tools.tails_enabled;
                if let Some(index) = show_tails_charts(
                    ui,
                    &mut app.tools.tails,
                    enabled,
                    chart_now,
                    chart_animate,
                ) {
                    if index < app.tools.tails_enabled.len() {
                        app.tools.tails_enabled[index] = !app.tools.tails_enabled[index];
                        config_changed = true;
                    }
                }
            }

            let result = app.tools.tails.result.clone();
            if let Some(scan) = result {
                if scan.items.is_empty() {
                    ui.add_space(14.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("ХВОСТОВ НЕ НАЙДЕНО")
                                .size(15.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(
                                "По отмеченным категориям в выбранной папке структурного мусора нет.",
                            )
                            .size(11.0)
                            .color(MUTED),
                        );
                    });
                } else {
                    if scanning {
                        ui.add_space(8.0);
                        show_tails_progress(ui, cancelling, &mut cancel_clicked);
                        ui.add_space(8.0);
                    }
                    show_tails_results(
                        ui,
                        app,
                        &scan,
                        busy,
                        &mut delete_paths,
                        &mut single_delete_paths,
                    );
                }
            } else {
                if scanning {
                    ui.add_space(8.0);
                    show_tails_progress(ui, cancelling, &mut cancel_clicked);
                    ui.add_space(8.0);
                }
                if !scanning && !custom_tails_roots.is_empty() {
                    ui.add_space(8.0);
                    render_selected_folders_showcase(
                        ui,
                        &custom_tails_roots,
                        &mut app.folder_showcase,
                    );
                } else {
                    show_tails_intro(ui);
                }
            }
        });

    if cancel_clicked {
        if let Some(flag) = &app.tools.tails.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        app.tools.tails.status = Some(("Остановка поиска…".to_string(), false));
    }
    if config_changed {
        app.config_dirty = true;
    }
    if !delete_paths.is_empty() {
        delete_paths.sort();
        delete_paths.dedup();
        start_files_delete(app, ctx, false, delete_paths);
    } else if let Some(path) = single_delete_paths.pop() {
        start_single_tail_delete(app, ctx, path);
    } else if start_scan {
        start_tails_scan(app, ctx);
    }
}

/// Предстартовый центр «Уборки хвостов»: заголовок, три шага и памятка.
fn show_tails_intro(ui: &mut Ui) {
    ui.add_space(22.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("ПОИСК ХВОСТОВ И ПУСТЫХ ПАПОК")
                .size(20.0)
                .color(WHITE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Три шага: выберите источники и категории слева, запустите поиск, проверьте список и отправьте лишнее в корзину.",
                )
                .size(12.0)
                .color(MUTED),
            )
            .wrap(),
        );
    });
    ui.add_space(16.0);
    order_steps_card(
        ui,
        "ПОРЯДОК ДЕЙСТВИЙ // 3 ШАГА",
        &[
            (
                "ВЫБЕРИТЕ ИСТОЧНИКИ",
                "Отметьте диск в сетке слева или добавьте отдельную папку кнопкой «ВЫБРАТЬ ПАПКУ». Системные каталоги защищены и в обход не попадают.",
            ),
            (
                "ОТМЕТЬТЕ КАТЕГОРИИ",
                "Пустые папки, файлы 0 байт, недокачанные и временные хвосты, битые ярлыки. Поиск выполняется в фоне, интерфейс остаётся отзывчивым.",
            ),
            (
                "ПРОВЕРЬТЕ И ОЧИСТИТЕ",
                "Результаты группируются по категориям. Клик по строке открывает подробности в инспекторе справа; отмеченное перемещается в корзину Windows.",
            ),
        ],
    );
    ui.add_space(14.0);
    ui.vertical_centered(|ui| {
        ui.add(
            egui::Label::new(
                RichText::new(
                    "БЕЗОПАСНОСТЬ: системные каталоги (Windows, Program Files, ProgramData, Users, $Recycle.Bin, System Volume Information и корни дисков) защищены. Удаление — только в корзину, без безвозвратного стирания.",
                )
                .size(10.0)
                .color(Color32::from_rgb(120, 120, 132)),
            )
            .wrap(),
        );
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TailMenuAction {
    None,
    ToggleSelection,
    Recycle,
}

/// Тёмно-бордовое контекстное меню строки «Уборки хвостов».
fn tail_item_context_menu(ui: &mut Ui, item: &TailItem, marked: bool) -> TailMenuAction {
    ui.style_mut().spacing.button_padding = vec2(10.0, 6.0);
    ui.style_mut().spacing.item_spacing = vec2(8.0, 3.0);
    ui.set_min_width(304.0);
    let entry = |text: &str| RichText::new(text).size(14.0).color(TEXT);
    let mut action = TailMenuAction::None;

    let open_label = if item.kind == TailKind::EmptyFolder {
        "▶ Открыть папку"
    } else {
        "▶ Открыть файл"
    };
    if ui.add(egui::Button::new(entry(open_label))).clicked() {
        if let Err(error) = open_in_player(&item.path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    if ui
        .add(egui::Button::new(entry(
            "📂 Показать в папке (подсветить файл)",
        )))
        .clicked()
    {
        if let Err(error) = reveal_in_explorer(&item.path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    ui.separator();
    if ui
        .add(egui::Button::new(entry("📋 Копировать полный путь")))
        .clicked()
    {
        ui.ctx().copy_text(item.path.display().to_string());
        ui.close_menu();
    }
    ui.separator();
    let toggle_label = if marked {
        "✓ Снять отметку"
    } else {
        "✓ Отметить для очистки"
    };
    if ui.add(egui::Button::new(entry(toggle_label))).clicked() {
        action = TailMenuAction::ToggleSelection;
        ui.close_menu();
    }
    ui.separator();
    if ui
        .add(egui::Button::new(
            RichText::new("🗑 Переместить в Корзину Windows")
                .size(14.0)
                .color(ACCENT_BRIGHT),
        ))
        .on_hover_text("Без безвозвратного удаления: элемент можно восстановить из корзины")
        .clicked()
    {
        action = TailMenuAction::Recycle;
        ui.close_menu();
    }
    action
}

/// Результаты «Уборки хвостов»: таблица по категориям и закреплённая
/// нижняя панель с действием перемещения в корзину.
fn show_tails_results(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    scan: &TailScan,
    busy: bool,
    delete_paths: &mut Vec<PathBuf>,
    single_delete_paths: &mut Vec<PathBuf>,
) {
    let tools = &mut app.tools;
    let selected_items: Vec<&TailItem> = scan
        .items
        .iter()
        .filter(|item| tools.tails.selected.contains(&item.path))
        .collect();
    let selected_bytes: u64 = selected_items.iter().map(|item| item.bytes).sum();
    let selected_paths: Vec<PathBuf> = selected_items
        .iter()
        .map(|item| item.path.clone())
        .collect();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "НАЙДЕНО: {}  ·  ВЫБРАНО: {}  ·  {}",
                scan.items.len(),
                selected_items.len(),
                format_size(selected_bytes)
            ))
            .size(11.5)
            .color(TEXT)
            .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if tool_button(ui, "СНЯТЬ ВСЕ", false, !busy).clicked() {
                tools.tails.selected.clear();
            }
            if tool_button(ui, "ВЫБРАТЬ ВСЕ", false, !busy).clicked() {
                tools.tails.selected = scan.items.iter().map(|item| item.path.clone()).collect();
            }
        });
    });
    ui.add_space(5.0);
    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::LEFT), |ui| {
        ui.set_width(remaining.x);
        ui.add_space(4.0);
        draw_hrule(ui);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Выбранное будет перемещено в корзину Windows ($I/$R).")
                    .size(9.8)
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = format!("ПЕРЕМЕСТИТЬ ВЫБРАННОЕ В КОРЗИНУ ({})", selected_paths.len());
                if tool_button(ui, &label, true, !busy && !selected_paths.is_empty()).clicked() {
                    delete_paths.extend(selected_paths.iter().cloned());
                }
            });
        });
        ui.add_space(4.0);
        let list_height = ui.available_height().max(140.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), list_height),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_width(ui.available_width());
                style_thin_scroll(ui);
                egui::ScrollArea::vertical()
                    .id_salt("vd_tails_list")
                    .auto_shrink([false, false])
                    .max_height(list_height)
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        ui.set_width(ui.available_width());
                        for kind in TailKind::ALL {
                            let group: Vec<&TailItem> =
                                scan.items.iter().filter(|item| item.kind == kind).collect();
                            if group.is_empty() {
                                continue;
                            }
                            let group_bytes: u64 = group.iter().map(|item| item.bytes).sum();
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(format!(
                                    "{}  //  {}  ·  {}",
                                    kind.title(),
                                    group.len(),
                                    format_size(group_bytes)
                                ))
                                .size(11.2)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                            );
                            ui.add_space(2.0);
                            for item in group {
                                let checked = tools.tails.selected.contains(&item.path);
                                let row = Frame::new()
                                    .fill(CARD)
                                    .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                    .inner_margin(Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            let mut is_checked = checked;
                                            if ui.checkbox(&mut is_checked, "").changed() {
                                                if is_checked {
                                                    tools.tails.selected.insert(item.path.clone());
                                                } else {
                                                    tools.tails.selected.remove(&item.path);
                                                }
                                            }
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{}",
                                                            item.path.display()
                                                        ))
                                                        .size(11.0)
                                                        .color(TEXT),
                                                    )
                                                    .truncate(),
                                                );
                                                ui.label(
                                                    RichText::new(&item.detail)
                                                        .size(9.4)
                                                        .color(MUTED),
                                                );
                                                super::system_gui::attribute_badges(ui, &item.path);
                                            });
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if item.bytes > 0 {
                                                        ui.label(
                                                            RichText::new(format_size(item.bytes))
                                                                .size(10.8)
                                                                .color(ACCENT_BRIGHT)
                                                                .strong(),
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                    });
                                // Вся строка, кроме чекбокса: клик выбирает элемент
                                // для инспектора, двойной клик открывает его,
                                // правая кнопка открывает контекстное меню.
                                let row_rect = row.response.rect;
                                let hit_rect = Rect::from_min_max(
                                    pos2(row_rect.left() + 30.0, row_rect.top()),
                                    row_rect.max,
                                );
                                let row_response = ui
                                    .interact(
                                        hit_rect,
                                        ui.id().with(("vd_tails_item", &item.path)),
                                        Sense::click(),
                                    )
                                    .on_hover_text(format!(
                                        "{}\n{}",
                                        item.path.display(),
                                        item.detail
                                    ));
                                if row_response.clicked() {
                                    tools.tails.inspected = Some(item.path.clone());
                                }
                                if row_response.double_clicked() {
                                    let _ = open_in_player(&item.path);
                                }
                                if row_response.secondary_clicked() {
                                    tools.tails.inspected = Some(item.path.clone());
                                    ui.ctx().request_repaint();
                                }
                                let mut menu_action = TailMenuAction::None;
                                row_response.context_menu(|ui| {
                                    menu_action = tail_item_context_menu(ui, item, checked);
                                });
                                match menu_action {
                                    TailMenuAction::ToggleSelection => {
                                        if checked {
                                            tools.tails.selected.remove(&item.path);
                                        } else {
                                            tools.tails.selected.insert(item.path.clone());
                                        }
                                    }
                                    TailMenuAction::Recycle => {
                                        single_delete_paths.push(item.path.clone());
                                    }
                                    TailMenuAction::None => {}
                                }
                                ui.add_space(2.0);
                            }
                        }
                    });
            },
        );
    });
}

/// Центральная панель прогресса «Уборки хвостов» с кнопкой остановки.
fn show_tails_progress(ui: &mut Ui, cancelling: bool, cancel_clicked: &mut bool) {
    let now = ui.input(|input| input.time) as f32;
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
                        RichText::new("УБОРКА ХВОСТОВ  //  ПОИСК")
                            .size(12.5)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(if cancelling {
                            "Останавливаем обход папок…"
                        } else {
                            "Идёт обход выбранной папки. Найденные элементы появятся автоматически."
                        })
                        .size(10.0)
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
                        *cancel_clicked = true;
                    }
                });
            });
            ui.add_space(7.0);
            let (bar_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
            ui.painter()
                .rect_filled(bar_rect, CornerRadius::ZERO, CARD_ALT);
            let fill_width = bar_rect.width() * 0.24;
            let sweep = (now * 0.43).fract();
            let left = bar_rect.left() + (bar_rect.width() - fill_width) * sweep;
            ui.painter().rect_filled(
                Rect::from_min_size(pos2(left, bar_rect.top()), vec2(fill_width, 4.0)),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{SpaceFile, SpaceFolder};

    fn frame(app: &mut VideoDupesApp, ctx: &egui::Context, time: f64) {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1540.0, 930.0))),
            time: Some(time),
            ..egui::RawInput::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.show_header(ctx);
            match app.active_tab {
                AppTab::Space => show_space_workspace(app, ctx),
                AppTab::Tails => show_tails_workspace(app, ctx),
                _ => {}
            }
        });
    }

    #[test]
    fn header_menus_and_tool_screens_render_headlessly() {
        let ctx = egui::Context::default();
        let mut app = crate::gui::tests::empty_test_app();
        let now = std::time::SystemTime::now();
        app.tools.space.result = Some(space::SpaceScan {
            root: PathBuf::from(r"D:\Data"),
            total_bytes: 10_000,
            total_files: 5,
            total_dirs: 2,
            folders: vec![SpaceFolder {
                path: PathBuf::from(r"D:\Data\Big"),
                bytes: 9_000,
                files: 4,
                depth: 1,
            }],
            files: vec![SpaceFile {
                path: PathBuf::from(r"D:\Data\Big\movie.bin"),
                size: 9_000,
                modified: Some(now),
                accessed: Some(now),
                last_activity: Some(now),
            }],
            errors: 0,
            min_file_bytes: 100 * 1024 * 1024,
            heavy_files_total: 1,
            elapsed_ms: 12,
        });
        app.active_tab = AppTab::Space;
        app.tools.space.view = SpaceView::Folders;
        app.tools.space.charts.toggle(0.0, false);
        frame(&mut app, &ctx, 0.0);
        app.tools.space.view = SpaceView::Files;
        app.tools.space.age_filter = Some(SpaceAgeFilter::Under30Days);
        frame(&mut app, &ctx, 0.1);

        app.tools.tails.result = Some(TailScan {
            root: PathBuf::from(r"D:\Data"),
            items: vec![
                TailItem {
                    path: PathBuf::from(r"D:\Data\empty"),
                    kind: TailKind::EmptyFolder,
                    bytes: 0,
                    detail: "включая вложенные пустые папки: 2".into(),
                },
                TailItem {
                    path: PathBuf::from(r"D:\Data\zero.txt"),
                    kind: TailKind::ZeroByte,
                    bytes: 0,
                    detail: "0 байт".into(),
                },
                TailItem {
                    path: PathBuf::from(r"D:\Data\file.tmp"),
                    kind: TailKind::Temporary,
                    bytes: 10,
                    detail: "временный хвост · 30 ч".into(),
                },
                TailItem {
                    path: PathBuf::from(r"D:\Data\broken.lnk"),
                    kind: TailKind::BrokenShortcut,
                    bytes: 20,
                    detail: "цель не найдена: D:\\missing".into(),
                },
            ],
            errors: 0,
            scanned_dirs: 5,
            scanned_files: 4,
            protected_root: false,
        });
        app.tools.tails.selected = app
            .tools
            .tails
            .result
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|item| item.path.clone())
            .collect();
        app.active_tab = AppTab::Tails;
        app.tools.tails.charts.toggle(0.0, false);
        frame(&mut app, &ctx, 0.2);

        app.active_tab = AppTab::Video;
        frame(&mut app, &ctx, 0.3);
        app.active_tab = AppTab::System;
        frame(&mut app, &ctx, 0.4);
    }
}
