//! Поиск битых / повреждённых файлов и безопасный перенос в карантин
//! `_VOID_BROKEN_FILES` с записью в общий Undo-журнал проекта.
//!
//! Проверка изображений и аудио выполняется существующими крейтами `image`
//! и `lofty`; видео, PDF и ZIP-контейнеры проверяются по сигнатурам без
//! чтения файла целиком. Обход и проверка отменяются через `AtomicBool`,
//! прогресс сообщается callback-функцией.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::Local;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::smart_organizer::{
    MoveRecord, SortTransaction, load_undo_journal, record_undo_transaction_at, save_undo_journal,
    undo_moves, undo_transaction,
};

/// Имя папки карантина по умолчанию (создаётся в корне каждого диска).
pub const DEFAULT_QUARANTINE_FOLDER: &str = "_VOID_BROKEN_FILES";
/// Метка транзакции карантина в общем Undo-журнале.
pub const QUARANTINE_TRANSACTION_LABEL: &str = "Битые файлы: перенос в карантин";

const APP_DATA_MARKERS: &[&str] = &[
    "Steam",
    "SteamLibrary",
    "Epic Games",
    "ProgramData",
    "AppData",
    "node_modules",
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "Games",
    ".git",
    "cache",
    "temp",
];

const ZERO_PROBE_BYTES: usize = 4 * 1024;
const PDF_TAIL_BYTES: u64 = 1024;
const ZIP_TAIL_BYTES: u64 = 65 * 1024;
const IMAGE_CORRUPTED_REASON: &str = "Повреждённая структура изображения";
const AUDIO_CORRUPTED_REASON: &str = "Повреждённый аудиофайл";
const PDF_CORRUPTED_REASON: &str = "Обрезан или повреждён PDF";
const ZIP_CORRUPTED_REASON: &str = "Повреждён архив/документ";
const MP4_CORRUPTED_REASON: &str = "Повреждён заголовок MP4/MOV";
const MKV_CORRUPTED_REASON: &str = "Повреждён заголовок MKV";
const AVI_CORRUPTED_REASON: &str = "Повреждён заголовок AVI";
const EMPTY_REASON: &str = "Пустой файл (0 Б)";
const NULL_FILLED_REASON: &str = "Забит нулями (сбой записи)";

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "gif"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "mov"];
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "ogg", "wav", "m4a"];
const DOCUMENT_EXTENSIONS: &[&str] = &["pdf", "zip", "docx", "xlsx"];

/// Системные каталоги и служебные папки, в которые сканер не заходит.
const EXCLUDED_DIRECTORIES: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "$recycle.bin",
    "system volume information",
    ".video_dupes_cache",
    "_void_broken_files",
    "$winreagent",
    "recovery",
    "perflogs",
    "msocache",
    "config.msi",
    "$windows.~bt",
    "$windows.~ws",
    "windows.old",
];

/// Категория повреждения — используется для группировки и бейджа в UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrokenCategory {
    Empty,
    NullFilled,
    Image,
    Audio,
    Video,
    DocumentArchive,
}

impl BrokenCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "Пустой файл",
            Self::NullFilled => "Забит нулями",
            Self::Image => "Изображение",
            Self::Audio => "Аудио",
            Self::Video => "Видео",
            Self::DocumentArchive => "Документ/архив",
        }
    }
}

/// Что делать с выбранными файлами после проверки.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokenActionMode {
    /// В карантин с сохранением относительной структуры папок (по умолчанию).
    #[default]
    QuarantineKeepStructure,
    /// В карантин одной общей папкой, без вложенных каталогов.
    QuarantineFlatFolder,
    /// В корзину Windows через существующий безопасный помощник.
    MoveToRecycleBin,
}

impl BrokenActionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::QuarantineKeepStructure => "В карантин (с сохранением папок)",
            Self::QuarantineFlatFolder => "В одну общую папку (без подпапок)",
            Self::MoveToRecycleBin => "Удалить в Корзину Windows",
        }
    }

    pub fn is_quarantine(self) -> bool {
        !matches!(self, Self::MoveToRecycleBin)
    }
}

/// Снимок прогресса сканирования для UI: доля готовности и оценка ETA.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrokenScanProgress {
    pub scanned_files: usize,
    pub total_candidates: usize,
    /// `0.0..=1.0`.
    pub progress_ratio: f32,
    pub eta_seconds: Option<u64>,
}

impl BrokenScanProgress {
    pub fn from_counters(scanned_files: usize, total_candidates: usize, elapsed: Duration) -> Self {
        let progress_ratio = if total_candidates == 0 {
            0.0
        } else {
            (scanned_files.min(total_candidates) as f64 / total_candidates as f64) as f32
        };
        let eta_seconds = if total_candidates == 0 || scanned_files == 0 {
            None
        } else if scanned_files >= total_candidates {
            Some(0)
        } else {
            let remaining = (total_candidates - scanned_files) as f64;
            let eta = elapsed.as_secs_f64() / scanned_files as f64 * remaining;
            Some(eta.ceil().clamp(0.0, u64::MAX as f64) as u64)
        };
        Self {
            scanned_files,
            total_candidates,
            progress_ratio,
            eta_seconds,
        }
    }

    pub fn percent(self) -> f32 {
        self.progress_ratio * 100.0
    }
}

/// Живая телеметрия сканирования, общая для фонового потока и GUI.
///
/// Фаза 1 — быстрый подсчёт кандидатов (`is_counting == true`), фаза 2 —
/// проверка целостности. Счётчики атомарные, путь и время старта защищены
/// короткими блокировками.
#[derive(Debug, Default)]
pub struct BrokenScanTelemetry {
    is_counting: AtomicBool,
    total_files: AtomicUsize,
    counted_files: AtomicUsize,
    processed_files: AtomicUsize,
    found_files: AtomicUsize,
    current_path: Mutex<String>,
    scan_started_at: Mutex<Option<Instant>>,
    entries: Mutex<Vec<BrokenFileEntry>>,
}

