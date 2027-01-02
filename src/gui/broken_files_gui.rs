//! Вкладка «БИТЫЕ ФАЙЛЫ»: поиск повреждённых файлов, перенос выбранных
//! в карантин `_VOID_BROKEN_FILES` (с сохранением папок или одной папкой),
//! отправка в корзину Windows и откат переноса из общего Undo-журнала.

use super::*;
use crate::broken_files::{
    self, BrokenActionMode, BrokenCategory, BrokenFileEntry, BrokenScanOptions, BrokenScanOutcome,
    BrokenScanProgress, BrokenScanTelemetry, BrokenScanTelemetrySnapshot, QuarantineOutcome,
    QuarantineUndoOutcome,
};
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const ERROR_TEXT: Color32 = Color32::from_rgb(222, 150, 130);
const BADGE_BG: Color32 = Color32::from_rgb(74, 18, 25);
const BADGE_TEXT: Color32 = Color32::from_rgb(255, 205, 210);
const EMPTY_BADGE_BG: Color32 = Color32::from_rgb(40, 40, 48);
const EMPTY_BADGE_TEXT: Color32 = Color32::from_rgb(198, 198, 210);
const APP_BADGE_BG: Color32 = Color32::from_rgb(58, 38, 16);
const APP_BADGE_TEXT: Color32 = Color32::from_rgb(246, 190, 110);
const ROW_HEIGHT: f32 = 30.0;
const SCAN_CRIMSON: Color32 = Color32::from_rgb(229, 9, 20);
const SCAN_CRIMSON_LIGHT: Color32 = Color32::from_rgb(255, 104, 112);
const SCAN_CARD_BG: Color32 = Color32::from_rgb(15, 20, 29);
const SCAN_CARD_BORDER: Color32 = Color32::from_rgb(128, 26, 36);
const SCAN_METRIC_BG: Color32 = Color32::from_rgb(22, 28, 39);
const SCAN_TRACK: Color32 = Color32::from_rgb(36, 42, 54);
const SLATE_BUTTON_FILL: Color32 = Color32::from_rgb(28, 32, 42);
const SLATE_BUTTON_HOVER: Color32 = Color32::from_rgb(168, 18, 28);
const SLATE_BUTTON_BORDER: Color32 = Color32::from_rgb(88, 94, 110);
const CHART_PANEL_BG: Color32 = Color32::from_rgb(15, 20, 29);
const CHART_CARD_BG: Color32 = Color32::from_rgb(22, 28, 39);
const CHART_BAR: Color32 = Color32::from_rgb(170, 28, 38);

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "gif"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "mov"];
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "ogg", "wav", "m4a"];
const DOCUMENT_EXTENSIONS: &[&str] = &["pdf", "zip", "docx", "xlsx"];

pub(super) struct BrokenProgress {
    checked: AtomicUsize,
    total: AtomicUsize,
    started: Instant,
    telemetry: BrokenScanTelemetry,
}

impl Default for BrokenProgress {
    fn default() -> Self {
        Self {
            checked: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            started: Instant::now(),
            telemetry: BrokenScanTelemetry::default(),
        }
    }
}

impl BrokenProgress {
    fn snapshot(&self) -> BrokenScanProgress {
        BrokenScanProgress::from_counters(
            self.checked.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
            self.started.elapsed(),
        )
    }

    fn scan_snapshot(&self) -> BrokenScanTelemetrySnapshot {
        self.telemetry.snapshot()
    }

