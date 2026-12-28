//! Вкладка «БИТЫЕ ФАЙЛЫ»: поиск повреждённых файлов, перенос выбранных
//! в карантин `_VOID_BROKEN_FILES` (с сохранением папок или одной папкой),
//! отправка в корзину Windows и откат переноса из общего Undo-журнала.

use super::*;
use crate::broken_files::{
    self, BrokenActionMode, BrokenCategory, BrokenFileEntry, BrokenScanOptions, BrokenScanOutcome,
    BrokenScanProgress, QuarantineOutcome, QuarantineUndoOutcome,
};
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

pub(super) struct BrokenProgress {
    checked: AtomicUsize,
    total: AtomicUsize,
    started: Instant,
}

impl Default for BrokenProgress {
    fn default() -> Self {
        Self {
            checked: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            started: Instant::now(),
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BrokenFilter {
    #[default]
    All,
    Images,
    Videos,
    Audio,
    Documents,
    Empty,
}

impl BrokenFilter {
    const CHIPS: [Self; 6] = [
        Self::All,
        Self::Images,
        Self::Videos,
        Self::Audio,
        Self::Documents,
        Self::Empty,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "Все",
            Self::Images => "Изображения",
            Self::Videos => "Видео",
            Self::Audio => "Аудио",
            Self::Documents => "Документы",
            Self::Empty => "Пустые (0 Б)",
        }
    }

    fn matches(self, entry: &BrokenFileEntry) -> bool {
        match self {
            Self::All => true,
            Self::Images => entry.category == BrokenCategory::Image,
            Self::Videos => entry.category == BrokenCategory::Video,
            Self::Audio => entry.category == BrokenCategory::Audio,
            Self::Documents => entry.category == BrokenCategory::DocumentArchive,
            Self::Empty => matches!(
                entry.category,
                BrokenCategory::Empty | BrokenCategory::NullFilled
            ),
        }
    }
}

pub(super) struct BrokenFilesState {
    pub(super) options: BrokenScanOptions,
    pub(super) action_mode: BrokenActionMode,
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
    filter: BrokenFilter,
    search: String,
}

impl BrokenFilesState {
    pub(super) fn new(drives: &[PathBuf]) -> Self {
        Self {
            options: BrokenScanOptions::default(),
            action_mode: BrokenActionMode::default(),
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
            filter: BrokenFilter::All,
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
}

#[derive(Default)]
struct BrokenUiActions {
    start_scan: bool,
    cancel: bool,
    start_move: bool,
    start_undo: bool,
    exclude_parent: Option<PathBuf>,
    reveal: Option<PathBuf>,
    inspect: Option<usize>,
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
    if app.broken_files.action_mode.is_quarantine() {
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
    if !app.broken_files.options.any_enabled() {
        app.broken_files.status = Some((
            "Отметьте хотя бы один тип файлов для проверки.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let roots = app.broken_files.roots.clone();
    if roots.is_empty() {
        app.broken_files.status = Some(("Выберите хотя бы один диск или папку.".to_string(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let options = app.broken_files.options.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(BrokenProgress::default());
    app.broken_files.scanning = true;
    app.broken_files.cancel = Some(cancel.clone());
    app.broken_files.progress = Some(progress.clone());
    app.broken_files.entries.clear();
    app.broken_files.scan_outcome = None;
    app.broken_files.filter = BrokenFilter::All;
    app.broken_files.status = None;
    let tx = app.tx.clone();
    let bg_ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let callback_ctx = bg_ctx.clone();
        let callback_progress = progress;
        let outcome =
            broken_files::scan_broken_files(&roots, &options, &cancel, &move |checked, total| {
                callback_progress.checked.store(checked, Ordering::Relaxed);
                callback_progress.total.store(total, Ordering::Relaxed);
                if checked == total || checked.is_multiple_of(32) {
                    callback_ctx.request_repaint();
                }
            });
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
        app.broken_files.status = Some((
            "Поиск битых файлов отменён. Файлы не изменялись.".to_string(),
            false,
        ));
        ctx.request_repaint();
        return;
    }
    let found = outcome.entries.len();
    let app_data = outcome
        .entries
        .iter()
        .filter(|entry| entry.is_app_data)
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
    if app_data > 0 {
        message.push_str(&format!(
            " Из них ресурсов ПО/игр: {app_data} — они не отмечены по умолчанию."
        ));
    }
    if outcome.errors > 0 {
        message.push_str(&format!(" Недоступных папок/ошибок: {}.", outcome.errors));
    }
    app.broken_files.entries = outcome.entries.clone();
    app.broken_files.scan_outcome = Some(outcome);
    app.broken_files.filter = BrokenFilter::All;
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
    let mode = app.broken_files.action_mode;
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
    app.broken_files
        .entries
        .retain(|entry| !removed.contains(&entry.path));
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
                "Отправлено в Корзину Windows файлов: {}. Откат журналом для корзины недоступен.",
                outcome.moved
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
    let animated = app.config.animations != AnimationMode::Off;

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
        let details = state
            .inspected
            .and_then(|index| state.entries.get(index))
            .map(|entry| {
                let title = entry
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| entry.path.display().to_string());
                let mut rows = vec![
                    ("ПОЛНЫЙ ПУТЬ".to_string(), entry.path.display().to_string()),
                    ("РАЗМЕР".to_string(), format_size(entry.size)),
                    ("КАТЕГОРИЯ".to_string(), entry.category.label().to_string()),
                    ("ПРИЧИНА".to_string(), entry.reason.clone()),
                ];
                if entry.is_app_data {
                    rows.push((
                        "РЕСУРС ПО/ИГРЫ".to_string(),
                        "Файл помечен оранжевым и по умолчанию не выбирается — проверьте перед удалением."
                            .to_string(),
                    ));
                }
                InspectorDetails {
                    title,
                    subtitle: format!(
                        "{}  •  {}",
                        format_size(entry.size),
                        entry.category.label()
                    ),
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
            ("ДЕЙСТВИЕ", state.action_mode.label().to_string(), false),
            ("НАЙДЕНО ФАЙЛОВ", state.entries.len().to_string(), false),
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
                    if let Some(details) = &details {
                        draw_inspector_details(ui, details);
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
            // Подвкладки — в общей верхней полосе центральной области, как в
            // «УБОРКЕ ХВОСТОВ»: одинаковая высота, отступы и кнопка «ДИАГРАММЫ».
            render_center_subtab_bar(app, ui, ctx);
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
            show_main(ui, &mut app.broken_files, &mut actions);
            if app.broken_files.is_busy() {
                ctx.request_repaint_after(Duration::from_millis(100));
            } else if animated {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        });

    if let Some(index) = actions.inspect {
        app.broken_files.inspected = Some(index);
    }
    if actions.start_scan {
        start_scan(app, ctx);
    }
    if actions.cancel {
        cancel_current(app, ctx);
    }
    if actions.start_move {
        start_move(app, ctx);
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
}

fn sidebar_heading(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).size(11.5).color(MUTED).strong());
    ui.add_space(5.0);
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

    sidebar_heading(ui, "ТИПЫ ФАЙЛОВ");
    ui.add_enabled_ui(!busy, |ui| {
        ui.checkbox(
            &mut state.options.images,
            RichText::new("Изображения").size(12.8).color(TEXT),
        );
        ui.checkbox(
            &mut state.options.videos,
            RichText::new("Видео").size(12.8).color(TEXT),
        );
        ui.checkbox(
            &mut state.options.audio,
            RichText::new("Аудио").size(12.8).color(TEXT),
        );
        ui.checkbox(
            &mut state.options.documents,
            RichText::new("Документы/Архивы").size(12.8).color(TEXT),
        );
        ui.checkbox(
            &mut state.options.empty,
            RichText::new("Пустые (0 Б)").size(12.8).color(TEXT),
        );
    });
    ui.add_space(12.0);

    sidebar_heading(ui, "ДЕЙСТВИЕ ПОСЛЕ НАХОЖДЕНИЯ");
    ui.add_enabled_ui(!busy, |ui| {
        for mode in [
            BrokenActionMode::QuarantineKeepStructure,
            BrokenActionMode::QuarantineFlatFolder,
            BrokenActionMode::MoveToRecycleBin,
        ] {
            ui.radio_value(
                &mut state.action_mode,
                mode,
                RichText::new(mode.label()).size(12.0).color(TEXT),
            );
        }
        ui.add_space(6.0);
        ui.label(
            RichText::new("Имя папки карантина")
                .size(11.5)
                .color(MUTED)
                .strong(),
        );
        ui.add_enabled(
            state.action_mode.is_quarantine(),
            egui::TextEdit::singleline(&mut state.options.quarantine_folder)
                .desired_width(ui.available_width())
                .font(egui::TextStyle::Monospace)
                .text_color(TEXT),
        );
        ui.add_space(4.0);
        let note = match state.action_mode {
            BrokenActionMode::QuarantineKeepStructure => {
                "Папка создаётся в корне каждого диска; вложенная структура сохраняется. Все переносы попадают в Undo-журнал."
            }
            BrokenActionMode::QuarantineFlatFolder => {
                "Все файлы переносятся в одну общую папку в корне диска. Совпадения имён автоматически получают суффикс _1, _2, … и записываются в Undo-журнал."
            }
            BrokenActionMode::MoveToRecycleBin => {
                "Файлы отправляются в Корзину Windows через безопасный помощник проекта. Откат кнопкой журнала для корзины недоступен."
            }
        };
        ui.label(RichText::new(note).size(11.5).color(MUTED));
    });
}

fn show_main(ui: &mut Ui, state: &mut BrokenFilesState, actions: &mut BrokenUiActions) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    show_toolbar(ui, state);
    ui.add_space(6.0);
    if !state.entries.is_empty() {
        show_filter_bar(ui, state);
        ui.add_space(6.0);
    }
    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::Min), |ui| {
        ui.set_width(remaining.x);
        show_bottom_action_bar(ui, state, actions);
        ui.add_space(8.0);
        let table_h = ui.available_height().max(140.0);
        show_results_area(ui, state, table_h, actions);
    });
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
                            state.entries.len(),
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
                    ui.add(
                        egui::ProgressBar::new(progress.progress_ratio.clamp(0.0, 1.0))
                            .desired_width(260.0)
                            .fill(ACCENT_BRIGHT)
                        .text(RichText::new(progress_text(progress)).size(12.0).color(WHITE)),
                    );
                });
            });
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
                if small_chip_button(ui, "Выбрать все", false).clicked() {
                    for entry in state.entries.iter_mut() {
                        if entry_matches(entry, filter, &search) {
                            entry.selected = true;
                        }
                    }
                }
                if small_chip_button(ui, "Снять все", false).clicked() {
                    for entry in state.entries.iter_mut() {
                        if entry_matches(entry, filter, &search) {
                            entry.selected = false;
                        }
                    }
                }
                if small_chip_button(ui, "Снять выбор с ресурсов ПО/игр", false).clicked()
                {
                    for entry in state.entries.iter_mut() {
                        if entry.is_app_data {
                            entry.selected = false;
                        }
                    }
                }
                ui.label(
                    RichText::new(
                        "Ресурсы ПО/игр по умолчанию не отмечены — проверяйте перед переносом.",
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
    let quick = 28.0;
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
    let reason_width = if entry.is_app_data {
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
    if entry.is_app_data {
        Frame::new()
            .fill(APP_BADGE_BG)
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(122, 84, 40)))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Ресурс ПО/игры")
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
    table_h: f32,
    actions: &mut BrokenUiActions,
) {
    if state.entries.is_empty() {
        show_empty_state(ui, state, table_h);
        return;
    }
    let search = state.search.trim().to_ascii_lowercase();
    let filter = state.filter;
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
            ui.set_min_height(table_h.max(140.0));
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
            let scroll_h = (table_h - 42.0).max(70.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_broken_results_scroll")
                .auto_shrink([false, false])
                .max_height(scroll_h)
                .show_rows(ui, ROW_HEIGHT, visible.len(), |ui, row_range| {
                    restore_content_visuals(ui);
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    for row in row_range {
                        let index = visible[row];
                        let entry = &mut state.entries[index];
                        show_result_row(ui, entry, index, &cols, actions);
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
                    ui.label(RichText::new("ОТКР.").size(11.5).color(MUTED).strong());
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
) {
    let width = ui.available_width();
    let row_rect = Rect::from_min_size(ui.cursor().min, vec2(width, ROW_HEIGHT));
    let row_response = ui.interact(
        row_rect,
        ui.id().with(("vd_broken_row", index)),
        Sense::click(),
    );
    if row_response.clicked() {
        actions.inspect = Some(index);
    }
    let parent = entry.path.parent().map(Path::to_path_buf);
    row_response.context_menu(|ui| {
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
    let row = ui.allocate_ui_with_layout(
        vec2(width, ROW_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if row_response.hovered() {
                ui.painter().rect_filled(
                    ui.max_rect().expand2(vec2(0.0, 0.5)),
                    CornerRadius::same(2),
                    Color32::from_rgb(20, 20, 25),
                );
            }
            let gap = 8.0;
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
                ui.checkbox(&mut entry.selected, "")
                    .on_hover_text("Отметить файл для выбранного действия");
            });
            fixed_cell(ui, cols[1], |ui| {
                ui.add(egui::Label::new(RichText::new(&name).size(12.8).color(TEXT)).truncate())
                    .on_hover_text(full_path.clone());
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
                    if ui
                        .add(
                            egui::Button::new(RichText::new("📂").size(13.5).color(TEXT))
                                .fill(CARD_ALT)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(CornerRadius::same(2))
                                .min_size(vec2(24.0, ROW_HEIGHT - 8.0)),
                        )
                        .on_hover_text("Показать в Проводнике (explorer /select)")
                        .clicked()
                    {
                        actions.reveal = Some(entry.path.clone());
                    }
                });
            });
            let _ = gap;
        },
    );
    let _ = row;
}

fn show_empty_state(ui: &mut Ui, state: &BrokenFilesState, table_h: f32) {
    let has_scanned = state.scan_outcome.is_some();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(table_h.max(160.0));
            // Родительская область списка использует Layout::bottom_up, поэтому
            // содержимое пустого состояния принудительно укладываем сверху вниз:
            // заголовки разделов должны идти над своими пунктами.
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
                    "• Файлы в папках ПО и игр (Steam, SteamLibrary, Epic Games, ProgramData, AppData, node_modules) помечаются оранжевым и не выбираются по умолчанию.",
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
                        RichText::new(match state.action_mode {
                            BrokenActionMode::QuarantineKeepStructure => {
                                "Карантин с сохранением папок · журнал отката"
                            }
                            BrokenActionMode::QuarantineFlatFolder => {
                                "Одна общая папка · журнал отката"
                            }
                            BrokenActionMode::MoveToRecycleBin => {
                                "Корзина Windows · без журнала отката"
                            }
                        })
                        .size(11.5)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let busy = state.is_busy();
                    let move_enabled = selected_count > 0 && !busy;
                    let label = match state.action_mode {
                        BrokenActionMode::QuarantineKeepStructure => {
                            format!("📁 ПЕРЕНЕСТИ В КАРАНТИН ({selected_count})")
                        }
                        BrokenActionMode::QuarantineFlatFolder => {
                            format!("📁 ПЕРЕНЕСТИ В ОБЩУЮ ПАПКУ ({selected_count})")
                        }
                        BrokenActionMode::MoveToRecycleBin => {
                            format!("🗑 В КОРЗИНУ WINDOWS ({selected_count})")
                        }
                    };
                    let primary = egui::Button::new(
                        RichText::new(label)
                            .size(12.8)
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
                        .on_hover_text(match state.action_mode {
                            BrokenActionMode::QuarantineKeepStructure => {
                                "Перенести отмеченные файлы в карантин с сохранением структуры папок и записью в Undo-журнал"
                            }
                            BrokenActionMode::QuarantineFlatFolder => {
                                "Перенести отмеченные файлы в одну общую папку карантина; совпадения имён получат суффикс _1, _2, …"
                            }
                            BrokenActionMode::MoveToRecycleBin => {
                                "Отправить отмеченные файлы в Корзину Windows через безопасный помощник"
                            }
                        })
                        .clicked()
                    {
                        actions.start_move = true;
                    }
                    let undo_enabled = state.undo_available && !busy;
                    let undo = egui::Button::new(
                        RichText::new("↩ Отменить последний перенос")
                            .size(12.0)
                            .color(if undo_enabled { TEXT } else { MUTED }),
                    )
                    .fill(CARD_ALT)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(3));
                    if ui
                        .add_enabled(undo_enabled, undo)
                        .on_hover_text(
                            "Вернуть файлы из карантина на исходные места (общий Undo-журнал)",
                        )
                        .clicked()
                    {
                        actions.start_undo = true;
                    }
                });
            });
}