/// Снимок живой телеметрии для отрисовки в GUI.
#[derive(Debug, Clone, Default)]
pub struct BrokenScanTelemetrySnapshot {
    pub is_counting: bool,
    pub total_files: usize,
    pub counted_files: usize,
    pub processed_files: usize,
    pub found_files: usize,
    pub current_path: String,
    pub scan_started_at: Option<Instant>,
    /// Уже найденные битые файлы в порядке обнаружения (для живого списка).
    pub entries: Vec<BrokenFileEntry>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl BrokenScanTelemetry {
    /// Сбрасывает телеметрию и включает фазу быстрого подсчёта кандидатов.
    pub fn start_counting(&self) {
        self.total_files.store(0, Ordering::Relaxed);
        self.counted_files.store(0, Ordering::Relaxed);
        self.processed_files.store(0, Ordering::Relaxed);
        self.found_files.store(0, Ordering::Relaxed);
        lock_unpoisoned(&self.current_path).clear();
        *lock_unpoisoned(&self.scan_started_at) = None;
        lock_unpoisoned(&self.entries).clear();
        self.is_counting.store(true, Ordering::SeqCst);
    }

    /// Включает фазу проверки целостности и фиксирует момент её старта.
    fn begin_verification(&self, total_files: usize) {
        self.total_files.store(total_files, Ordering::Relaxed);
        self.processed_files.store(0, Ordering::Relaxed);
        self.found_files.store(0, Ordering::Relaxed);
        lock_unpoisoned(&self.current_path).clear();
        *lock_unpoisoned(&self.scan_started_at) = Some(Instant::now());
        lock_unpoisoned(&self.entries).clear();
        self.is_counting.store(false, Ordering::SeqCst);
    }

    fn record_candidate(&self) {
        self.counted_files.fetch_add(1, Ordering::Relaxed);
    }

    fn set_current_path(&self, path: &Path) {
        let mut current = lock_unpoisoned(&self.current_path);
        current.clear();
        current.push_str(&path.to_string_lossy());
    }

    fn record_processed(&self) -> usize {
        self.processed_files.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn record_found(&self, entry: &BrokenFileEntry) {
        self.found_files.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.entries).push(entry.clone());
    }

    /// Количество файлов, уже проверенных в фазе 2.
    pub fn processed_files(&self) -> usize {
        self.processed_files.load(Ordering::Relaxed)
    }

    /// Количество уже обнаруженных битых файлов.
    pub fn found_files(&self) -> usize {
        self.found_files.load(Ordering::Relaxed)
    }

    /// Итоговый снимок для GUI: счётчики, путь, время старта и живые находки.
    pub fn snapshot(&self) -> BrokenScanTelemetrySnapshot {
        BrokenScanTelemetrySnapshot {
            is_counting: self.is_counting.load(Ordering::SeqCst),
            total_files: self.total_files.load(Ordering::Relaxed),
            counted_files: self.counted_files.load(Ordering::Relaxed),
            processed_files: self.processed_files.load(Ordering::Relaxed),
            found_files: self.found_files.load(Ordering::Relaxed),
            current_path: lock_unpoisoned(&self.current_path).clone(),
            scan_started_at: *lock_unpoisoned(&self.scan_started_at),
            entries: lock_unpoisoned(&self.entries).clone(),
        }
    }
}

/// Типичные каталоги программ, игр и ресурсов ПО: такие файлы исключаются
/// из выбора по умолчанию, чтобы случайно не унести текстуры и ассеты.
pub fn is_app_data_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name.to_str().is_some_and(|name| {
            APP_DATA_MARKERS
                .iter()
                .any(|marker| name.eq_ignore_ascii_case(marker))
        }),
        _ => false,
    })
}

/// Найденный битый файл. `selected` управляется чекбоксом в таблице UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenFileEntry {
    pub path: PathBuf,
    pub size: u64,
    pub category: BrokenCategory,
    pub reason: String,
    pub selected: bool,
    /// Файл лежит в типичной папке ПО/игры; по умолчанию не выбран.
    #[serde(default)]
    pub is_app_data: bool,
    /// Файл относится к системе, установленному ПО, игре или служебному
    /// кэшу. Вместе с файлами нулевого размера не отмечается по умолчанию.
    #[serde(default)]
    pub is_system_or_app: bool,
}

impl BrokenFileEntry {
    /// Технический файл: ресурс ПО/игры, системный/служебный путь либо
    /// пустой файл-заглушка. Такие файлы требуют ручной проверки.
    pub fn is_technical(&self) -> bool {
        self.is_system_or_app || self.is_app_data || self.size == 0
    }

    /// Нулевое содержимое: пустой файл или файл, забитый нулями.
    pub fn is_zero_content(&self) -> bool {
        self.size == 0
            || matches!(
                self.category,
                BrokenCategory::Empty | BrokenCategory::NullFilled
            )
    }

    /// Личный файл пользователя (не системный/ПО и не пустой).
    pub fn is_user_file(&self) -> bool {
        !self.is_system_or_app && !self.is_app_data && self.size > 0
    }
}

/// Набор проверяемых типов файлов и имя папки карантина.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenScanOptions {
    pub images: bool,
    pub videos: bool,
    pub audio: bool,
    pub documents: bool,
    pub empty: bool,
    pub quarantine_folder: String,
}

impl Default for BrokenScanOptions {
    fn default() -> Self {
        Self {
            images: true,
            videos: true,
            audio: true,
            documents: true,
            empty: true,
            quarantine_folder: DEFAULT_QUARANTINE_FOLDER.to_string(),
        }
    }
}

impl BrokenScanOptions {
    pub fn any_enabled(&self) -> bool {
        self.images || self.videos || self.audio || self.documents || self.empty
    }

    fn accepts_extension(&self, extension: &str) -> bool {
        (self.images && IMAGE_EXTENSIONS.contains(&extension))
            || (self.videos && VIDEO_EXTENSIONS.contains(&extension))
            || (self.audio && AUDIO_EXTENSIONS.contains(&extension))
            || (self.documents && DOCUMENT_EXTENSIONS.contains(&extension))
    }

    fn candidate(&self, extension: Option<&str>) -> bool {
        self.empty || extension.is_some_and(|ext| self.accepts_extension(ext))
    }
}

/// Итог сканирования выбранных корней.
#[derive(Debug, Clone, Default)]
pub struct BrokenScanOutcome {
    pub entries: Vec<BrokenFileEntry>,
    /// Сколько файлов было отобрано для проверки после обхода.
    pub total_candidates: usize,
    /// Сколько файлов-кандидатов реально проверено.
    pub scanned_files: usize,
    pub scanned_dirs: usize,
    /// Недоступные каталоги / ошибки обхода.
    pub errors: usize,
    pub cancelled: bool,
    pub elapsed_ms: u128,
}

/// Итог переноса выбранных файлов в карантин.
#[derive(Debug, Clone, Default)]
pub struct QuarantineOutcome {
    pub mode: BrokenActionMode,
    pub transaction: SortTransaction,
    pub moved: usize,
    /// Исходные пути, которые были перенесены или отправлены в корзину.
    pub removed_paths: Vec<PathBuf>,
    pub errors: Vec<String>,
    pub cancelled: bool,
    pub undo_saved: bool,
}

/// Итог отката последнего переноса битых файлов из общего журнала.
#[derive(Debug, Clone, Default)]
pub struct QuarantineUndoOutcome {
    pub had_quarantine_transaction: bool,
    pub restored: usize,
    pub errors: Vec<String>,
    pub remaining_transactions: usize,
}

/// Путь к общему Undo-журналу (тот же, что используют сортировщики).
pub fn quarantine_journal_path() -> PathBuf {
    crate::smart_organizer::undo_journal_path()
}