    fn scan_found_files(&self) -> usize {
        self.telemetry.found_files()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BrokenFilter {
    #[default]
    Personal,
    Images,
    Videos,
    Audio,
    Documents,
    Empty,
    System,
    All,
}

impl BrokenFilter {
    const CHIPS: [Self; 8] = [
        Self::Personal,
        Self::Images,
        Self::Videos,
        Self::Audio,
        Self::Documents,
        Self::Empty,
        Self::System,
        Self::All,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Personal => "Личные медиа и документы",
            Self::Images => "Изображения",
            Self::Videos => "Видео",
            Self::Audio => "Аудио",
            Self::Documents => "Документы",
            Self::Empty => "Пустые 0 Б",
            Self::System => "Системные / ПО / игры",
            Self::All => "Все",
        }
    }

    fn matches(self, entry: &BrokenFileEntry) -> bool {
        match self {
            Self::All => true,
            Self::Personal => entry.is_user_file(),
            Self::Images => {
                entry.is_user_file()
                    && !entry.is_zero_content()
                    && (entry.category == BrokenCategory::Image
                        || extension_in(&entry.path, IMAGE_EXTENSIONS))
            }
            Self::Videos => {
                entry.is_user_file()
                    && !entry.is_zero_content()
                    && (entry.category == BrokenCategory::Video
                        || extension_in(&entry.path, VIDEO_EXTENSIONS))
            }
            Self::Audio => {
                entry.is_user_file()
                    && !entry.is_zero_content()
                    && (entry.category == BrokenCategory::Audio
                        || extension_in(&entry.path, AUDIO_EXTENSIONS))
            }
            Self::Documents => {
                entry.is_user_file()
                    && !entry.is_zero_content()
                    && (entry.category == BrokenCategory::DocumentArchive
                        || extension_in(&entry.path, DOCUMENT_EXTENSIONS))
            }
            Self::Empty => entry.is_zero_content(),
            Self::System => entry.is_technical() && !entry.is_zero_content(),
        }
    }
}

fn extension_in(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn is_image_path(path: &Path) -> bool {
    extension_in(path, IMAGE_EXTENSIONS)
}

/// Группа диаграммы «Распределение по категориям». Пустое содержимое и
/// технические файлы выделены в отдельные столбцы, чтобы не смешивать
/// личные медиа с ресурсами ПО.
fn chart_category(entry: &BrokenFileEntry) -> BrokenFilter {
    if entry.is_zero_content() {
        return BrokenFilter::Empty;
    }
    if entry.is_technical() {
        return BrokenFilter::System;
    }
    match entry.category {
        BrokenCategory::Image => BrokenFilter::Images,
        BrokenCategory::Video => BrokenFilter::Videos,
        BrokenCategory::Audio => BrokenFilter::Audio,
        BrokenCategory::DocumentArchive => BrokenFilter::Documents,
        BrokenCategory::Empty | BrokenCategory::NullFilled => BrokenFilter::Empty,
    }
}

pub(super) struct BrokenPreview {
    path: PathBuf,
    texture: Option<egui::TextureHandle>,
    failure: Option<String>,
}

pub(super) struct BrokenFilesState {
    pub(super) options: BrokenScanOptions,
    /// Предпочтительное действие после нахождения файлов. `None` — ничего не
    /// выбрано: сканирование только показывает статистику и ничего не двигает.
    pub(super) action_choice: Option<BrokenActionMode>,
    /// Выбранные корни сканирования (диски и/или отдельные папки).
    pub(super) roots: Vec<PathBuf>,
    pub(super) entries: Vec<BrokenFileEntry>,
    pub(super) inspected: Option<usize>,
    pub(super) scanning: bool,
    pub(super) moving: bool,
    pub(super) undoing: bool,
    pub(super) cancel: Option<Arc<AtomicBool>>,
    pub(super) progress: Option<Arc<BrokenProgress>>,
    pub(super) status: Option<(String, bool)>,
    pub(super) scan_outcome: Option<BrokenScanOutcome>,
    pub(super) undo_available: bool,
    pub(super) preview: Option<BrokenPreview>,
    pub(super) show_charts: bool,
    filter: BrokenFilter,
    search: String,
}

impl BrokenFilesState {
    pub(super) fn new(drives: &[PathBuf]) -> Self {
        Self {
            options: BrokenScanOptions::default(),
            action_choice: None,
            roots: drives.to_vec(),
            entries: Vec::new(),
            inspected: None,
            scanning: false,
            moving: false,
            undoing: false,
            cancel: None,
            progress: None,
            status: None,
            scan_outcome: None,
            undo_available: broken_files::has_quarantine_undo(
                &broken_files::quarantine_journal_path(),
            ),
            preview: None,
            show_charts: false,
            filter: BrokenFilter::Personal,
            search: String::new(),
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.scanning || self.moving || self.undoing
    }

    pub(super) fn refresh_undo_available(&mut self) {
        self.undo_available =
            broken_files::has_quarantine_undo(&broken_files::quarantine_journal_path());
    }

    /// Ленивая загрузка/кэширование миниатюры выбранного файла. Повторно
    /// декодирует только при смене строки в инспекторе.
    pub(super) fn ensure_preview(&mut self, ctx: &egui::Context) {
        let Some(entry) = self
            .inspected
            .and_then(|index| self.entries.get(index))
            .cloned()
        else {
            self.preview = None;
            return;
        };
        if self
            .preview
            .as_ref()
            .is_some_and(|preview| same_path(&preview.path, &entry.path))
        {
            return;
        }
        self.preview = Some(load_broken_preview(&entry, ctx));
    }
}

#[derive(Default)]
struct BrokenUiActions {
    start_scan: bool,
    cancel: bool,
    start_move: bool,
    start_recycle_bin: bool,
    start_undo: bool,
    exclude_parent: Option<PathBuf>,
    reveal: Option<PathBuf>,
    open_file: Option<PathBuf>,
    inspect: Option<usize>,
}

fn load_broken_preview(entry: &BrokenFileEntry, ctx: &egui::Context) -> BrokenPreview {
    if !is_image_path(&entry.path) {
        return BrokenPreview {
            path: entry.path.clone(),
            texture: None,
            failure: Some("Предпросмотр изображения недоступен для этого типа файла".to_string()),
        };
    }
    match image::open(&entry.path) {
        Ok(image) => {
            let rgba = image.thumbnail(480, 360).to_rgba8();
            let color = egui::ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            let texture = ctx.load_texture(
                format!("vd_broken_preview_{}", entry.path.display()),
                color,
                egui::TextureOptions::LINEAR,
            );
            BrokenPreview {
                path: entry.path.clone(),
                texture: Some(texture),
                failure: None,
            }
        }
        Err(_) => BrokenPreview {
            path: entry.path.clone(),
            texture: None,
            failure: Some("Предпросмотр недоступен (файл повреждён)".to_string()),
        },
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    } else {
        left == right
    }
}

fn entry_matches(entry: &BrokenFileEntry, filter: BrokenFilter, search_lower: &str) -> bool {
    filter.matches(entry)
        && (search_lower.is_empty()
            || entry
                .path
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(search_lower))
}

fn format_eta(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

fn progress_text(progress: BrokenScanProgress) -> String {
    let eta = progress.eta_seconds.map_or_else(
        || "ETA: —".to_string(),
        |value| format!("ETA: ~{}", format_eta(value)),
    );
    if progress.total_candidates == 0 {
        format!("{eta}  ·  ПОИСК КАНДИДАТОВ…")
    } else {
        format!("{:.0}%  ·  {eta}", progress.percent())
    }
}

// ---------------------------------------------------------------------------
// Фоновые задачи
// ---------------------------------------------------------------------------

fn start_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.broken_files.is_busy() {
        return;
    }
    if let Some(mode) = app.broken_files.action_choice {
        if mode.is_quarantine() {
            let folder = match broken_files::validate_quarantine_folder(
                &app.broken_files.options.quarantine_folder,
            ) {
                Ok(folder) => folder,
                Err(error) => {
                    app.broken_files.status = Some((error, true));
                    app.play_sound(SoundEvent::Warning);
                    return;
                }
            };
            app.broken_files.options.quarantine_folder = folder;
        }
    }
    if !app.broken_files.options.any_enabled() {
        app.broken_files.status = Some((
            "Отметьте хотя бы один тип файлов для проверки.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let roots = effective_scan_roots(&app.broken_files.roots);
    if roots.is_empty() {
        app.broken_files.status = Some(("Выберите хотя бы один диск или папку.".to_string(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let options = app.broken_files.options.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(BrokenProgress::default());
    // Даём UI мгновенную фазу подготовки ещё до старта фонового потока.
    progress.telemetry.start_counting();
    app.broken_files.scanning = true;
    app.broken_files.cancel = Some(cancel.clone());
    app.broken_files.progress = Some(progress.clone());
    app.broken_files.entries.clear();
    app.broken_files.inspected = None;
    app.broken_files.preview = None;
    app.broken_files.scan_outcome = None;
    app.broken_files.filter = BrokenFilter::Personal;
    app.broken_files.search.clear();
    app.broken_files.status = None;
    let tx = app.tx.clone();
    let bg_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let callback_ctx = bg_ctx.clone();
        let callback_progress = progress.clone();
        let telemetry_progress = progress;
        let outcome = broken_files::scan_broken_files_with_telemetry(
            &roots,
            &options,
            &cancel,
            &telemetry_progress.telemetry,
            &move |checked, total| {
                callback_progress.checked.store(checked, Ordering::Relaxed);
                callback_progress.total.store(total, Ordering::Relaxed);
                if checked == total || checked.is_multiple_of(32) {
                    callback_ctx.request_repaint();
                }
            },
        );
        let _ = tx.send(UiMessage::BrokenScanFinished(Box::new(outcome)));
        bg_ctx.request_repaint();
    });
}

pub(super) fn handle_scan_finished(
    app: &mut VideoDupesApp,
    outcome: BrokenScanOutcome,
    ctx: &egui::Context,
) {
    app.broken_files.cancel = None;
    app.broken_files.progress = None;
    app.broken_files.scanning = false;
    if outcome.cancelled {
        // Уже найденные файлы не теряем: пользователь видит их и после отмены.
        let found = outcome.entries.len();
        app.broken_files.entries = outcome.entries.clone();
        if found > 0 {
            app.broken_files.scan_outcome = Some(outcome);
            app.broken_files.filter = BrokenFilter::Personal;
        }
        app.broken_files.inspected = None;
        app.broken_files.preview = None;
        let message = if found > 0 {
            format!(
                "Поиск битых файлов отменён. Уже найдено файлов: {found} — они остались в списке. Файлы не изменялись."
            )
        } else {
            "Поиск битых файлов отменён. Файлы не изменялись.".to_string()
        };
        app.broken_files.status = Some((message, false));
        ctx.request_repaint();
        return;
    }
    let found = outcome.entries.len();
    let technical = outcome
        .entries
        .iter()
        .filter(|entry| entry.is_technical())
        .count();
    let personal = outcome
        .entries
        .iter()
        .filter(|entry| entry.is_user_file())
        .count();
    let total_bytes = outcome
        .entries
        .iter()
        .map(|entry| entry.size)
        .fold(0_u64, u64::saturating_add);
    let mut message = format!(
        "Проверено файлов: {}; найдено битых: {} ({}).",
        outcome.scanned_files,
        found,
        format_size(total_bytes)
    );
    if technical > 0 {
        message.push_str(&format!(
            " Личных файлов: {personal}; системных/ПО и пустых: {technical} — технические файлы не отмечены по умолчанию."
        ));
    }
    if outcome.errors > 0 {
        message.push_str(&format!(" Недоступных папок/ошибок: {}.", outcome.errors));
    }
    app.broken_files.entries = outcome.entries.clone();
    app.broken_files.scan_outcome = Some(outcome);
    app.broken_files.inspected = None;
    app.broken_files.preview = None;
    app.broken_files.filter = BrokenFilter::Personal;
    app.broken_files.status = Some((message, false));
    app.broken_files.refresh_undo_available();
    app.play_sound(if found > 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ScanComplete
    });
    app.queue_scan_toast(
        ctx,
        AppTab::BrokenFiles,
        "ПРОВЕРКА БИТЫХ ФАЙЛОВ ЗАВЕРШЕНА",
        format!("Элементов: {found} · {}", format_size(total_bytes)),
    );
    ctx.request_repaint();
}

fn start_move(app: &mut VideoDupesApp, ctx: &egui::Context) {
    // Кнопка «ОТПРАВИТЬ В КАРАНТИН» всегда переносит файлы в карантин.
    // Пользовательская настройка влияет только на форму карантина.
    let mode = match app.broken_files.action_choice {
        Some(BrokenActionMode::QuarantineFlatFolder) => BrokenActionMode::QuarantineFlatFolder,
        _ => BrokenActionMode::QuarantineKeepStructure,
    };
    start_move_with_mode(app, ctx, Some(mode));
}

fn start_move_with_mode(
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    mode_override: Option<BrokenActionMode>,
) {
    if app.broken_files.is_busy() {
        return;
    }
    let selected: Vec<BrokenFileEntry> = app
        .broken_files
        .entries
        .iter()
        .filter(|entry| entry.selected)
        .cloned()
        .collect();
    if selected.is_empty() {
        app.broken_files.status = Some((
            "Отметьте битые файлы для выбранного действия.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let Some(mode) = mode_override.or(app.broken_files.action_choice) else {
        app.broken_files.status = Some((
            "Выберите действие: карантин или Корзина Windows.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    };
    let folder = if mode.is_quarantine() {
        match broken_files::validate_quarantine_folder(&app.broken_files.options.quarantine_folder)
        {
            Ok(folder) => folder,
            Err(error) => {
                app.broken_files.status = Some((error, true));
                app.play_sound(SoundEvent::Warning);
                return;
            }
        }
    } else {
        String::new()
    };
    if mode.is_quarantine() {
        app.broken_files.options.quarantine_folder = folder.clone();
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(BrokenProgress::default());
    app.broken_files.moving = true;
    app.broken_files.cancel = Some(cancel.clone());
    app.broken_files.progress = Some(progress.clone());
    app.broken_files.status = None;
    let tx = app.tx.clone();
    let bg_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let callback_ctx = bg_ctx.clone();
        let callback_progress = progress;
        let outcome = broken_files::move_selected_with_mode(
            &selected,
            mode,
            &folder,
            &cancel,
            &move |checked, total| {
                callback_progress.checked.store(checked, Ordering::Relaxed);
                callback_progress.total.store(total, Ordering::Relaxed);
                callback_ctx.request_repaint();
            },
        );
        let _ = tx.send(UiMessage::BrokenMoveFinished(Box::new(outcome)));
        bg_ctx.request_repaint();
    });
}

pub(super) fn handle_move_finished(
    app: &mut VideoDupesApp,
    outcome: QuarantineOutcome,
    ctx: &egui::Context,
) {
    app.broken_files.cancel = None;
    app.broken_files.progress = None;
    app.broken_files.moving = false;
    let removed: HashSet<PathBuf> = outcome.removed_paths.iter().cloned().collect();
    let removed_bytes = app
        .broken_files
        .entries
        .iter()
        .filter(|entry| removed.contains(&entry.path))
        .map(|entry| entry.size)
        .fold(0_u64, u64::saturating_add);
    if outcome.moved > 0 {
        let (kind, action) = if outcome.mode == BrokenActionMode::MoveToRecycleBin {
            (
                crate::audit_log::AuditKind::Freed,
                "Битые файлы: отправлено в Корзину Windows",
            )
        } else {
            (
                crate::audit_log::AuditKind::Notice,
                "Битые файлы: перенесено в карантин",
            )
        };
        app.audit_log = crate::audit_log::record(
            kind,
            "БИТЫЕ ФАЙЛЫ",
            action,
            outcome.moved as u64,
            removed_bytes,
        );
    }
    app.broken_files
        .entries
        .retain(|entry| !removed.contains(&entry.path));
    app.broken_files.inspected = None;
    app.broken_files.preview = None;
    app.broken_files.refresh_undo_available();
    let action = if outcome.mode == BrokenActionMode::MoveToRecycleBin {
        "Отправлено в Корзину Windows"
    } else {
        "Перенесено в карантин"
    };
    let message = if outcome.errors.is_empty() {
        if outcome.cancelled {
            format!(
                "Действие отменено: {action} файлов — {}. Уже обработанные файлы остаются в выбранном месте.",
                outcome.moved
            )
        } else if outcome.mode == BrokenActionMode::MoveToRecycleBin {
            format!(
                "Перемещено в Корзину Windows: {} файлов ({:.1} МБ).",
                outcome.moved,
                removed_bytes as f64 / (1024.0 * 1024.0)
            )
        } else {
            format!(
                "Перенесено в карантин файлов: {}. Откат — кнопкой «↩ Отменить последний перенос».",
                outcome.moved
            )
        }
    } else {
        format!(
            "{action}: {}; ошибок: {}. {}",
            outcome.moved,
            outcome.errors.len(),
            outcome
                .errors
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" · ")
        )
    };
    app.broken_files.status = Some((message, !outcome.errors.is_empty()));
    if outcome.mode.is_quarantine() && outcome.moved > 0 {
        let folder_name = app.broken_files.options.quarantine_folder.clone();
        open_quarantine_folders(&outcome, &folder_name);
    }
    app.play_sound(if outcome.errors.is_empty() {
        SoundEvent::ActionSuccess
    } else {
        SoundEvent::Warning
    });
    ctx.request_repaint();
}

fn start_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.broken_files.is_busy() {
        return;
    }
    if !app.broken_files.undo_available {
        app.broken_files.status = Some((
            "Отменять нечего: в журнале нет переносов битых файлов.".to_string(),
            false,
        ));
        return;
    }
    app.broken_files.undoing = true;
    app.broken_files.status = None;
    let tx = app.tx.clone();
    let bg_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome =
            broken_files::undo_last_quarantine_move_at(&broken_files::quarantine_journal_path());
        let _ = tx.send(UiMessage::BrokenUndoFinished(Box::new(outcome)));
        bg_ctx.request_repaint();
    });
}

pub(super) fn handle_undo_finished(
    app: &mut VideoDupesApp,
    outcome: QuarantineUndoOutcome,
    ctx: &egui::Context,
) {
    app.broken_files.undoing = false;
    app.broken_files.refresh_undo_available();
    let message = if !outcome.had_quarantine_transaction {
        "Отменять нечего: в журнале нет переносов битых файлов.".to_string()
    } else if outcome.errors.is_empty() {
        format!(
            "Откат переноса: возвращено файлов — {}; осталось транзакций в журнале — {}.",
            outcome.restored, outcome.remaining_transactions
        )
    } else {
        format!(
            "Откат переноса: возвращено файлов — {}; не удалось вернуть/ошибок — {}. {}",
            outcome.restored,
            outcome.errors.len(),
            outcome
                .errors
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" · ")
        )
    };
    app.broken_files.status = Some((message, !outcome.errors.is_empty()));
    app.play_sound(if outcome.errors.is_empty() {
        SoundEvent::ActionSuccess
    } else {
        SoundEvent::Warning
    });
    ctx.request_repaint();
}

fn cancel_current(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if let Some(flag) = &app.broken_files.cancel {
        flag.store(true, Ordering::Relaxed);
        app.broken_files.status = Some((
            if app.broken_files.scanning {
                "Остановка поиска…".to_string()
            } else {
                "Остановка переноса…".to_string()
            },
            false,
        ));
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// Отрисовка
// ---------------------------------------------------------------------------

pub(super) fn show_broken_files_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut actions = BrokenUiActions::default();
    let drives = app.drives.clone();

    // Левая панель — та же геометрия, что у «УБОРКИ ХВОСТОВ» и «ОЧИСТКИ МУСОРА».
    egui::SidePanel::left("vd_broken_settings_panel")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            show_sidebar(
                ui,
                &mut app.broken_files,
                &drives,
                &mut actions,
                &mut app.last_clicked_drive,
            );
        });

    // Правая панель «ИНСПЕКТОР»: монитор, телеметрия и подробности строки.
    {
        let state = &app.broken_files;
        let (total, free) = selected_volume_space(&state.roots);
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
        let active_types = [
            state.options.images,
            state.options.videos,
            state.options.audio,
            state.options.documents,
            state.options.empty,
        ]
        .iter()
        .filter(|value| **value)
        .count();
        let has_result = state.scan_outcome.is_some();
        let found_now = if state.scanning {
            state
                .progress
                .as_ref()
                .map_or(state.entries.len(), |progress| progress.scan_found_files())
        } else {
            state.entries.len()
        };
        let scan_state = if state.scanning {
            if state
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                "ОСТАНОВКА"
            } else {
                "ИДЁТ ПРОВЕРКА"
            }
        } else if state.moving || state.undoing {
            "ОПЕРАЦИЯ С ФАЙЛАМИ"
        } else if has_result {
            "РЕЗУЛЬТАТ ГОТОВ"
        } else {
            "ОЖИДАНИЕ"
        };
        let inspected_entry = state.inspected.and_then(|index| state.entries.get(index));
        let preview = state.preview.as_ref();
        let details = inspected_entry.map(|entry| {
            let title = entry
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.path.display().to_string());
            let mut rows = vec![
                ("ПОЛНЫЙ ПУТЬ".to_string(), entry.path.display().to_string()),
                (
                    "РАЗМЕР".to_string(),
                    format!("{} байт ({})", entry.size, format_size(entry.size)),
                ),
                ("КАТЕГОРИЯ".to_string(), entry.category.label().to_string()),
                ("ПРИЧИНА".to_string(), entry.reason.clone()),
                (
                    "КЛАСС ФАЙЛА".to_string(),
                    if entry.is_technical() {
                        "Ресурс ПО/системы".to_string()
                    } else {
                        "Личный файл".to_string()
                    },
                ),
            ];
            if entry.is_technical() {
                rows.push((
                    "БЕЗОПАСНОСТЬ".to_string(),
                    "Технический файл: по умолчанию не выбран. Проверьте вручную перед удалением."
                        .to_string(),
                ));
            }
            InspectorDetails {
                title,
                subtitle: format!("{}  •  {}", format_size(entry.size), entry.category.label()),
                rows,
            }
        });
        let has_selection = details.is_some();
        let telemetry = vec![
            ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
            ("СВОБОДНО НА НИХ", free_text, true),
            (
                "АКТИВНЫХ ТИПОВ ФАЙЛОВ",
                format!("{active_types} из 5"),
                false,
            ),
            ("ФИЛЬТР СПИСКА", state.filter.label().to_string(), false),
            (
                "ДЕЙСТВИЕ",
                state
                    .action_choice
                    .map_or("Не выбрано", |mode| mode.label())
                    .to_string(),
                false,
            ),
            ("НАЙДЕНО ФАЙЛОВ", found_now.to_string(), false),
            ("СОСТОЯНИЕ", scan_state.to_string(), true),
        ];
        egui::SidePanel::right("vd_broken_inspector")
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
                        "● ФАЙЛ ВЫБРАН"
                    } else {
                        "○ ФАЙЛ НЕ ВЫБРАН"
                    },
                    selected: has_selection,
                    monitor_mode: "БИТЫЕ ФАЙЛЫ",
                    cache_present: has_result,
                    is_scanning: state.scanning,
                    scroll_id: "vd_broken_inspector_scroll",
                    telemetry: &telemetry,
                    help_title: "Как ищутся повреждённые файлы",
                    help_body: "Проверяются сигнатуры, декодирование и целостность изображений, аудио, видео, документов и архивов, а также пустые и заполненные нулями файлы. Выбранное действие (карантин или корзина) применяется только к отмеченным файлам после отдельного запуска.",
                };
                shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |ui| {
                    if let Some(entry) = inspected_entry {
                        draw_broken_preview(ui, entry, preview);
                        super::system_gui::attribute_badges(ui, &entry.path);
                        if let Some(details) = &details {
                            draw_inspector_details(ui, details);
                        }
                        draw_broken_review_actions(ui, entry, &mut actions);
                    }
                });
            });
    }

    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 18,
            right: 18,
            top: 0,
            bottom: 16,
        }))
        .show(ctx, |ui| {
            let content_rect = ui.max_rect();
            // Подвкладки — в общей верхней полосе центральной области, как в
            // «УБОРКЕ ХВОСТОВ»: одинаковая высота, отступы и кнопка «ДИАГРАММЫ».
            render_center_subtab_bar(app, ui, ctx);
            // Общая полоса рисует кнопку «ДИАГРАММЫ» для битых файлов
            // неактивной. Перекрываем её тем же хотспотом и включаем
            // собственное состояние раскрытия диаграмм.
            {
                let toggle_width = charts_toggle_width(ui);
                let toggle_rect = Rect::from_min_size(
                    pos2(
                        content_rect.right() - toggle_width,
                        content_rect.top() + 18.0,
                    ),
                    vec2(toggle_width, 28.0),
                );
                let response = ui.interact(
                    toggle_rect,
                    egui::Id::new("vd_broken_charts_toggle"),
                    Sense::click(),
                );
                let open = app.broken_files.show_charts;
                paint_charts_toggle(ui, toggle_rect, &response, open);
                if response.clicked() {
                    app.broken_files.show_charts = !open;
                }
            }
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("БИТЫЕ ФАЙЛЫ")
                            .size(18.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "ПОИСК ПОВРЕЖДЁННЫХ ФАЙЛОВ  //  КАРАНТИН С UNDO  //  КОРЗИНА WINDOWS",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            show_main(
                ui,
                &mut app.broken_files,
                &mut app.folder_showcase,
                &mut actions,
            );
            if app.broken_files.is_busy() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        });

    if let Some(index) = actions.inspect {
        app.broken_files.inspected = Some(index);
    }
    if actions.start_scan {
        app.request_scan(ctx, start_scan);
    }
    if actions.cancel {
        cancel_current(app, ctx);
    }
    if actions.start_move {
        start_move(app, ctx);
    }
    if actions.start_recycle_bin {
        start_move_with_mode(app, ctx, Some(BrokenActionMode::MoveToRecycleBin));
    }
    if actions.start_undo {
        start_undo(app, ctx);
    }
    if let Some(parent) = actions.exclude_parent.take() {
        let before = app.broken_files.entries.len();
        app.broken_files.entries.retain(|entry| {
            entry
                .path
                .parent()
                .is_none_or(|entry_parent| !same_path(entry_parent, &parent))
        });
        let removed = before.saturating_sub(app.broken_files.entries.len());
        app.broken_files.inspected = None;
        app.broken_files.preview = None;
        app.broken_files.status = Some((
            format!(
                "Папка исключена из списка: {} (убрано файлов: {removed}).",
                parent.display()
            ),
            false,
        ));
    }
    if let Some(path) = actions.reveal.take() {
        if let Err(error) = reveal_in_explorer(&path) {
            app.broken_files.status =
                Some((format!("Не удалось открыть Проводник: {error}"), true));
        }
    }
    if let Some(path) = actions.open_file.take() {
        if let Err(error) = open_file_with_default_app(&path) {
            app.broken_files.status = Some((format!("Не удалось открыть файл: {error}"), true));
        }
    }
    app.broken_files.ensure_preview(ctx);
}

fn charts_toggle_width(ui: &Ui) -> f32 {
    let text_width = ui
        .painter()
        .layout_no_wrap("📊 ДИАГРАММЫ".to_owned(), FontId::proportional(10.5), TEXT)
        .size()
        .x;
    (text_width + 52.0).max(134.0)
}

fn paint_charts_toggle(ui: &mut Ui, rect: Rect, response: &egui::Response, open: bool) {
    let hovered = response.hovered();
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
    let text_color = if open || hovered { WHITE } else { TEXT };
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
        rect.center(),
        Align2::CENTER_CENTER,
        "📊 ДИАГРАММЫ",
        FontId::proportional(10.5),
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

#[cfg(windows)]
fn open_file_with_default_app(path: &Path) -> std::io::Result<()> {
    Command::new("cmd")
        .arg("/C")
        .arg("start")
        .arg("")
        .arg(path.as_os_str())
        .spawn()
        .map(|_| ())
}

#[cfg(not(windows))]
fn open_file_with_default_app(path: &Path) -> std::io::Result<()> {
    Command::new("xdg-open").arg(path).spawn().map(|_| ())
}

/// Открывает папки карантина в Проводнике сразу после переноса, чтобы
/// пользователь видел, куда именно попали файлы. Для каждого диска
/// вычисляется `<DriveRoot>\<имя папки карантина>`.
fn open_quarantine_folders(outcome: &QuarantineOutcome, folder_name: &str) {
    let mut opened: HashSet<PathBuf> = HashSet::new();
    for path in &outcome.removed_paths {
        let Some(root) = path.ancestors().last() else {
            continue;
        };
        let directory = root.join(folder_name);
        if directory.is_dir() && opened.insert(directory.clone()) {
            let _ = Command::new("explorer.exe").arg(&directory).spawn();
        }
    }
    if opened.is_empty() {
        let directory = PathBuf::from(folder_name);
        if directory.is_dir() {
            let _ = Command::new("explorer.exe").arg(&directory).spawn();
        }
    }
}

/// Кнопка в тёмно-сланцевом стиле с ярким малиновым hover/active.
fn slate_button(ui: &mut Ui, label: &str, active: bool, height: f32) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), WHITE);
    let width = (galley.size().x + 26.0).max(56.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let (fill, stroke, text_color) = if active {
        (Color32::from_rgb(58, 16, 22), ACCENT_BRIGHT, WHITE)
    } else if hovered || pressed {
        (SLATE_BUTTON_HOVER, Color32::from_rgb(255, 104, 112), WHITE)
    } else {
        (
            SLATE_BUTTON_FILL,
            SLATE_BUTTON_BORDER,
            Color32::from_rgb(232, 232, 236),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(2), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(12.0),
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn draw_broken_preview(ui: &mut Ui, entry: &BrokenFileEntry, preview: Option<&BrokenPreview>) {
    Frame::new()
        .fill(SCAN_CARD_BG)
        .stroke(Stroke::new(1.0_f32, SCAN_CARD_BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("ПРЕДПРОСМОТР")
                    .size(10.5)
                    .color(SCAN_CRIMSON_LIGHT)
                    .strong(),
            );
            ui.add_space(5.0);
            let current = preview.filter(|preview| same_path(&preview.path, &entry.path));
            if let Some(texture) = current.and_then(|preview| preview.texture.as_ref()) {
                let source = texture.size_vec2();
                let max_width = ui.available_width().max(60.0);
                let scale = (max_width / source.x).min(210.0 / source.y).min(1.0);
                let size = vec2((source.x * scale).max(1.0), (source.y * scale).max(1.0));
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                ui.painter().image(
                    texture.id(),
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(2),
                    Stroke::new(1.0_f32, BORDER),
                    egui::StrokeKind::Inside,
                );
            } else {
                let message = current
                    .and_then(|preview| preview.failure.as_deref())
                    .unwrap_or("Загрузка предпросмотра…");
                Frame::new()
                    .fill(Color32::from_rgb(30, 26, 32))
                    .stroke(Stroke::new(
                        1.0_f32,
                        if current.is_some() {
                            SCAN_CARD_BORDER
                        } else {
                            BORDER
                        },
                    ))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(10, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(message).size(11.5).color(TEXT).strong());
                    });
            }
            ui.add_space(3.0);
            ui.label(
                RichText::new(if is_image_path(&entry.path) {
                    "Миниатюра изображения"
                } else {
                    "Тип файла не поддерживает предпросмотр изображения"
                })
                .size(10.5)
                .color(MUTED),
            );
        });
}