/// Проверяет и нормализует имя папки карантина: только один компонент пути.
pub fn validate_quarantine_folder(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Укажите имя папки карантина.".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Недопустимое имя папки карантина.".to_string());
    }
    if trimmed.chars().count() > 120 {
        return Err("Имя папки карантина слишком длинное.".to_string());
    }
    if trimmed.chars().any(|ch| {
        ch.is_control() || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
    }) {
        return Err(
            "Имя папки карантина не должно содержать \\ / : * ? \" < > | и управляющие символы."
                .to_string(),
        );
    }
    if trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return Err("Имя папки карантина не должно заканчиваться точкой или пробелом.".to_string());
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_uppercase();
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if reserved.contains(&stem.as_str()) {
        return Err("Это имя зарезервировано Windows — выберите другое.".to_string());
    }
    Ok(trimmed.to_string())
}

fn excluded_directory_name(name: &str, quarantine_folder: &str) -> bool {
    EXCLUDED_DIRECTORIES
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
        || (!quarantine_folder.is_empty() && name.eq_ignore_ascii_case(quarantine_folder))
}

fn collect_candidates(
    root: &Path,
    options: &BrokenScanOptions,
    quarantine_folder: &str,
    cancel: &AtomicBool,
    outcome: &mut BrokenScanOutcome,
    candidates: &mut Vec<(PathBuf, u64)>,
    telemetry: &BrokenScanTelemetry,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let Ok(metadata) = fs::symlink_metadata(root) else {
        outcome.errors += 1;
        return;
    };
    if metadata.is_symlink() {
        return;
    }
    if metadata.is_file() {
        let extension = root
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);
        if options.candidate(extension.as_deref()) {
            crate::system::remember_entry_attributes(root);
            candidates.push((root.to_path_buf(), metadata.len()));
            telemetry.record_candidate();
        }
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    if let Some(name) = root.file_name().and_then(|value| value.to_str()) {
        if excluded_directory_name(name, quarantine_folder) {
            return;
        }
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => {
            outcome.errors += 1;
            return;
        }
    };
    outcome.scanned_dirs += 1;
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entry) = entry else {
            outcome.errors += 1;
            continue;
        };
        let path = entry.path();
        crate::system::remember_entry_attributes(&path);
        let Ok(file_type) = entry.file_type() else {
            outcome.errors += 1;
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                if excluded_directory_name(name, quarantine_folder) {
                    continue;
                }
            }
            collect_candidates(
                &path,
                options,
                quarantine_folder,
                cancel,
                outcome,
                candidates,
                telemetry,
            );
        } else if file_type.is_file() {
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase);
            if !options.candidate(extension.as_deref()) {
                continue;
            }
            match entry.metadata() {
                Ok(metadata) if metadata.is_file() => {
                    crate::system::remember_entry_attributes(&path);
                    candidates.push((path, metadata.len()));
                    telemetry.record_candidate();
                }
                Ok(_) => {}
                Err(_) => outcome.errors += 1,
            }
        }
    }
}

/// Параллельно и с отменой сканирует указанные корни.
///
/// `progress(checked, total)` вызывается из рабочих потоков rayon после
/// проверки каждого файла-кандидата (callback должен быть потокобезопасным).
/// Функция сохранена для совместимости; GUI использует
/// [`scan_broken_files_with_telemetry`].
#[allow(dead_code)]
pub fn scan_broken_files(
    roots: &[PathBuf],
    options: &BrokenScanOptions,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> BrokenScanOutcome {
    let telemetry = BrokenScanTelemetry::default();
    scan_broken_files_impl(roots, options, cancel, &telemetry, Some(progress))
}

/// То же сканирование, но с живой телеметрией для GUI: быстрый подсчёт
/// кандидатов, текущий путь, скорость/ETA и поток найденных файлов.
pub fn scan_broken_files_with_telemetry(
    roots: &[PathBuf],
    options: &BrokenScanOptions,
    cancel: &AtomicBool,
    telemetry: &BrokenScanTelemetry,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> BrokenScanOutcome {
    scan_broken_files_impl(roots, options, cancel, telemetry, Some(progress))
}

fn scan_broken_files_impl(
    roots: &[PathBuf],
    options: &BrokenScanOptions,
    cancel: &AtomicBool,
    telemetry: &BrokenScanTelemetry,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
) -> BrokenScanOutcome {
    let started = Instant::now();
    let mut outcome = BrokenScanOutcome::default();
    telemetry.start_counting();
    let quarantine_folder = validate_quarantine_folder(&options.quarantine_folder)
        .unwrap_or_else(|_| DEFAULT_QUARANTINE_FOLDER.to_string());
    let mut candidates: Vec<(PathBuf, u64)> = Vec::new();
    // Фаза 1: быстрый обход без декодирования содержимого. Уже здесь
    // `counted_files` обновляется на каждом кандидате для мгновенной реакции UI.
    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            break;
        }
        collect_candidates(
            root,
            options,
            &quarantine_folder,
            cancel,
            &mut outcome,
            &mut candidates,
            telemetry,
        );
    }
    if cancel.load(Ordering::Relaxed) {
        outcome.cancelled = true;
    }
    if outcome.cancelled {
        // Частичный список кандидатов не является полным `total_files`.
        outcome.elapsed_ms = started.elapsed().as_millis();
        return outcome;
    }
    let total = candidates.len();
    // Фаза 2: проверка целостности. Момент старта фиксируется ровно здесь,
    // чтобы скорость и ETA не включали время предварительного подсчёта.
    telemetry.begin_verification(total);
    let mut entries: Vec<BrokenFileEntry> = candidates
        .par_iter()
        .filter_map(|(path, size)| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            telemetry.set_current_path(path);
            let finding = inspect_file_with_size(path, *size, options);
            let done = telemetry.record_processed();
            if let Some(progress) = progress {
                progress(done, total);
            }
            finding.map(|(category, reason)| {
                let is_app_data = is_app_data_path(path);
                let is_system_or_app = is_app_data;
                let entry = BrokenFileEntry {
                    path: path.clone(),
                    size: *size,
                    category,
                    reason: reason.to_string(),
                    // Безопасный выбор по умолчанию: только личные файлы
                    // пользователя. Системные/ПО и пустые 0 Б — не отмечены.
                    selected: !is_system_or_app && *size > 0,
                    is_app_data,
                    is_system_or_app,
                };
                telemetry.record_found(&entry);
                entry
            })
        })
        .collect();
    if cancel.load(Ordering::Relaxed) {
        outcome.cancelled = true;
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    outcome.total_candidates = total;
    outcome.scanned_files = telemetry.processed_files();
    outcome.entries = entries;
    outcome.elapsed_ms = started.elapsed().as_millis();
    outcome
}

/// Проверяет один файл по расширению и текущему размеру.
pub fn inspect_file(
    path: &Path,
    options: &BrokenScanOptions,
) -> Option<(BrokenCategory, &'static str)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.is_symlink() {
        return None;
    }
    inspect_file_with_size(path, metadata.len(), options)
}

fn inspect_file_with_size(
    path: &Path,
    size: u64,
    options: &BrokenScanOptions,
) -> Option<(BrokenCategory, &'static str)> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    let extension = extension.as_deref().unwrap_or_default();
    let accepted_extension = options.accepts_extension(extension);
    // Кандидат мог попасть в список только из-за `empty` или расширения.
    if !options.empty && !accepted_extension {
        return None;
    }
    if size == 0 {
        return Some((BrokenCategory::Empty, EMPTY_REASON));
    }
    let head = read_head(path, ZERO_PROBE_BYTES).ok()?;
    if !head.is_empty() && head.iter().all(|byte| *byte == 0) {
        return Some((BrokenCategory::NullFilled, NULL_FILLED_REASON));
    }
    if options.images && IMAGE_EXTENSIONS.contains(&extension) {
        if !image_magic_valid(extension, &head) || !image::open(path).is_ok() {
            return Some((BrokenCategory::Image, IMAGE_CORRUPTED_REASON));
        }
        if matches!(extension, "jpg" | "jpeg") && !jpeg_has_eoi(path, size) {
            return Some((BrokenCategory::Image, IMAGE_CORRUPTED_REASON));
        }
        return None;
    }
    if options.audio && AUDIO_EXTENSIONS.contains(&extension) {
        if !audio_is_valid(path) {
            return Some((BrokenCategory::Audio, AUDIO_CORRUPTED_REASON));
        }
        return None;
    }
    if options.videos || options.documents {
        match extension {
            "pdf" if options.documents => {
                if !pdf_is_valid(path, size) {
                    return Some((BrokenCategory::DocumentArchive, PDF_CORRUPTED_REASON));
                }
                return None;
            }
            "zip" | "docx" | "xlsx" if options.documents => {
                if !zip_is_valid(path, size) {
                    return Some((BrokenCategory::DocumentArchive, ZIP_CORRUPTED_REASON));
                }
                return None;
            }
            "mp4" | "mov" if options.videos => {
                if !iso_bmff_header_valid(path, size) {
                    return Some((BrokenCategory::Video, MP4_CORRUPTED_REASON));
                }
                return None;
            }
            "mkv" if options.videos => {
                if !head.starts_with(b"\x1A\x45\xDF\xA3") {
                    return Some((BrokenCategory::Video, MKV_CORRUPTED_REASON));
                }
                return None;
            }
            "avi" if options.videos => {
                let valid =
                    head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"AVI ";
                if !valid {
                    return Some((BrokenCategory::Video, AVI_CORRUPTED_REASON));
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

fn read_head(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0_u8; max];
    let mut filled = 0;
    while filled < buffer.len() {
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    buffer.truncate(filled);
    Ok(buffer)
}

fn read_tail(path: &Path, max: u64, file_size: u64) -> io::Result<Vec<u8>> {
    let take = max.min(file_size);
    let mut file = File::open(path)?;
    file.seek(SeekFrom::End(-(take as i64)))?;
    let mut buffer = vec![0_u8; take as usize];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn image_magic_valid(extension: &str, head: &[u8]) -> bool {
    match extension {
        "jpg" | "jpeg" => head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF,
        "png" => head.starts_with(b"\x89PNG\r\n\x1a\n"),
        "gif" => head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a"),
        "bmp" => head.starts_with(b"BM"),
        "webp" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP",
        _ => false,
    }
}

fn jpeg_has_eoi(path: &Path, size: u64) -> bool {
    read_tail(path, 1024, size)
        .map(|tail| contains_subslice(&tail, &[0xFF, 0xD9]))
        .unwrap_or(false)
}

fn audio_is_valid(path: &Path) -> bool {
    use lofty::file::AudioFile;
    use lofty::probe::Probe;

    let Ok(probe) = Probe::open(path) else {
        return false;
    };
    let Ok(probe) = probe.guess_file_type() else {
        return false;
    };
    let Ok(tagged) = probe.read() else {
        return false;
    };
    !tagged.properties().duration().is_zero()
}

fn pdf_is_valid(path: &Path, size: u64) -> bool {
    let Ok(head) = read_head(path, 5) else {
        return false;
    };
    if !head.starts_with(b"%PDF-") {
        return false;
    }
    read_tail(path, PDF_TAIL_BYTES, size)
        .map(|tail| contains_subslice(&tail, b"%%EOF"))
        .unwrap_or(false)
}

fn zip_is_valid(path: &Path, size: u64) -> bool {
    let Ok(head) = read_head(path, 4) else {
        return false;
    };
    if !(head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06")) {
        return false;
    }
    read_tail(path, ZIP_TAIL_BYTES, size)
        .map(|tail| contains_subslice(&tail, b"PK\x05\x06"))
        .unwrap_or(false)
}

fn iso_bmff_header_valid(path: &Path, size: u64) -> bool {
    let Ok(head) = read_head(path, 32) else {
        return false;
    };
    if head.len() < 8 {
        return false;
    }
    let box_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
    let kind = &head[4..8];
    if !kind
        .iter()
        .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
    {
        return false;
    }
    let declared = match box_size {
        0 => return true,
        1 => {
            if head.len() < 16 {
                return false;
            }
            let large = u64::from_be_bytes([
                head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
            ]);
            if large < 16 {
                return false;
            }
            large
        }
        value if value >= 8 => value,
        _ => return false,
    };
    declared <= size
}

/// Корень диска для абсолютного пути (`C:\`, `D:\`, `/`).
pub fn drive_root(path: &Path) -> Option<&Path> {
    path.ancestors()
        .last()
        .filter(|root| !root.as_os_str().is_empty())
}

/// Целевой путь в карантине с сохранением относительного пути от корня диска.
fn quarantine_target(
    path: &Path,
    folder_name: &str,
    root_override: Option<&Path>,
) -> Option<PathBuf> {
    let base = root_override.unwrap_or_else(|| drive_root(path).unwrap_or_else(|| Path::new("")));
    let strip_root = root_override
        .filter(|root| path.starts_with(root))
        .or_else(|| drive_root(path))?;
    let relative = path.strip_prefix(strip_root).ok()?;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(base.join(folder_name).join(relative))
}

fn suffixed_name(original: &str, index: u32) -> String {
    if index == 0 {
        return original.to_string();
    }
    let path = Path::new(original);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| original.to_string());
    match path.extension() {
        Some(extension) => format!("{stem} ({index}).{}", extension.to_string_lossy()),
        None => format!("{stem} ({index})"),
    }
}

fn suffixed_destination(destination: &Path, index: u32) -> PathBuf {
    if index == 0 {
        return destination.to_path_buf();
    }
    let Some(parent) = destination.parent() else {
        return destination.to_path_buf();
    };
    let name = destination
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent.join(suffixed_name(&name, index))
}

/// Плоский карантин: все файлы сразу в `<корень>/<folder>/<имя файла>`.
fn flat_quarantine_target(
    path: &Path,
    folder_name: &str,
    root_override: Option<&Path>,
) -> Option<PathBuf> {
    let base = root_override.unwrap_or_else(|| drive_root(path).unwrap_or_else(|| Path::new("")));
    let name = path.file_name()?;
    Some(base.join(folder_name).join(name))
}

/// Коллизии плоского карантина: `name.ext`, `name_1.ext`, `name_2.ext`, ...
fn flat_collision_destination(destination: &Path, index: u32) -> PathBuf {
    if index == 0 {
        return destination.to_path_buf();
    }
    let Some(parent) = destination.parent() else {
        return destination.to_path_buf();
    };
    let Some(original) = destination.file_name() else {
        return destination.to_path_buf();
    };
    let path = Path::new(original);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| original.to_string_lossy().into_owned());
    let name = match path.extension() {
        Some(extension) => format!("{stem}_{index}.{}", extension.to_string_lossy()),
        None => format!("{stem}_{index}"),
    };
    parent.join(name)
}

fn ensure_directory_tracked(directory: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("путь не является папкой: {}", directory.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut missing = Vec::new();
    let mut cursor = Some(directory);
    while let Some(current) = cursor {
        match fs::symlink_metadata(current) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("путь не является папкой: {}", current.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(current.to_path_buf());
                cursor = current.parent();
            }
            Err(error) => return Err(error),
        }
    }
    missing.reverse();
    fs::create_dir_all(directory)?;
    for path in missing {
        if !created.contains(&path) {
            created.push(path);
        }
    }
    Ok(())
}

fn is_cross_device(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(17)
}

/// Перенос без перезаписи с fallback «копирование + удаление исходника»
/// для разных устройств.
fn move_file_no_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    crate::removal::clear_readonly_for_removal(source)?;
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device(&error) => {
            let mut input = File::open(source)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)?;
            if let Err(error) = io::copy(&mut input, &mut output) {
                drop(output);
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            if let Err(error) = output.sync_all() {
                drop(output);
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            drop(output);
            if let Err(error) = fs::remove_file(source) {
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn remove_empty_created_dirs(created: &[PathBuf]) -> usize {
    let mut directories = created.to_vec();
    directories.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });
    let mut removed = 0;
    for directory in directories {
        if directory.is_dir()
            && fs::read_dir(&directory).is_ok_and(|mut entries| entries.next().is_none())
            && fs::remove_dir(&directory).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Переносит выбранные (`selected == true`) битые файлы в карантин в корне
/// каждого диска и записывает транзакцию в общий Undo-журнал.
pub fn move_selected_to_quarantine(
    entries: &[BrokenFileEntry],
    folder_name: &str,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> QuarantineOutcome {
    let journal = quarantine_journal_path();
    move_selected_to_quarantine_at(entries, folder_name, &journal, None, cancel, progress)
}

/// Вариант с явным путём журнала и переопределением корня (для тестов и
/// сценариев с несколькими корнями). `root_override = None` — настоящие
/// корни дисков (`C:\`, `D:\`, ...).
pub fn move_selected_to_quarantine_at(
    entries: &[BrokenFileEntry],
    folder_name: &str,
    journal_path: &Path,
    root_override: Option<&Path>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> QuarantineOutcome {
    move_selected_with_mode_at(
        entries,
        BrokenActionMode::QuarantineKeepStructure,
        folder_name,
        journal_path,
        root_override,
        cancel,
        progress,
    )
}

/// Переносит выбранные файлы выбранным способом в настоящие корни дисков.
pub fn move_selected_with_mode(
    entries: &[BrokenFileEntry],
    mode: BrokenActionMode,
    folder_name: &str,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> QuarantineOutcome {
    let journal = quarantine_journal_path();
    move_selected_with_mode_at(entries, mode, folder_name, &journal, None, cancel, progress)
}

/// Вариант с явным журналом и корнем — для тестов и сценариев с несколькими
/// корнями. Для режима корзины журнал не используется.
pub fn move_selected_with_mode_at(
    entries: &[BrokenFileEntry],
    mode: BrokenActionMode,
    folder_name: &str,
    journal_path: &Path,
    root_override: Option<&Path>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> QuarantineOutcome {
    let mut outcome = QuarantineOutcome {
        mode,
        ..QuarantineOutcome::default()
    };
    let folder = if mode.is_quarantine() {
        match validate_quarantine_folder(folder_name) {
            Ok(folder) => folder,
            Err(error) => {
                outcome.errors.push(error);
                return outcome;
            }
        }
    } else {
        String::new()
    };
    let selected: Vec<&BrokenFileEntry> = entries.iter().filter(|entry| entry.selected).collect();
    let total = selected.len();
    let mut occupied: HashSet<String> = HashSet::new();
    let mut checked = 0_usize;
    for entry in selected {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            break;
        }
        checked += 1;
        progress(checked, total);
        let metadata = match fs::symlink_metadata(&entry.path) {
            Ok(metadata) => metadata,
            Err(error) => {
                outcome
                    .errors
                    .push(format!("{}: {error}", entry.path.display()));
                continue;
            }
        };
        if metadata.is_symlink() || !metadata.is_file() {
            outcome.errors.push(format!(
                "{}: файл больше не является обычным файлом",
                entry.path.display()
            ));
            continue;
        }
        if metadata.len() != entry.size {
            outcome.errors.push(format!(
                "{}: размер изменился после проверки ({} → {})",
                entry.path.display(),
                entry.size,
                metadata.len()
            ));
            continue;
        }
        if mode == BrokenActionMode::MoveToRecycleBin {
            // Снимаем атрибут READONLY до обращения к Корзине, иначе
            // Windows может отклонить перемещение защищённого файла.
            if let Err(error) = crate::removal::clear_readonly_for_removal(&entry.path) {
                outcome
                    .errors
                    .push(format!("{}: {error}", entry.path.display()));
                continue;
            }
            match crate::removal::recycle_empty_directory(&entry.path) {
                Ok(()) => {
                    outcome.removed_paths.push(entry.path.clone());
                    outcome.moved += 1;
                }
                Err(error) => {
                    outcome
                        .errors
                        .push(format!("{}: {error}", entry.path.display()));
                }
            }
            continue;
        }
        let base_destination = if mode == BrokenActionMode::QuarantineFlatFolder {
            flat_quarantine_target(&entry.path, &folder, root_override)
        } else {
            quarantine_target(&entry.path, &folder, root_override)
        };
        let Some(base_destination) = base_destination else {
            outcome.errors.push(format!(
                "{}: не удалось определить путь в карантине",
                entry.path.display()
            ));
            continue;
        };
        let Some(parent) = base_destination.parent() else {
            outcome.errors.push(format!(
                "{}: некорректный путь карантина",
                entry.path.display()
            ));
            continue;
        };
        if let Err(error) = ensure_directory_tracked(parent, &mut outcome.transaction.created_dirs)
        {
            outcome
                .errors
                .push(format!("{}: {error}", parent.display()));
            continue;
        }
        let mut index = 0_u32;
        let mut placed: Option<PathBuf> = None;
        while index <= 100_000 {
            let candidate = if mode == BrokenActionMode::QuarantineFlatFolder {
                flat_collision_destination(&base_destination, index)
            } else {
                suffixed_destination(&base_destination, index)
            };
            let key = candidate.to_string_lossy().to_ascii_lowercase();
            if occupied.contains(&key) || fs::symlink_metadata(&candidate).is_ok() {
                index += 1;
                continue;
            }
            match move_file_no_overwrite(&entry.path, &candidate) {
                Ok(()) => {
                    occupied.insert(key);
                    placed = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    index += 1;
                }
                Err(error) => {
                    outcome
                        .errors
                        .push(format!("{}: {error}", entry.path.display()));
                    break;
                }
            }
        }
        match placed {
            Some(destination) => {
                outcome.removed_paths.push(entry.path.clone());
                outcome.transaction.moved_files.push(MoveRecord {
                    source: entry.path.clone(),
                    destination,
                });
                outcome.moved += 1;
            }
            None if index > 100_000 => outcome.errors.push(format!(
                "{}: не удалось подобрать свободное имя в карантине",
                entry.path.display()
            )),
            None => {}
        }
    }
    progress(total.min(checked), total);
    outcome.transaction.timestamp = Local::now().to_rfc3339();
    outcome.transaction.label = QUARANTINE_TRANSACTION_LABEL.to_string();
    if mode.is_quarantine() && !outcome.transaction.moved_files.is_empty() {
        match record_undo_transaction_at(journal_path, &outcome.transaction) {
            Ok(()) => outcome.undo_saved = true,
            Err(error) => {
                outcome.errors.push(format!(
                    "не удалось записать Undo-журнал: {error}; перенос возвращён обратно"
                ));
                let restored = undo_moves(&outcome.transaction.moved_files);
                outcome.errors.extend(restored.errors);
                if restored.failed_records.is_empty() {
                    outcome.moved = 0;
                    outcome.removed_paths.clear();
                    outcome.transaction.moved_files.clear();
                    let removed = remove_empty_created_dirs(&outcome.transaction.created_dirs);
                    if removed > 0 {
                        outcome.transaction.created_dirs.clear();
                    }
                } else {
                    outcome.transaction.moved_files = restored.failed_records;
                    outcome.moved = outcome.transaction.moved_files.len();
                    outcome.removed_paths = outcome
                        .transaction
                        .moved_files
                        .iter()
                        .map(|record| record.source.clone())
                        .collect();
                    outcome.transaction.timestamp = Local::now().to_rfc3339();
                    if record_undo_transaction_at(journal_path, &outcome.transaction).is_ok() {
                        outcome.undo_saved = true;
                    }
                }
            }
        }
    }
    outcome
}

fn is_quarantine_transaction(transaction: &SortTransaction) -> bool {
    transaction.label == QUARANTINE_TRANSACTION_LABEL
}

/// Есть ли в общем Undo-журнале незакрытый перенос битых файлов.
pub fn has_quarantine_undo(path: &Path) -> bool {
    load_undo_journal(path)
        .iter()
        .any(is_quarantine_transaction)
}

/// Откатывает самый свежий перенос битых файлов, не затрагивая остальные
/// транзакции журнала. Неудачные записи остаются для повторной попытки.
pub fn undo_last_quarantine_move_at(path: &Path) -> QuarantineUndoOutcome {
    let mut transactions = load_undo_journal(path);
    let Some(position) = transactions.iter().rposition(is_quarantine_transaction) else {
        return QuarantineUndoOutcome::default();
    };
    let transaction = transactions.remove(position);
    let undone = undo_transaction(&transaction);
    let mut outcome = QuarantineUndoOutcome {
        had_quarantine_transaction: true,
        restored: undone.restored,
        errors: undone.errors.clone(),
        remaining_transactions: transactions.len(),
    };
    if undone.failed_records.is_empty() && undone.errors.is_empty() {
        let _ = save_undo_journal(path, &transactions);
    } else {
        let mut retry = transaction;
        retry.moved_files = undone.failed_records;
        transactions.push(retry);
        let _ = save_undo_journal(path, &transactions);
    }
    outcome.remaining_transactions = transactions.len();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_root(name: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "vd_broken_files_{}_{}_{}",
            std::process::id(),
            unique,
            name
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn write_test_image(path: &Path) {
        let mut image = image::RgbImage::new(64, 64);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]);
        }
        image::DynamicImage::ImageRgb8(image).save(path).unwrap();
    }

    fn only(
        images: bool,
        videos: bool,
        audio: bool,
        documents: bool,
        empty: bool,
    ) -> BrokenScanOptions {
        BrokenScanOptions {
            images,
            videos,
            audio,
            documents,
            empty,
            quarantine_folder: DEFAULT_QUARANTINE_FOLDER.to_string(),
        }
    }

    fn entry_for(path: &Path) -> BrokenFileEntry {
        let is_app_data = is_app_data_path(path);
        BrokenFileEntry {
            path: path.to_path_buf(),
            size: fs::metadata(path).unwrap().len(),
            category: BrokenCategory::DocumentArchive,
            reason: "тест".to_string(),
            selected: true,
            is_app_data,
            is_system_or_app: is_app_data,
        }
    }

    #[test]
    fn valid_images_are_not_flagged_and_truncated_or_corrupted_are() {
        let root = temp_root("images");
        let valid_png = root.join("valid.png");
        let valid_jpg = root.join("valid.jpg");
        write_test_image(&valid_png);
        write_test_image(&valid_jpg);

        let png_bytes = fs::read(&valid_png).unwrap();
        let truncated_png = root.join("truncated.png");
        write_file(&truncated_png, &png_bytes[..png_bytes.len() / 2]);

        let jpg_bytes = fs::read(&valid_jpg).unwrap();
        let truncated_jpg = root.join("truncated.jpg");
        write_file(&truncated_jpg, &jpg_bytes[..jpg_bytes.len() / 2]);

        let corrupted_jpg = root.join("corrupted.jpg");
        write_file(&corrupted_jpg, b"this is definitely not a JPEG file");

        let options = only(true, false, false, false, false);
        assert_eq!(inspect_file(&valid_png, &options), None);
        assert_eq!(inspect_file(&valid_jpg, &options), None);
        for broken in [&truncated_png, &truncated_jpg, &corrupted_jpg] {
            assert_eq!(
                inspect_file(broken, &options),
                Some((BrokenCategory::Image, IMAGE_CORRUPTED_REASON)),
                "{}",
                broken.display()
            );
        }

        let cancel = AtomicBool::new(false);
        let checks = AtomicUsize::new(0);
        let outcome = scan_broken_files(
            std::slice::from_ref(&root),
            &options,
            &cancel,
            &|checked, total| {
                checks.store(total, Ordering::Relaxed);
                assert!(checked <= total);
            },
        );
        assert!(!outcome.cancelled);
        assert_eq!(outcome.entries.len(), 3);
        assert_eq!(outcome.scanned_files, 5);
        assert_eq!(checks.load(Ordering::Relaxed), 5);
        assert!(
            outcome
                .entries
                .iter()
                .all(|entry| entry.selected == !entry.is_app_data)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn app_data_paths_are_detected_case_insensitively() {
        for path in [
            r"C:\Steam\steamapps\common\Game\texture.png",
            r"D:\SteamLibrary\common\Game\asset.bin",
            r"C:\Program Files\Epic Games\Game\Content\mesh.uasset",
            r"C:\ProgramData\Vendor\cache\data.bin",
            r"C:\Users\User\AppData\Local\Vendor\cache.bin",
            r"C:\dev\project\node_modules\pkg\index.js",
        ] {
            assert!(is_app_data_path(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\Users\User\Documents\photo.jpg",
            r"D:\Media\clip.mp4",
            r"C:\dev\project\src\main.rs",
        ] {
            assert!(!is_app_data_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn scan_progress_calculates_ratio_and_eta() {
        let progress = BrokenScanProgress::from_counters(50, 200, Duration::from_secs(10));
        assert_eq!(progress.scanned_files, 50);
        assert_eq!(progress.total_candidates, 200);
        assert!((progress.progress_ratio - 0.25).abs() < f32::EPSILON);
        assert_eq!(progress.eta_seconds, Some(30));
        assert!((progress.percent() - 25.0).abs() < 0.01);

        let done = BrokenScanProgress::from_counters(200, 200, Duration::from_secs(10));
        assert!((done.progress_ratio - 1.0).abs() < f32::EPSILON);
        assert_eq!(done.eta_seconds, Some(0));

        let empty = BrokenScanProgress::from_counters(0, 0, Duration::from_secs(1));
        assert_eq!(empty.progress_ratio, 0.0);
        assert_eq!(empty.eta_seconds, None);

        // Отбор кандидатов ещё идёт: ETA неизвестна, доля не превышает 1.
        let collecting = BrokenScanProgress::from_counters(5, 0, Duration::from_secs(1));
        assert_eq!(collecting.progress_ratio, 0.0);
        assert_eq!(collecting.eta_seconds, None);
        let clamped = BrokenScanProgress::from_counters(9, 4, Duration::from_secs(1));
        assert_eq!(clamped.progress_ratio, 1.0);
        assert_eq!(clamped.eta_seconds, Some(0));
    }

    #[test]
    fn zero_byte_and_null_filled_files_are_detected() {
        let root = temp_root("empty");
        let empty = root.join("empty.bin");
        let zeros = root.join("zeros.dat");
        let fine = root.join("fine.bin");
        write_file(&empty, b"");
        write_file(&zeros, &vec![0_u8; 8 * 1024]);
        write_file(&fine, b"ordinary content");

        let options = only(false, false, false, false, true);
        let cancel = AtomicBool::new(false);
        let outcome = scan_broken_files(std::slice::from_ref(&root), &options, &cancel, &|_, _| {});
        assert!(!outcome.cancelled);
        assert_eq!(outcome.entries.len(), 2);
        let empty_entry = outcome
            .entries
            .iter()
            .find(|entry| entry.path == empty)
            .unwrap();
        assert_eq!(empty_entry.category, BrokenCategory::Empty);
        assert_eq!(empty_entry.reason, EMPTY_REASON);
        assert_eq!(empty_entry.size, 0);
        let zeros_entry = outcome
            .entries
            .iter()
            .find(|entry| entry.path == zeros)
            .unwrap();
        assert_eq!(zeros_entry.category, BrokenCategory::NullFilled);
        assert_eq!(zeros_entry.reason, NULL_FILLED_REASON);
        assert!(outcome.entries.iter().all(|entry| entry.path != fine));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn truncated_pdf_and_zip_are_flagged_but_complete_ones_are_not() {
        let root = temp_root("docs");
        let valid_pdf = root.join("valid.pdf");
        write_file(
            &valid_pdf,
            b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n",
        );
        let truncated_pdf = root.join("truncated.pdf");
        write_file(&truncated_pdf, b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n");

        let valid_zip = root.join("valid.zip");
        let mut empty_archive = vec![0_u8; 22];
        empty_archive[0..4].copy_from_slice(b"PK\x05\x06");
        write_file(&valid_zip, &empty_archive);
        let truncated_zip = root.join("truncated.zip");
        write_file(
            &truncated_zip,
            b"PK\x03\x04some local header without central directory",
        );
        let truncated_docx = root.join("truncated.docx");
        write_file(&truncated_docx, b"PK\x03\x04broken document");

        let options = only(false, false, false, true, false);
        assert_eq!(inspect_file(&valid_pdf, &options), None);
        assert_eq!(inspect_file(&valid_zip, &options), None);
        assert_eq!(
            inspect_file(&truncated_pdf, &options),
            Some((BrokenCategory::DocumentArchive, PDF_CORRUPTED_REASON))
        );
        for archive in [&truncated_zip, &truncated_docx] {
            assert_eq!(
                inspect_file(archive, &options),
                Some((BrokenCategory::DocumentArchive, ZIP_CORRUPTED_REASON)),
                "{}",
                archive.display()
            );
        }
        let cancel = AtomicBool::new(false);
        let outcome = scan_broken_files(std::slice::from_ref(&root), &options, &cancel, &|_, _| {});
        assert_eq!(outcome.entries.len(), 3);
        assert_eq!(outcome.scanned_files, 5);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quarantine_move_preserves_relative_path_and_undo_restores_everything() {
        let root = temp_root("quarantine");
        let nested = root.join("nested").join("broken.pdf");
        let empty = root.join("empty.bin");
        write_file(&nested, b"%PDF-1.4\n%%EOF\n");
        write_file(&empty, b"");
        let entries = vec![entry_for(&nested), entry_for(&empty)];
        let journal = root.join("void_cleaner_data").join("undo_journal.json");
        let cancel = AtomicBool::new(false);

        let outcome = move_selected_to_quarantine_at(
            &entries,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &cancel,
            &|_, _| {},
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 2);
        assert!(outcome.undo_saved);
        let quarantine = root.join("_VOID_BROKEN_FILES");
        let moved_pdf = quarantine.join("nested").join("broken.pdf");
        let moved_empty = quarantine.join("empty.bin");
        assert!(moved_pdf.is_file());
        assert!(moved_empty.is_file());
        assert!(!nested.exists());
        assert!(!empty.exists());
        assert!(has_quarantine_undo(&journal));
        let stored = load_undo_journal(&journal);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].moved_files.len(), 2);
        assert_eq!(stored[0].label, QUARANTINE_TRANSACTION_LABEL);

        let undone = undo_last_quarantine_move_at(&journal);
        assert!(undone.had_quarantine_transaction);
        assert_eq!(undone.restored, 2);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert!(!has_quarantine_undo(&journal));
        assert_eq!(undone.remaining_transactions, 0);
        assert!(nested.is_file());
        assert!(empty.is_file());
        assert_eq!(fs::read(&nested).unwrap(), b"%PDF-1.4\n%%EOF\n");
        assert!(!quarantine.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quarantine_never_overwrites_existing_file_and_selected_flag_is_respected() {
        let root = temp_root("collision");
        let source = root.join("nested").join("broken.pdf");
        write_file(&source, b"new broken bytes");
        let existing = root
            .join("_VOID_BROKEN_FILES")
            .join("nested")
            .join("broken.pdf");
        write_file(&existing, b"old quarantine content");
        let skipped = root.join("skipped.bin");
        write_file(&skipped, b"");
        let mut entries = vec![entry_for(&source), entry_for(&skipped)];
        entries[1].selected = false;
        let journal = root.join("undo_journal.json");
        let cancel = AtomicBool::new(false);

        let outcome = move_selected_to_quarantine_at(
            &entries,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &cancel,
            &|_, _| {},
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 1);
        assert_eq!(fs::read(&existing).unwrap(), b"old quarantine content");
        let suffixed = root
            .join("_VOID_BROKEN_FILES")
            .join("nested")
            .join("broken (1).pdf");
        assert_eq!(fs::read(&suffixed).unwrap(), b"new broken bytes");
        assert!(
            skipped.is_file(),
            "неотмеченный файл не должен переноситься"
        );

        let undone = undo_last_quarantine_move_at(&journal);
        assert_eq!(undone.restored, 1);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(fs::read(&source).unwrap(), b"new broken bytes");
        assert_eq!(fs::read(&existing).unwrap(), b"old quarantine content");
        assert!(skipped.is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn flat_quarantine_uses_one_folder_and_renames_collisions() {
        let root = temp_root("flat");
        let first = root.join("one").join("clip.pdf");
        let second = root.join("two").join("clip.pdf");
        write_file(&first, b"first broken");
        write_file(&second, b"second broken");
        let existing = root.join("_VOID_BROKEN_FILES").join("clip.pdf");
        write_file(&existing, b"already quarantined");
        let entries = vec![entry_for(&first), entry_for(&second)];
        let journal = root.join("undo_journal.json");
        let cancel = AtomicBool::new(false);

        let outcome = move_selected_with_mode_at(
            &entries,
            BrokenActionMode::QuarantineFlatFolder,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &cancel,
            &|_, _| {},
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 2);
        assert!(outcome.undo_saved);
        let flat = root.join("_VOID_BROKEN_FILES");
        assert_eq!(
            fs::read(flat.join("clip.pdf")).unwrap(),
            b"already quarantined"
        );
        assert_eq!(fs::read(flat.join("clip_1.pdf")).unwrap(), b"first broken");
        assert_eq!(fs::read(flat.join("clip_2.pdf")).unwrap(), b"second broken");
        assert!(!flat.join("one").exists());
        assert!(!flat.join("two").exists());
        assert!(!first.exists());
        assert!(!second.exists());

        let undone = undo_last_quarantine_move_at(&journal);
        assert_eq!(undone.restored, 2);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(fs::read(&first).unwrap(), b"first broken");
        assert_eq!(fs::read(&second).unwrap(), b"second broken");
        assert_eq!(fs::read(&existing).unwrap(), b"already quarantined");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keep_structure_mode_explicitly_preserves_nested_folders() {
        let root = temp_root("keep_structure");
        let source = root.join("deep").join("nested").join("broken.zip");
        write_file(&source, b"PK\x03\x04broken");
        let entries = vec![entry_for(&source)];
        let journal = root.join("undo_journal.json");
        let cancel = AtomicBool::new(false);

        let outcome = move_selected_with_mode_at(
            &entries,
            BrokenActionMode::QuarantineKeepStructure,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &cancel,
            &|_, _| {},
        );
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 1);
        assert!(
            root.join("_VOID_BROKEN_FILES")
                .join("deep")
                .join("nested")
                .join("broken.zip")
                .is_file()
        );
        assert!(!source.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_and_move_respect_cancel_flag_and_skip_excluded_directories() {
        let root = temp_root("cancel");
        let good = root.join("good.bin");
        let in_windows = root.join("Windows").join("broken.bin");
        let in_quarantine = root.join("_VOID_BROKEN_FILES").join("already.bin");
        write_file(&good, b"content");
        write_file(&in_windows, b"");
        write_file(&in_quarantine, b"");
        let options = only(false, false, false, false, true);

        let cancel = AtomicBool::new(true);
        let outcome = scan_broken_files(std::slice::from_ref(&root), &options, &cancel, &|_, _| {});
        assert!(outcome.cancelled);
        assert!(outcome.entries.is_empty());

        cancel.store(false, Ordering::Relaxed);
        let outcome = scan_broken_files(std::slice::from_ref(&root), &options, &cancel, &|_, _| {});
        assert!(!outcome.cancelled);
        assert!(
            outcome.entries.is_empty(),
            "исключённые папки не сканируются"
        );

        let moving_cancel = AtomicBool::new(true);
        let entry_source = root.join("zero.bin");
        write_file(&entry_source, b"");
        let entries = vec![entry_for(&entry_source)];
        let journal = root.join("undo_journal.json");
        let moved = move_selected_to_quarantine_at(
            &entries,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &moving_cancel,
            &|_, _| {},
        );
        assert!(moved.cancelled);
        assert_eq!(moved.moved, 0);
        assert!(entry_source.is_file());
        assert!(!has_quarantine_undo(&journal));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn hidden_and_readonly_broken_files_are_scanned_and_quarantined() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        fn set_attributes(path: &Path, attributes: u32) {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: строка завершается NUL и живёт на время вызова.
            let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes) };
            assert_ne!(ok, 0);
        }
        const HIDDEN: u32 = 0x2;
        const READONLY: u32 = 0x1;

        let root = temp_root("hidden_readonly");
        let hidden = root.join("hidden.pdf");
        let readonly = root.join("readonly.pdf");
        write_file(&hidden, b"not a real pdf");
        write_file(&readonly, b"not a real pdf");
        set_attributes(&hidden, HIDDEN);
        set_attributes(&readonly, READONLY);
        let telemetry = BrokenScanTelemetry::default();
        let cancel = AtomicBool::new(false);
        let outcome = scan_broken_files_with_telemetry(
            std::slice::from_ref(&root),
            &only(false, false, false, true, false),
            &cancel,
            &telemetry,
            &|_, _| {},
        );
        assert!(!outcome.cancelled);
        assert_eq!(outcome.entries.len(), 2);
        assert!(crate::system::cached_entry_attributes(&hidden).hidden);
        assert!(crate::system::cached_entry_attributes(&readonly).readonly);

        let journal = root.join("undo_journal.json");
        // Тестовый корень может лежать внутри %TEMP%, а на GitHub Actions
        // %TEMP% — это ...\AppData\Local\Temp: production помечает такие
        // файлы как AppData и не отмечает их автоматически. Для проверки
        // именно карантина скрытых/read-only файлов выбираем их явно.
        let mut entries = outcome.entries.clone();
        for entry in &mut entries {
            entry.selected = true;
        }
        let moved = move_selected_to_quarantine_at(
            &entries,
            "_VOID_BROKEN_FILES",
            &journal,
            Some(&root),
            &cancel,
            &|_, _| {},
        );
        assert!(moved.errors.is_empty(), "{:?}", moved.errors);
        assert_eq!(moved.moved, 2);
        assert!(!hidden.exists());
        assert!(!readonly.exists());
        assert!(root.join("_VOID_BROKEN_FILES").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