fn draw_broken_review_actions(ui: &mut Ui, entry: &BrokenFileEntry, actions: &mut BrokenUiActions) {
    ui.add_space(10.0);
    ui.label(
        RichText::new("РУЧНАЯ ПРОВЕРКА")
            .size(10.5)
            .color(ACCENT_BRIGHT)
            .strong(),
    );
    ui.add_space(4.0);
    if slate_button(ui, "📄 Открыть файл", false, 30.0)
        .on_hover_text("Открыть файл в приложении Windows по умолчанию (cmd /C start)")
        .clicked()
    {
        actions.open_file = Some(entry.path.clone());
    }
    ui.add_space(4.0);
    if slate_button(ui, "📂 Показать в папке", false, 30.0)
        .on_hover_text("Показать файл в Проводнике с выделением")
        .clicked()
    {
        actions.reveal = Some(entry.path.clone());
    }
}

/// Тёмная карточка секции сайдбара с crimson-акцентом слева от заголовка.
fn sidebar_card(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(Color32::from_rgb(0x11, 0x13, 0x19))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x20, 0x23, 0x2E)))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(10, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 14.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(4.0);
                ui.label(RichText::new(title).size(10.8).color(TEXT).strong());
            });
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            add_contents(ui);
        });
}

/// Полноширинная строка-переключатель: тёмная карточка с crimson-рамкой в
/// активном состоянии. Клик по всей строке меняет значение.
fn toggle_row(
    ui: &mut Ui,
    checked: &mut bool,
    label: &str,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    let width = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 30.0), sense);
    let hovered = enabled && response.hovered();
    let active = *checked;
    if enabled && response.clicked() {
        *checked = !*checked;
    }
    let fill = if active {
        Color32::from_rgb(48, 16, 22)
    } else if hovered {
        Color32::from_rgb(28, 23, 29)
    } else {
        Color32::from_rgb(22, 23, 29)
    };
    let stroke = if active {
        ACCENT_BRIGHT
    } else if hovered {
        Color32::from_rgb(142, 40, 49)
    } else {
        Color32::from_rgb(0x20, 0x23, 0x2E)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    let marker = Rect::from_min_size(
        pos2(rect.left() + 9.0, rect.center().y - 5.0),
        vec2(10.0, 10.0),
    );
    painter.rect_filled(
        marker,
        CornerRadius::same(2),
        if active {
            ACCENT_BRIGHT
        } else {
            Color32::from_rgb(14, 15, 20)
        },
    );
    painter.rect_stroke(
        marker,
        CornerRadius::same(2),
        Stroke::new(
            1.0_f32,
            if active {
                Color32::from_rgb(255, 120, 128)
            } else {
                Color32::from_rgb(74, 78, 92)
            },
        ),
        egui::StrokeKind::Inside,
    );
    if active {
        painter.add(egui::Shape::line(
            vec![
                pos2(marker.left() + 2.2, marker.center().y),
                pos2(marker.center().x - 0.4, marker.bottom() - 2.4),
                pos2(marker.right() - 1.8, marker.top() + 2.5),
            ],
            Stroke::new(1.6_f32, WHITE),
        ));
    }
    painter.text(
        pos2(marker.right() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        if !enabled {
            MUTED
        } else if active {
            WHITE
        } else {
            TEXT
        },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text(hint)
}

fn small_chip_button(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let (fill, stroke, color) = if active {
        (Color32::from_rgb(44, 16, 21), ACCENT_BRIGHT, WHITE)
    } else {
        (CARD_ALT, BORDER, TEXT)
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(color).strong())
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, stroke))
            .corner_radius(CornerRadius::same(2)),
    )
}

fn show_sidebar(
    ui: &mut Ui,
    state: &mut BrokenFilesState,
    drives: &[PathBuf],
    actions: &mut BrokenUiActions,
    last_clicked_drive: &mut Option<PathBuf>,
) {
    let busy = state.is_busy();
    let scanning = state.scanning;
    let moving = state.moving;
    let status = state.status.clone();
    settings_shell(
        ui,
        "КОНФИГУРАЦИЯ ПРОВЕРКИ",
        "БИТЫЕ ФАЙЛЫ // ИСТОЧНИКИ · ТИПЫ",
        "vd_broken_sidebar_scroll",
        |ui| {
            show_sidebar_sections(ui, state, drives, last_clicked_drive);
        },
        |ui| {
            let inner_w = ui.available_width();
            let (label, enabled, danger, hint) = if scanning {
                (
                    "⏹ ОСТАНОВИТЬ ПРОВЕРКУ",
                    true,
                    true,
                    "Текущая проверка будет прервана. Файлы не изменяются.",
                )
            } else if moving {
                (
                    "⏹ ОСТАНОВИТЬ ПЕРЕНОС",
                    true,
                    true,
                    "Уже обработанные файлы останутся в выбранном месте.",
                )
            } else {
                (
                    "🔍 НАЙТИ БИТЫЕ ФАЙЛЫ",
                    !busy,
                    false,
                    "Сканирование выполняется в фоне; интерфейс остаётся отзывчивым.",
                )
            };
            if big_action_button(ui, inner_w, label, enabled, danger).clicked() {
                if scanning || moving {
                    actions.cancel = true;
                } else {
                    actions.start_scan = true;
                }
            }
            ui.add_space(5.0);
            ui.label(RichText::new(hint).size(11.5).color(MUTED));
            if let Some((text, error)) = &status {
                ui.add_space(6.0);
                ui.label(RichText::new(text).size(11.5).color(if *error {
                    ERROR_TEXT
                } else {
                    TEXT
                }));
            }
        },
    );
}

fn big_action_button(
    ui: &mut Ui,
    width: f32,
    label: &str,
    enabled: bool,
    danger: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 46.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        Color32::from_rgb(28, 20, 24)
    } else if danger && hovered {
        ACCENT_BRIGHT
    } else if danger {
        Color32::from_rgb(168, 18, 28)
    } else if hovered {
        Color32::from_rgb(238, 22, 32)
    } else {
        ACCENT_BRIGHT
    };
    let stroke = if enabled && hovered {
        Color32::from_rgb(255, 108, 116)
    } else if enabled {
        ACCENT_BRIGHT
    } else {
        CARD_BORDER
    };
    let fg = if enabled {
        WHITE
    } else {
        Color32::from_rgb(118, 98, 104)
    };
    ui.painter().rect_filled(rect, CornerRadius::same(3), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(14.0),
        fg,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn show_sidebar_sections(
    ui: &mut Ui,
    state: &mut BrokenFilesState,
    drives: &[PathBuf],
    last_clicked_drive: &mut Option<PathBuf>,
) {
    let busy = state.is_busy();
    // Заголовок карточки источников — тот же `config_card_icon`, что у
    // «ВИДЕО» и «УБОРКИ ХВОСТОВ»: сетка плиток дисков начинается на одном Y.
    config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
        let _ = source_picker_block(
            ui,
            "vd_broken_drive_chips",
            drives,
            &mut state.roots,
            "Выберите папку для поиска битых файлов",
            !busy,
            last_clicked_drive,
        );
    });
    ui.add_space(12.0);

    sidebar_card(ui, "ТИПЫ ФАЙЛОВ", |ui| {
        let enabled = !busy;
        toggle_row(
            ui,
            &mut state.options.images,
            "Изображения",
            enabled,
            "JPEG, PNG, WebP, BMP, GIF — проверка сигнатур и декодирования.",
        );
        toggle_row(
            ui,
            &mut state.options.videos,
            "Видео",
            enabled,
            "MP4, MKV, AVI, MOV — проверка заголовков и целостности контейнера.",
        );
        toggle_row(
            ui,
            &mut state.options.audio,
            "Аудио",
            enabled,
            "MP3, FLAC, OGG, WAV, M4A — проверка заголовков и декодирования.",
        );
        toggle_row(
            ui,
            &mut state.options.documents,
            "Документы/Архивы",
            enabled,
            "PDF, ZIP, DOCX, XLSX — проверка структуры и целостности.",
        );
        toggle_row(
            ui,
            &mut state.options.empty,
            "Пустые (0 Б)",
            enabled,
            "Файлы нулевого размера и файлы, полностью заполненные нулями.",
        );
    });
    ui.add_space(8.0);

    sidebar_card(
        ui,
        "ДЕЙСТВИЕ ПОСЛЕ НАХОЖДЕНИЯ",
        |ui| {
            let mut choice = state.action_choice;
            for (mode, label, hint) in [
                (
                    BrokenActionMode::QuarantineKeepStructure,
                    "В карантин (с сохранением папок)",
                    "Папка создаётся в корне каждого диска; вложенная структура сохраняется. Все переносы попадают в Undo-журнал.",
                ),
                (
                    BrokenActionMode::QuarantineFlatFolder,
                    "В одну общую папку (без подпапок)",
                    "Все файлы переносятся в одну общую папку в корне диска. Совпадения имён автоматически получают суффикс _1, _2, … и записываются в Undo-журнал.",
                ),
                (
                    BrokenActionMode::MoveToRecycleBin,
                    "Удалить в Корзину Windows",
                    "Файлы отправляются в Корзину Windows через безопасный помощник проекта. Откат кнопкой журнала для корзины недоступен.",
                ),
            ] {
                let mut checked = choice == Some(mode);
                let before = checked;
                toggle_row(ui, &mut checked, label, !busy, hint);
                if checked != before {
                    choice = if checked { Some(mode) } else { None };
                }
            }
            state.action_choice = choice;
            let quarantine_selected = choice.is_some_and(|mode| mode.is_quarantine());
            ui.add_space(2.0);
            ui.label(
                RichText::new("Имя папки карантина")
                    .size(10.8)
                    .color(MUTED)
                    .strong(),
            );
            ui.add_enabled(
                !busy && quarantine_selected,
                egui::TextEdit::singleline(&mut state.options.quarantine_folder)
                    .desired_width(ui.available_width())
                    .font(egui::TextStyle::Monospace)
                    .text_color(TEXT),
            );
            ui.add_space(2.0);
            let note = match choice {
                Some(BrokenActionMode::QuarantineKeepStructure) => {
                    "Карантин: структура папок сохраняется, доступен Undo."
                }
                Some(BrokenActionMode::QuarantineFlatFolder) => {
                    "Карантин: одна общая папка, доступен Undo."
                }
                Some(BrokenActionMode::MoveToRecycleBin) => "Корзина Windows: без журнала отката.",
                None => {
                    "Ничего не выбрано: сканирование только покажет статистику, файлы не изменяются."
                }
            };
            ui.label(RichText::new(note).size(10.8).color(MUTED));
        },
    );
}

fn show_main(
    ui: &mut Ui,
    state: &mut BrokenFilesState,
    folder_showcase: &mut FolderShowcaseState,
    actions: &mut BrokenUiActions,
) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    // Нижняя полоса резервируется ДО таблицы, чтобы результаты всегда
    // получали оставшуюся высоту и не сворачивались в пустую область.
    egui::TopBottomPanel::bottom("broken_files_bottom_bar")
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 0,
            right: 0,
            top: 0,
            bottom: 0,
        }))
        .show_inside(ui, |ui| {
            show_bottom_action_bar(ui, state, actions);
        });
    show_toolbar(ui, state);
    ui.add_space(6.0);
    if !state.entries.is_empty() {
        show_filter_bar(ui, state);
        ui.add_space(6.0);
    }
    if state.show_charts {
        show_charts_strip(ui, state);
        ui.add_space(8.0);
    }
    let table_h = ui.available_height().max(220.0);
    show_results_area(ui, state, folder_showcase, table_h, actions);
}

const CATEGORY_FILTERS: [BrokenFilter; 6] = [
    BrokenFilter::Images,
    BrokenFilter::Videos,
    BrokenFilter::Audio,
    BrokenFilter::Documents,
    BrokenFilter::Empty,
    BrokenFilter::System,
];

const SIZE_BUCKETS: [(&str, u64, u64); 6] = [
    ("< 1 КБ", 0, 1024),
    ("1 КБ – 1 МБ", 1024, 1024 * 1024),
    ("1 – 10 МБ", 1024 * 1024, 10 * 1024 * 1024),
    ("10 – 100 МБ", 10 * 1024 * 1024, 100 * 1024 * 1024),
    ("100 МБ – 1 ГБ", 100 * 1024 * 1024, 1024 * 1024 * 1024),
    ("≥ 1 ГБ", 1024 * 1024 * 1024, u64::MAX),
];

fn show_charts_strip(ui: &mut Ui, state: &mut BrokenFilesState) {
    if state.entries.is_empty() {
        render_charts_empty_state(ui, "БИТЫЕ ФАЙЛЫ");
        return;
    }
    let category_rows: Vec<(String, usize, u64, Option<BrokenFilter>)> = CATEGORY_FILTERS
        .iter()
        .map(|filter| {
            let mut count = 0_usize;
            let mut bytes = 0_u64;
            for entry in &state.entries {
                if chart_category(entry) == *filter {
                    count += 1;
                    bytes = bytes.saturating_add(entry.size);
                }
            }
            (filter.label().to_string(), count, bytes, Some(*filter))
        })
        .collect();
    let size_rows: Vec<(String, usize, u64, Option<BrokenFilter>)> = SIZE_BUCKETS
        .iter()
        .map(|(label, minimum, maximum)| {
            let mut count = 0_usize;
            let mut bytes = 0_u64;
            for entry in &state.entries {
                if entry.size >= *minimum && entry.size < *maximum {
                    count += 1;
                    bytes = bytes.saturating_add(entry.size);
                }
            }
            ((*label).to_string(), count, bytes, None)
        })
        .collect();
    let mut chosen_filter: Option<BrokenFilter> = None;
    Frame::new()
        .fill(CHART_PANEL_BG)
        .stroke(Stroke::new(1.0_f32, SCAN_CARD_BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("📊 ДИАГРАММЫ // БИТЫЕ ФАЙЛЫ")
                        .size(11.0)
                        .color(SCAN_CRIMSON_LIGHT)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("Нажмите на столбец категории, чтобы отфильтровать список")
                            .size(10.5)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(6.0);
            ui.columns(2, |columns| {
                chosen_filter = draw_broken_bar_chart(
                    &mut columns[0],
                    "vd_broken_chart_categories",
                    "РАСПРЕДЕЛЕНИЕ ПО КАТЕГОРИЯМ",
                    "количество / объём",
                    &category_rows,
                );
                let _ = draw_broken_bar_chart(
                    &mut columns[1],
                    "vd_broken_chart_size",
                    "ПРИЧИНЫ И РАЗМЕРНЫЕ ГРУППЫ",
                    "количество / объём по размеру",
                    &size_rows,
                );
            });
        });
    if let Some(filter) = chosen_filter {
        state.filter = filter;
    }
}

fn draw_broken_bar_chart(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    subtitle: &str,
    rows: &[(String, usize, u64, Option<BrokenFilter>)],
) -> Option<BrokenFilter> {
    let mut clicked: Option<BrokenFilter> = None;
    Frame::new()
        .fill(CHART_CARD_BG)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(10.5).color(TEXT).strong());
            ui.label(RichText::new(subtitle).size(10.0).color(MUTED));
            ui.add_space(4.0);
            let max_count = rows.iter().map(|row| row.1).max().unwrap_or(0).max(1);
            for (index, (label, count, bytes, filter)) in rows.iter().enumerate() {
                let row_height = 21.0;
                let (row_rect, _) = ui.allocate_exact_size(
                    vec2(ui.available_width().max(80.0), row_height),
                    Sense::hover(),
                );
                let label_width = (row_rect.width() * 0.36).clamp(72.0, 132.0);
                let value_width = 74.0;
                let bar_left = row_rect.left() + label_width;
                let bar_right = (row_rect.right() - value_width).max(bar_left + 20.0);
                let track = Rect::from_min_max(
                    pos2(bar_left, row_rect.top() + 5.0),
                    pos2(bar_right, row_rect.bottom() - 5.0),
                );
                let painter = ui.painter().clone();
                painter.rect_filled(track, CornerRadius::same(2), SCAN_TRACK);
                if *count > 0 {
                    let ratio = (*count as f32 / max_count as f32).clamp(0.0, 1.0);
                    let fill_width = (track.width() * ratio).clamp(2.0, track.width());
                    let fill_rect =
                        Rect::from_min_size(track.min, vec2(fill_width, track.height()));
                    let response =
                        ui.interact(fill_rect, ui.id().with((id_salt, index)), Sense::click());
                    let hovered = response.hovered();
                    painter.rect_filled(
                        fill_rect,
                        CornerRadius::same(2),
                        if hovered { SCAN_CRIMSON } else { CHART_BAR },
                    );
                    if hovered {
                        // Подсветка строго внутри заполненной части столбца.
                        painter.rect_stroke(
                            fill_rect,
                            CornerRadius::same(2),
                            Stroke::new(1.0_f32, SCAN_CRIMSON_LIGHT),
                            egui::StrokeKind::Inside,
                        );
                        let highlight = Rect::from_min_max(
                            pos2(fill_rect.left() + 2.0, fill_rect.top() + 2.0),
                            pos2(
                                (fill_rect.right() - 2.0).max(fill_rect.left() + 3.0),
                                (fill_rect.top() + 5.0).min(fill_rect.bottom() - 1.0),
                            ),
                        );
                        if highlight.width() > 0.0 && highlight.height() > 0.0 {
                            painter.rect_filled(
                                highlight,
                                CornerRadius::same(1),
                                SCAN_CRIMSON_LIGHT,
                            );
                        }
                    }
                    let response = response.on_hover_text(format!(
                        "{}: {} файлов · {}",
                        label,
                        count,
                        format_size(*bytes)
                    ));
                    if response.clicked() {
                        if let Some(filter) = filter {
                            clicked = Some(*filter);
                        }
                    }
                }
                let painter = ui.painter();
                painter.text(
                    pos2(row_rect.left(), row_rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::proportional(11.0),
                    TEXT,
                );
                painter.text(
                    pos2(row_rect.right(), row_rect.center().y),
                    Align2::RIGHT_CENTER,
                    format!("{} · {}", count, format_size(*bytes)),
                    FontId::proportional(10.5),
                    MUTED,
                );
            }
        });
    clicked
}

fn show_toolbar(ui: &mut Ui, state: &BrokenFilesState) {
    let scanned = if state.scanning {
        state
            .progress
            .as_ref()
            .map_or(0, |progress| progress.snapshot().scanned_files)
    } else {
        state
            .scan_outcome
            .as_ref()
            .map_or(0, |outcome| outcome.scanned_files)
    };
    let found = if state.scanning {
        state
            .progress
            .as_ref()
            .map_or(0, |progress| progress.scan_found_files())
    } else {
        state.entries.len()
    };
    let selected_count = state.entries.iter().filter(|entry| entry.selected).count();
    let selected_bytes = state
        .entries
        .iter()
        .filter(|entry| entry.selected)
        .map(|entry| entry.size)
        .fold(0_u64, u64::saturating_add);
    let progress = if state.scanning {
        state.progress.as_ref().map_or_else(
            || BrokenScanProgress::from_counters(0, 0, Duration::ZERO),
            |progress| progress.snapshot(),
        )
    } else if state.scan_outcome.is_some() {
        BrokenScanProgress::from_counters(1, 1, Duration::ZERO)
    } else {
        BrokenScanProgress::from_counters(0, 0, Duration::ZERO)
    };
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new(format!(
                            "ПРОСМОТРЕНО: {scanned}     НАЙДЕНО БИТЫХ: {}     ВЫБРАНО: {selected_count} ({})",
                            found,
                            format_size(selected_bytes)
                        ))
                        .size(12.8)
                        .color(TEXT)
                        .strong(),
                    );
                    let total_bytes = state
                        .entries
                        .iter()
                        .map(|entry| entry.size)
                        .fold(0_u64, u64::saturating_add);
                    ui.label(
                        RichText::new(format!(
                            "Общий объём найденного: {}. Папка карантина: «{}».",
                            format_size(total_bytes),
                            state.options.quarantine_folder
                        ))
                        .size(11.5)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // После завершения проверки полоса прогресса скрывается
                    // полностью и не отнимает высоту у таблицы результатов.
                    if state.scanning {
                        ui.add(
                            egui::ProgressBar::new(progress.progress_ratio.clamp(0.0, 1.0))
                                .desired_width(260.0)
                                .fill(ACCENT_BRIGHT)
                                .text(
                                    RichText::new(progress_text(progress))
                                        .size(12.0)
                                        .color(WHITE),
                                ),
                        );
                    }
                });
            });
            // После сканирования показываем разбивку найденного по категориям:
            // количество и суммарный объём. Это позволяет оценить ситуацию до
            // любого действия с файлами.
            if !state.scanning && state.scan_outcome.is_some() && !state.entries.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                    ui.label(
                        RichText::new("СТАТИСТИКА ПО КАТЕГОРИЯМ:")
                            .size(10.5)
                            .color(SCAN_CRIMSON_LIGHT)
                            .strong(),
                    );
                    for filter in CATEGORY_FILTERS {
                        let mut count = 0_usize;
                        let mut bytes = 0_u64;
                        for entry in &state.entries {
                            if chart_category(entry) == filter {
                                count += 1;
                                bytes = bytes.saturating_add(entry.size);
                            }
                        }
                        if count == 0 {
                            continue;
                        }
                        Frame::new()
                            .fill(CHART_CARD_BG)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(CornerRadius::same(3))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{}: {} · {}",
                                        filter.label(),
                                        count,
                                        format_size(bytes)
                                    ))
                                    .size(10.5)
                                    .color(TEXT),
                                );
                            });
                    }
                });
            }
        });
}

fn show_filter_bar(ui: &mut Ui, state: &mut BrokenFilesState) {
    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for filter in BrokenFilter::CHIPS {
                    let count = state
                        .entries
                        .iter()
                        .filter(|entry| filter.matches(entry))
                        .count();
                    let label = format!("{} ({count})", filter.label());
                    if small_chip_button(ui, &label, state.filter == filter).clicked() {
                        state.filter = filter;
                    }
                }
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut state.search)
                        .hint_text("Поиск по имени или пути...")
                        .desired_width(230.0)
                        .font(egui::TextStyle::Monospace)
                        .text_color(TEXT),
                );
                if !state.search.is_empty()
                    && small_chip_button(ui, "✕", false)
                        .on_hover_text("Очистить поиск")
                        .clicked()
                {
                    state.search.clear();
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let filter = state.filter;
                let search = state.search.trim().to_ascii_lowercase();
                let visible_total = state
                    .entries
                    .iter()
                    .filter(|entry| entry_matches(entry, filter, &search))
                    .count();
                let visible_selected = state
                    .entries
                    .iter()
                    .filter(|entry| {
                        entry.selected && entry_matches(entry, filter, &search)
                    })
                    .count();
                let technical_total = state
                    .entries
                    .iter()
                    .filter(|entry| entry.is_technical())
                    .count();
                let technical_selected = state
                    .entries
                    .iter()
                    .filter(|entry| entry.is_technical() && entry.selected)
                    .count();
                let all_view_selected = visible_total > 0 && visible_selected == visible_total;
                let none_view_selected = visible_selected == 0;
                let technical_cleared = technical_total > 0 && technical_selected == 0;
                if slate_button(ui, "Выбрать текущую выборку", all_view_selected, 28.0)
                    .on_hover_text("Отметить все файлы в текущем фильтре и поиске")
                    .clicked()
                {
                    for entry in state.entries.iter_mut() {
                        if entry_matches(entry, filter, &search) {
                            entry.selected = true;
                        }
                    }
                }
                if slate_button(ui, "Снять выбор", none_view_selected, 28.0)
                    .on_hover_text("Снять отметки со всех файлов в текущем фильтре и поиске")
                    .clicked()
                {
                    for entry in state.entries.iter_mut() {
                        if entry_matches(entry, filter, &search) {
                            entry.selected = false;
                        }
                    }
                }
                if slate_button(
                    ui,
                    "Снять выбор с ресурсов ПО/игр",
                    technical_cleared,
                    28.0,
                )
                .on_hover_text("Оставить отмеченными только личные файлы пользователя")
                .clicked()
                {
                    for entry in state.entries.iter_mut() {
                        if entry.is_technical() {
                            entry.selected = false;
                        }
                    }
                }
                ui.label(
                    RichText::new(
                        "Личные файлы отмечены по умолчанию; системные/ПО и пустые 0 Б — нет. Проверяйте перед удалением.",
                    )
                    .size(11.5)
                    .color(MUTED),
                );
            });
        });
}

fn columns(available: f32) -> [f32; 6] {
    let gap = 8.0;
    let checkbox = 22.0;
    let quick = 82.0;
    let size = 76.0;
    let name = (available * 0.20).clamp(100.0, 240.0);
    let reason = (available * 0.25).clamp(120.0, 300.0);
    let path = (available - checkbox - quick - size - name - reason - gap * 6.0).max(60.0);
    [checkbox, name, reason, size, path, quick]
}

fn fixed_cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(width, ROW_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            add(ui);
        },
    );
}

fn reason_badge(ui: &mut Ui, entry: &BrokenFileEntry, max_width: f32) {
    let gray = matches!(
        entry.category,
        BrokenCategory::Empty | BrokenCategory::NullFilled
    );
    let (bg, border, text) = if gray {
        (
            EMPTY_BADGE_BG,
            Color32::from_rgb(90, 90, 104),
            EMPTY_BADGE_TEXT,
        )
    } else {
        (BADGE_BG, ACCENT_BRIGHT, BADGE_TEXT)
    };
    let reason_width = if entry.is_technical() {
        (max_width - 118.0).max(70.0)
    } else {
        max_width
    };
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_max_width((reason_width - 12.0).max(30.0));
            ui.add(
                egui::Label::new(
                    RichText::new(entry.reason.as_str())
                        .size(12.0)
                        .color(text)
                        .strong(),
                )
                .truncate(),
            )
            .on_hover_text(format!("{} · {}", entry.category.label(), entry.reason));
        });
    if entry.is_technical() {
        Frame::new()
            .fill(APP_BADGE_BG)
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(122, 84, 40)))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Система / ПО / 0 Б")
                        .size(11.5)
                        .color(APP_BADGE_TEXT)
                        .strong(),
                );
            });
    }
}

fn show_results_area(
    ui: &mut Ui,
    state: &mut BrokenFilesState,
    folder_showcase: &mut FolderShowcaseState,
    table_h: f32,
    actions: &mut BrokenUiActions,
) {
    if state.scanning {
        show_scanning_area(ui, state, table_h, actions);
        return;
    }
    if state.entries.is_empty() {
        show_empty_state(ui, state, folder_showcase, table_h);
        return;
    }
    let search = state.search.trim().to_ascii_lowercase();
    let filter = state.filter;
    let inspected = state.inspected;
    let visible: Vec<usize> = state
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry_matches(entry, filter, &search))
        .map(|(index, _)| index)
        .collect();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let cols = columns(ui.available_width());
            show_table_header(ui, cols);
            ui.add_space(3.0);
            if visible.is_empty() {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Ничего не найдено по текущему фильтру или поиску.")
                            .size(13.5)
                            .color(TEXT)
                            .strong(),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Измените категорию, очистите поиск или нажмите «Все».")
                            .size(12.0)
                            .color(MUTED),
                    );
                });
                return;
            }
            // Высота прокрутки всегда положительная и берётся из реально
            // доступной высоты после резервирования нижней полосы.
            let table_h = (table_h - 38.0).max(140.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("broken_files_rows")
                .max_height(table_h)
                .auto_shrink([false, false])
                .show_rows(ui, ROW_HEIGHT, visible.len(), |ui, row_range| {
                    restore_content_visuals(ui);
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    for row in row_range {
                        let index = visible[row];
                        let entry = &mut state.entries[index];
                        show_result_row(
                            ui,
                            entry,
                            index,
                            &cols,
                            actions,
                            true,
                            inspected == Some(index),
                        );
                    }
                });
        });
}

fn show_scanning_area(
    ui: &mut Ui,
    state: &mut BrokenFilesState,
    table_h: f32,
    actions: &mut BrokenUiActions,
) {
    let snapshot = state
        .progress
        .as_ref()
        .map(|progress| progress.scan_snapshot())
        .unwrap_or_default();
    ui.ctx().request_repaint();
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.set_width(ui.available_width());
        show_scan_progress_card(ui, &snapshot);
        ui.add_space(10.0);
        show_scanning_results(ui, state, snapshot, table_h, actions);
    });
}

fn show_scan_progress_card(ui: &mut Ui, snapshot: &BrokenScanTelemetrySnapshot) {
    // Пока фоновый поток не успел выставить флаг, показываем фазу подготовки:
    // пользователь получает мгновенный отклик сразу после запуска проверки.
    let counting =
        snapshot.is_counting || snapshot.scan_started_at.is_none() || snapshot.total_files == 0;
    Frame::new()
        .fill(SCAN_CARD_BG)
        .stroke(Stroke::new(1.0_f32, SCAN_CARD_BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (accent, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
            ui.painter()
                .rect_filled(accent, CornerRadius::same(2), SCAN_CRIMSON);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("● АКТИВНОЕ СКАНИРОВАНИЕ")
                        .size(11.0)
                        .color(SCAN_CRIMSON_LIGHT)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(if counting {
                            "ФАЗА 1 / 2 · ПОДСЧЁТ ФАЙЛОВ"
                        } else {
                            "ФАЗА 2 / 2 · ПРОВЕРКА ЦЕЛОСТНОСТИ"
                        })
                        .size(11.0)
                        .color(MUTED)
                        .strong(),
                    );
                });
            });
            ui.add_space(8.0);
            if counting {
                show_scan_counting_phase(ui, snapshot);
            } else {
                show_scan_verification_phase(ui, snapshot);
            }
        });
}

fn show_scan_counting_phase(ui: &mut Ui, snapshot: &BrokenScanTelemetrySnapshot) {
    ui.label(
        RichText::new("ПОДГОТОВКА // ПОДСЧЁТ ФАЙЛОВ ДЛЯ ПРОВЕРКИ...")
            .size(18.0)
            .color(WHITE)
            .strong(),
    );
    ui.add_space(5.0);
    ui.label(
        RichText::new(
            "Быстрый предварительный проход по выбранным источникам: тяжёлое декодирование содержимого ещё не запущено.",
        )
        .size(12.0)
        .color(MUTED),
    );
    ui.add_space(14.0);
    paint_scan_indeterminate_bar(ui);
    ui.add_space(10.0);
    ui.label(
        RichText::new(format!("Найдено кандидатов: {}", snapshot.counted_files))
            .size(15.0)
            .color(TEXT)
            .strong(),
    );
}

fn show_scan_verification_phase(ui: &mut Ui, snapshot: &BrokenScanTelemetrySnapshot) {
    let total = snapshot.total_files.max(1);
    let ratio = (snapshot.processed_files as f32 / total as f32).clamp(0.0, 1.0);
    let percent = (ratio * 100.0).floor() as u32;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ПРОВЕРКА ЦЕЛОСТНОСТИ ФАЙЛОВ //")
                .size(18.0)
                .color(WHITE)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{percent}%"))
                    .size(34.0)
                    .color(SCAN_CRIMSON_LIGHT)
                    .strong(),
            );
        });
    });
    ui.add_space(10.0);
    paint_scan_progress_bar(ui, ratio);
    ui.add_space(12.0);
    Frame::new()
        .fill(SCAN_METRIC_BG)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(16.0, 4.0);
                ui.label(
                    RichText::new(format!(
                        "Проверено: {} из {}",
                        snapshot.processed_files, snapshot.total_files
                    ))
                    .size(13.5)
                    .color(TEXT)
                    .strong(),
                );
                ui.label(
                    RichText::new(format!("Найдено битых: {}", snapshot.found_files))
                        .size(13.5)
                        .color(Color32::from_rgb(255, 138, 144))
                        .strong(),
                );
                ui.label(
                    RichText::new(scan_speed_eta_text(snapshot))
                        .size(13.5)
                        .color(TEXT)
                        .strong(),
                );
            });
        });
    ui.add_space(10.0);
    let current_path = if snapshot.current_path.is_empty() {
        "—".to_string()
    } else {
        snapshot.current_path.clone()
    };
    Frame::new()
        .fill(Color32::from_rgb(11, 15, 22))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Текущий объект: {current_path}"))
                        .size(12.0)
                        .color(TEXT)
                        .monospace(),
                )
                .truncate(),
            )
            .on_hover_text(current_path);
        });
}

fn scan_speed_eta_text(snapshot: &BrokenScanTelemetrySnapshot) -> String {
    let elapsed = snapshot
        .scan_started_at
        .map_or(0.0, |started| started.elapsed().as_secs_f64());
    let processed = snapshot.processed_files;
    if elapsed < 1.0 || processed == 0 {
        return "Расчёт времени...".to_string();
    }
    let speed = processed as f64 / elapsed;
    let remaining = snapshot.total_files.saturating_sub(processed);
    let eta_seconds = if remaining == 0 {
        0
    } else {
        (remaining as f64 / speed)
            .ceil()
            .clamp(0.0, u64::MAX as f64) as u64
    };
    let speed_display = speed.round().max(1.0) as u64;
    format!(
        "Скорость: ~{speed_display} файл/с · Осталось: ~ {}",
        format_eta(eta_seconds)
    )
}

fn paint_scan_indeterminate_bar(ui: &mut Ui) {
    let width = ui.available_width().max(60.0);
    let (track, _) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
    let time = ui.input(|input| input.time);
    let phase = (time * 0.55).fract() as f32;
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::same(7), SCAN_TRACK);
    let segment_width = (track.width() * 0.32).max(80.0);
    let travel = track.width() + segment_width;
    let start = track.left() - segment_width + travel * phase;
    let visible_left = start.max(track.left());
    let visible_right = (start + segment_width).min(track.right());
    if visible_right > visible_left {
        let segment = Rect::from_min_max(
            pos2(visible_left, track.top() + 1.0),
            pos2(visible_right, track.bottom() - 1.0),
        );
        painter.rect_filled(segment, CornerRadius::same(6), SCAN_CRIMSON);
        if segment.width() > 6.0 {
            let highlight = Rect::from_min_max(
                pos2(segment.left() + 2.0, segment.top() + 2.0),
                pos2(segment.right() - 2.0, segment.top() + 4.0),
            );
            painter.rect_filled(highlight, CornerRadius::same(1), SCAN_CRIMSON_LIGHT);
        }
    }
    ui.ctx().request_repaint();
}

fn paint_scan_progress_bar(ui: &mut Ui, ratio: f32) {
    let width = ui.available_width().max(60.0);
    let (track, _) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::same(7), SCAN_TRACK);
    let ratio = ratio.clamp(0.0, 1.0);
    let fill_width = track.width() * ratio;
    if fill_width > 0.5 {
        let fill = Rect::from_min_size(track.min, vec2(fill_width, track.height()));
        painter.rect_filled(fill, CornerRadius::same(7), SCAN_CRIMSON);
        if fill.width() > 6.0 {
            let highlight = Rect::from_min_max(
                pos2(fill.left() + 2.0, fill.top() + 2.0),
                pos2(fill.right() - 2.0, fill.top() + 4.5),
            );
            painter.rect_filled(highlight, CornerRadius::same(1), SCAN_CRIMSON_LIGHT);
        }
    }
    ui.ctx().request_repaint();
}

fn show_scanning_results(
    ui: &mut Ui,
    state: &BrokenFilesState,
    snapshot: BrokenScanTelemetrySnapshot,
    table_h: f32,
    actions: &mut BrokenUiActions,
) {
    if snapshot.entries.is_empty() {
        Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(18, 16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height((table_h * 0.45).clamp(96.0, 220.0));
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("Список битых файлов пополняется в реальном времени.")
                                .size(13.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Как только проверка обнаружит повреждённый файл, он появится здесь — прямо под карточкой прогресса.",
                            )
                            .size(12.0)
                            .color(MUTED),
                        );
                    });
                });
            });
        return;
    }
    let found_files = snapshot.found_files;
    let mut live_entries = snapshot.entries;
    let search = state.search.trim().to_ascii_lowercase();
    let filter = state.filter;
    let visible: Vec<usize> = live_entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry_matches(entry, filter, &search))
        .map(|(index, _)| index)
        .collect();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("НАЙДЕНО В РЕАЛЬНОМ ВРЕМЕНИ: {found_files}"))
                        .size(12.0)
                        .color(SCAN_CRIMSON_LIGHT)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("Выбор файлов будет доступен после завершения проверки.")
                            .size(11.0)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            let cols = columns(ui.available_width());
            show_table_header(ui, cols);
            ui.add_space(3.0);
            if visible.is_empty() {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Ничего не найдено по текущему фильтру или поиску.")
                            .size(13.0)
                            .color(TEXT)
                            .strong(),
                    );
                });
                return;
            }
            let scroll_h = (ui.available_height() - 4.0).max(80.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_broken_scan_live_results_scroll")
                .auto_shrink([false, false])
                .max_height(scroll_h)
                .show_rows(ui, ROW_HEIGHT, visible.len(), |ui, row_range| {
                    restore_content_visuals(ui);
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    for row in row_range {
                        let index = visible[row];
                        let entry = &mut live_entries[index];
                        show_result_row(ui, entry, index, &cols, actions, false, false);
                    }
                });
        });
}

fn show_table_header(ui: &mut Ui, cols: [f32; 6]) {
    let gap = 8.0;
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 20.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            fixed_cell(ui, cols[0], |_ui| {});
            fixed_cell(ui, cols[1], |ui| {
                ui.label(RichText::new("ИМЯ ФАЙЛА").size(11.5).color(MUTED).strong());
            });
            fixed_cell(ui, cols[2], |ui| {
                ui.label(RichText::new("ПРИЧИНА").size(11.5).color(MUTED).strong());
            });
            fixed_cell(ui, cols[3], |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("РАЗМЕР").size(11.5).color(MUTED).strong());
                });
            });
            fixed_cell(ui, cols[4], |ui| {
                ui.label(
                    RichText::new("ПАПКА РАСПОЛОЖЕНИЯ")
                        .size(11.5)
                        .color(MUTED)
                        .strong(),
                );
            });
            fixed_cell(ui, cols[5], |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("ОТКРЫТЬ").size(11.5).color(MUTED).strong());
                });
            });
        },
    );
}

fn show_result_row(
    ui: &mut Ui,
    entry: &mut BrokenFileEntry,
    index: usize,
    cols: &[f32; 6],
    actions: &mut BrokenUiActions,
    interactive: bool,
    inspected: bool,
) {
    let width = ui.available_width();
    let row_rect = Rect::from_min_size(ui.cursor().min, vec2(width, ROW_HEIGHT));
    let row_response = ui.interact(
        row_rect,
        ui.id().with(("vd_broken_row", index)),
        Sense::click(),
    );
    if interactive && row_response.clicked() {
        actions.inspect = Some(index);
    }
    if interactive && row_response.double_clicked() {
        actions.open_file = Some(entry.path.clone());
    }
    let hovered = interactive && row_response.hovered();
    let fill = if inspected {
        Color32::from_rgb(46, 20, 27)
    } else if entry.selected {
        if hovered {
            Color32::from_rgb(52, 22, 29)
        } else {
            Color32::from_rgb(32, 16, 22)
        }
    } else if hovered {
        Color32::from_rgb(24, 26, 34)
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(row_rect, CornerRadius::same(2), fill);
    }
    if inspected {
        ui.painter().rect_stroke(
            row_rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, SCAN_CRIMSON_LIGHT),
            egui::StrokeKind::Inside,
        );
    }
    if entry.selected {
        ui.painter().rect_filled(
            Rect::from_min_size(row_rect.min, vec2(2.0, row_rect.height())),
            CornerRadius::ZERO,
            ACCENT_BRIGHT,
        );
    }
    let parent = entry.path.parent().map(Path::to_path_buf);
    if interactive {
        row_response.context_menu(|ui| {
            if ui.button("Открыть файл в программе по умолчанию").clicked()
            {
                // Кнопка контекстного меню использует тот же безопасный запуск.
                let path = entry.path.clone();
                let _ = open_file_with_default_app(&path);
                ui.close_menu();
            }
            if ui
                .button("Исключить всю эту папку из списка")
                .on_hover_text("Убрать из результатов все файлы из этой папки")
                .clicked()
            {
                actions.exclude_parent = parent.clone();
                ui.close_menu();
            }
            if ui.button("Показать в Проводнике").clicked() {
                actions.reveal = Some(entry.path.clone());
                ui.close_menu();
            }
        });
    }
    let row = ui.allocate_ui_with_layout(
        vec2(width, ROW_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let name = entry
                .path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.path.display().to_string());
            let full_path = entry.path.display().to_string();
            let parent_display = entry
                .path
                .parent()
                .map(|path| path.display().to_string())
                .unwrap_or_default();

            fixed_cell(ui, cols[0], |ui| {
                if interactive {
                    ui.checkbox(&mut entry.selected, "")
                        .on_hover_text("Отметить файл для выбранного действия");
                } else {
                    ui.add_enabled(false, egui::Checkbox::new(&mut entry.selected, ""))
                        .on_hover_text("Выбор файлов станет доступен после завершения проверки");
                }
            });
            fixed_cell(ui, cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
                    ui.add(
                        egui::Label::new(RichText::new(&name).size(12.8).color(TEXT)).truncate(),
                    )
                    .on_hover_text(full_path.clone());
                    super::system_gui::attribute_badges(ui, &entry.path);
                });
            });
            fixed_cell(ui, cols[2], |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    reason_badge(ui, entry, cols[2]);
                });
            });
            fixed_cell(ui, cols[3], |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format_size(entry.size))
                            .size(12.0)
                            .color(TEXT)
                            .monospace(),
                    );
                });
            });
            fixed_cell(ui, cols[4], |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&parent_display)
                            .size(11.5)
                            .color(MUTED)
                            .monospace(),
                    )
                    .truncate(),
                )
                .on_hover_text(parent_display.clone());
            });
            fixed_cell(ui, cols[5], |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if slate_button(ui, "Открыть", false, ROW_HEIGHT - 8.0)
                        .on_hover_text("Открыть файл в программе по умолчанию")
                        .clicked()
                    {
                        actions.open_file = Some(entry.path.clone());
                    }
                });
            });
        },
    );
    let _ = row;
}

fn show_empty_state(
    ui: &mut Ui,
    state: &BrokenFilesState,
    folder_showcase: &mut FolderShowcaseState,
    table_h: f32,
) {
    let has_scanned = state.scan_outcome.is_some();
    if !has_scanned {
        let custom_folders = custom_source_folders(&state.roots);
        if !custom_folders.is_empty() {
            ui.add_space(8.0);
            render_selected_folders_showcase(ui, &custom_folders, folder_showcase);
            return;
        }
    }
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(table_h.max(160.0));
            // Содержимое пустого состояния укладываем сверху вниз, чтобы
            // заголовки разделов шли над своими пунктами.
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(if has_scanned {
                        "Битые файлы не найдены."
                    } else {
                        "Проверка ещё не запускалась."
                    })
                    .size(14.0)
                    .color(TEXT)
                    .strong(),
                );
                ui.add_space(5.0);
                ui.label(
                    RichText::new(if has_scanned {
                        "Попробуйте отметить другие типы файлов, выбрать другой диск или папку и запустить поиск снова."
                    } else {
                        "Выберите источники и типы файлов слева, затем нажмите «🔍 НАЙТИ БИТЫЕ ФАЙЛЫ»."
                    })
                    .size(12.0)
                    .color(MUTED),
                );
            });
            if !has_scanned {
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(
                    RichText::new("ЧТО ПРОВЕРЯЕТСЯ")
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                ui.add_space(4.0);
                for line in [
                    "• Изображения: JPEG, PNG, WebP, BMP, GIF — сигнатура, декодирование и целостность конца JPEG.",
                    "• Аудио: MP3, FLAC, OGG, WAV, M4A — читаемость контейнера и ненулевая длительность.",
                    "• Видео: MP4, MOV, MKV, AVI — корректность заголовков и сигнатур контейнера.",
                    "• Документы и архивы: PDF, ZIP, DOCX, XLSX — маркеры заголовка и наличие корректного конца.",
                    "• Пустые файлы (0 Б) и файлы, полностью заполненные нулями после сбоя записи.",
                ] {
                    ui.label(RichText::new(line).size(12.0).color(TEXT));
                }
                ui.add_space(12.0);
                ui.label(
                    RichText::new("ГАРАНТИИ БЕЗОПАСНОСТИ")
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                ui.add_space(4.0);
                for line in [
                    "• До нажатия кнопки действия файлы не изменяются и не удаляются.",
                    "• Перед каждым переносом повторно проверяются обычный файл (не симлинк) и его исходный размер.",
                    "• Переносы в карантин записываются в общий Undo-журнал; откат доступен одной кнопкой.",
                    "• Файлы в системных и служебных папках (Windows, Program Files, AppData, Steam, Games, node_modules, .git, cache, temp) и пустые 0 Б помечаются оранжевым и не выбираются по умолчанию.",
                    "• Уже существующие файлы карантина никогда не перезаписываются: имя получает суффикс.",
                ] {
                    ui.label(RichText::new(line).size(12.0).color(MUTED));
                }
            }
            });
        });
}

fn show_bottom_action_bar(ui: &mut Ui, state: &BrokenFilesState, actions: &mut BrokenUiActions) {
    let selected_count = state.entries.iter().filter(|entry| entry.selected).count();
    let selected_bytes = state
        .entries
        .iter()
        .filter(|entry| entry.selected)
        .map(|entry| entry.size)
        .fold(0_u64, u64::saturating_add);
    // Та же геометрия нижней полосы, что у «УБОРКИ ХВОСТОВ»: тонкая линия,
    // приглушённая сводка слева и кнопки действий справа.
    ui.add_space(2.0);
    draw_hrule(ui);
    ui.add_space(6.0);
    ui.horizontal(|ui| {
            ui.set_width(ui.available_width());
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    ui.label(
                        RichText::new(format!(
                            "ВЫБРАНО: {selected_count}  ·  ОБЪЁМ: {}",
                            format_size(selected_bytes)
                        ))
                        .size(12.0)
                        .color(TEXT)
                        .strong(),
                    );
                    ui.label(
                        RichText::new(match state.action_choice {
                            Some(BrokenActionMode::QuarantineFlatFolder) => {
                                "Карантин: одна общая папка · журнал отката"
                            }
                            _ => "Карантин: с сохранением папок · журнал отката",
                        })
                        .size(11.5)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let busy = state.is_busy();
                    let move_enabled = selected_count > 0 && !busy;
                    // Undo показываем только когда в журнале есть что отменять.
                    if state.undo_available {
                        let undo = egui::Button::new(
                            RichText::new("ОТМЕНИТЬ (UNDO)")
                                .size(12.0)
                                .color(if busy { MUTED } else { TEXT })
                                .strong(),
                        )
                        .fill(CARD_ALT)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(CornerRadius::same(3));
                        if ui
                            .add_enabled(!busy, undo)
                            .on_hover_text(
                                "Вернуть файлы из карантина на исходные места (общий Undo-журнал)",
                            )
                            .clicked()
                        {
                            actions.start_undo = true;
                        }
                    }
                    // Явные кнопки действий: доступны только после того, как
                    // пользователь отметил файлы, и никогда не запускаются сами.
                    let recycle = egui::Button::new(
                        RichText::new(format!("УДАЛИТЬ В КОРЗИНУ ({selected_count})"))
                            .size(12.5)
                            .color(if move_enabled { WHITE } else { MUTED })
                            .strong(),
                    )
                    .fill(if move_enabled {
                        Color32::from_rgb(92, 24, 30)
                    } else {
                        CARD_ALT
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if move_enabled { ACCENT_BRIGHT } else { BORDER },
                    ))
                    .corner_radius(CornerRadius::same(3));
                    if ui
                        .add_enabled(move_enabled, recycle)
                        .on_hover_text(
                            "Безопасное перемещение отмеченных файлов в Корзину Windows (не безвозвратно)",
                        )
                        .clicked()
                    {
                        actions.start_recycle_bin = true;
                    }
                    let primary = egui::Button::new(
                        RichText::new(format!("ОТПРАВИТЬ В КАРАНТИН ({selected_count})"))
                            .size(12.5)
                            .color(if move_enabled { WHITE } else { MUTED })
                            .strong(),
                    )
                    .fill(if move_enabled {
                        Color32::from_rgb(168, 18, 28)
                    } else {
                        CARD_ALT
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if move_enabled { ACCENT_BRIGHT } else { BORDER },
                    ))
                    .corner_radius(CornerRadius::same(3));
                    if ui
                        .add_enabled(move_enabled, primary)
                        .on_hover_text(
                            "Перенести отмеченные файлы в карантин и открыть его папку в Проводнике; после переноса доступен откат",
                        )
                        .clicked()
                    {
                        actions.start_move = true;
                    }
                });
            });
}
