//! «РАЗБОР СВАЛКИ» / «Умный сортировщик папок».
//!
//! Полностью самостоятельный движок: смысловые категории и расширения,
//! верхний уровень / локальная рекурсия / «Пылесос», предохранители,
//! неразлучные связки, Dry-Run-план, расширенный Undo-журнал,
//! ежедневная автосортировка, трей и Startup-ярлык.
//! Настройки хранятся отдельным полем `AppConfig::smart_organizer`.

use std::collections::{HashMap, HashSet};
#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

/// Смысловой режим «Разбора свалки».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmartMode {
    /// Изображения, Документы, Видео, Аудио, Архивы, Программы, Прочее.
    #[default]
    SemanticCategories,
    /// Строго по расширениям (PDF, JPG, MP4, …).
    Extensions,
}

impl SmartMode {
    pub const ALL: [Self; 2] = [Self::SemanticCategories, Self::Extensions];

    pub fn label(self) -> &'static str {
        match self {
            Self::SemanticCategories => "СМЫСЛОВЫЕ КАТЕГОРИИ",
            Self::Extensions => "СТРОГО ПО РАСШИРЕНИЯМ",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::SemanticCategories => {
                "Плоские папки прямо в выбранной папке: Изображения · Документы · Видео · Аудио · Архивы · Программы · Прочее."
            }
            Self::Extensions => {
                "PDF · JPG · MP4 … (заглавными). Проекты, игры и установленные программы автоматически защищены."
            }
        }
    }

    /// Новый движок всегда работает по правилам «Умного сортировщика».
    pub fn is_smart(self) -> bool {
        true
    }
}

/// Глубина сканирования «Разбора свалки».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScanDepth {
    /// Точка: только файлы непосредственно в исходной папке.
    TopLevel,
    /// Рекурсивно, но категории создаются внутри каждой подпапки.
    LocalRecursive,
    /// Основной режим: рекурсивный сбор файлов из всех вложенных подпапок
    /// в категории корня выбранной папки с удалением опустевших подпапок.
    #[default]
    Vacuum,
    /// «Выровнять папку»: все файлы из вложенных подпапок достаются
    /// непосредственно в корень выбранной папки, опустевшие подпапки
    /// удаляются. Конфликты имён разрешаются суффиксом ` (N)`.
    Flatten,
}

impl ScanDepth {
    pub const ALL: [Self; 4] = [
        Self::TopLevel,
        Self::LocalRecursive,
        Self::Vacuum,
        Self::Flatten,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TopLevel => "ТОЧЕЧНАЯ СОРТИРОВКА (ТОЛЬКО ВЕРХНИЙ УРОВЕНЬ)",
            Self::LocalRecursive => "ЛОКАЛЬНАЯ РЕКУРСИВНАЯ СОРТИРОВКА",
            Self::Vacuum => "СОБРАТЬ ИЗ ПОДПАПОК И РАССОРТИРОВАТЬ",
            Self::Flatten => "ВЫРОВНЯТЬ ПАПКУ (ДОСТАТЬ НАВЕРХ)",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::TopLevel => {
                "Точечный режим: вложенные папки не затрагиваются. Подходит для очень больших папок с файлами на верхнем уровне."
            }
            Self::LocalRecursive => {
                "В смысловом режиме файлы собираются в плоские категории выбранной папки; в режиме расширений категории создаются внутри каждой подпапки. Папки проектов и программ пропускаются."
            }
            Self::Vacuum => {
                "Все файлы из вложенных подпапок собираются в категории в корне выбранной папки, опустевшие подпапки удаляются (с записью в Undo). Папки ПО, игр и проектов защищены."
            }
            Self::Flatten => {
                "Все файлы из вложенных подпапок переносятся прямо в корень выбранной папки без категорий, одноимённые файлы получают суффикс (1), (2), … Опустевшие подпапки удаляются с записью в Undo. Папки ПО, игр и проектов защищены."
            }
        }
    }

    pub fn is_vacuum(self) -> bool {
        matches!(self, Self::Vacuum)
    }

    /// Режимы, которые меняют вложенную структуру и требуют явного
    /// подтверждения пользователя.
    pub fn restructures(self) -> bool {
        matches!(self, Self::Vacuum | Self::Flatten)
    }

    pub fn is_flatten(self) -> bool {
        matches!(self, Self::Flatten)
    }
}

/// Режим и глубина одного прохода «Разбора свалки».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SmartLayout {
    pub mode: SmartMode,
    pub depth: ScanDepth,
}

/// Настройки «Разбора свалки» в отдельном поле `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartOrganizerConfig {
    pub sources: Vec<PathBuf>,
    pub include_video: bool,
    pub include_photo: bool,
    pub include_music: bool,
    pub mode: SmartMode,
    pub depth: ScanDepth,
    /// Папка категории создаётся при наличии >= N файлов; иначе — «Прочее».
    pub min_files_threshold: usize,
    /// Свежие файлы моложе этого буфера (в минутах) не перемещаются.
    pub cooldown_minutes: u64,
    /// Ежедневная тихая автосортировка по сохранённому профилю.
    pub auto_sort_enabled: bool,
    /// Раскладывать «Изображения» и «Видео» по дате файла:
    /// `<Категория>\<YYYY>\<YYYY-MM>\<файл>`. По умолчанию выключено.
    pub organize_media_by_date: bool,
}

impl Default for SmartOrganizerConfig {
    fn default() -> Self {
        Self {
            // Корни дисков никогда не выбираются автоматически: пользователь
            // сам указывает конкретную папку в браузере папок.
            sources: Vec::new(),
            include_video: true,
            include_photo: true,
            include_music: true,
            mode: SmartMode::SemanticCategories,
            depth: ScanDepth::Vacuum,
            min_files_threshold: 3,
            cooldown_minutes: 20,
            auto_sort_enabled: false,
            organize_media_by_date: false,
        }
    }
}

/// Запись о перенесённом файле (для расширенного Undo-журнала).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveRecord {
    pub source: PathBuf,
    pub destination: PathBuf,
}

/// Итог отката переносов.
#[derive(Debug, Clone, Default)]
pub struct UndoOutcome {
    pub restored: usize,
    pub errors: Vec<String>,
    /// Записи, которые не удалось вернуть (их можно повторить).
    pub failed_records: Vec<MoveRecord>,
}

/// BLAKE3-хеш файла потоковым чтением.
pub fn blake3_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize())
}

/// Идентичность файлов: сначала размер, затем полный BLAKE3.
pub fn files_identical(left: &Path, right: &Path) -> io::Result<bool> {
    let left_meta = fs::metadata(left)?;
    let right_meta = fs::metadata(right)?;
    if !left_meta.is_file() || !right_meta.is_file() || left_meta.len() != right_meta.len() {
        return Ok(false);
    }
    Ok(blake3_file(left)? == blake3_file(right)?)
}

/// Потоковое сравнение BLAKE3 с проверкой отмены между блоками чтения:
/// остановка срабатывает даже на очень больших файлах. `None` — отменено.
fn files_identical_cancellable(
    left: &Path,
    right: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<Option<bool>> {
    let left_meta = fs::metadata(left)?;
    let right_meta = fs::metadata(right)?;
    if !left_meta.is_file() || !right_meta.is_file() || left_meta.len() != right_meta.len() {
        return Ok(Some(false));
    }
    let hash = |path: &Path| -> io::Result<Option<blake3::Hash>> {
        let mut file = File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            if scan_cancelled(cancel) {
                return Ok(None);
            }
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(Some(hasher.finalize()))
    };
    let Some(left_hash) = hash(left)? else {
        return Ok(None);
    };
    let Some(right_hash) = hash(right)? else {
        return Ok(None);
    };
    Ok(Some(left_hash == right_hash))
}

/// Снимает с файла/каталога атрибут «только для чтения» перед переносом или
/// удалением. Остальные атрибуты Windows (скрытый, системный и т. п.)
/// сохраняются; на других платформах делать нечего.
#[cfg(windows)]
fn clear_readonly_for_removal(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_READONLY, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };

    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_READONLY == 0 {
        return Ok(());
    }
    // Явно снимаем FILE_ATTRIBUTE_READONLY через Win32: это заодно помогает
    // для каталогов и файлов со скрытым/системным атрибутами.
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: путь нуль-терминирован и живёт до конца обоих вызовов.
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attributes != INVALID_FILE_ATTRIBUTES {
        let cleared =
            unsafe { SetFileAttributesW(wide.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) };
        if cleared != 0 {
            return Ok(());
        }
    }
    // Запасной путь через std: сохраняет поведение на нестандартных ФС.
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn clear_readonly_for_removal(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Убирает вербатимный префикс `\\?\`/`\\?\UNC\` из корня назначения, чтобы
/// `join("Аудио")` и системные вызовы Windows работали с обычным путём.
fn normalize_destination_root(source: &Path) -> PathBuf {
    let text = source.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        source.to_path_buf()
    }
}

/// Перенос без перезаписи. На Windows `fs::rename` не перезаписывает
/// существующий файл; при переносе между томами выполняется копирование
/// в новый файл (`create_new`) с последующим удалением исходника.
fn move_file_no_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    // Windows может отклонить перенос/удаление read-only файла (особенно
    // межтомовый copy+delete) — заранее снимаем атрибут «только для чтения».
    clear_readonly_for_removal(source)?;
    if let Some(parent) = destination.parent() {
        clear_readonly_for_removal(parent)?;
    }
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            // Конфликт имён обрабатывается вызывающим кодом подбором суффикса:
            // существующую цель не перезаписываем.
            if destination.exists() {
                return Err(rename_error);
            }
            // Любая другая ошибка rename (другой том, временная блокировка,
            // Access Denied / os error 5) — безопасный fallback: copy +
            // проверка BLAKE3 + снятие read-only + удаление исходника.
            // При сбое убираем недокопированную цель.
            let copied = (|| -> io::Result<()> {
                clear_readonly_for_removal(source)?;
                if let Some(parent) = destination.parent() {
                    clear_readonly_for_removal(parent)?;
                }
                fs::copy(source, destination)?;
                let source_hash = blake3_file(source)?;
                let destination_hash = blake3_file(destination)?;
                if source_hash != destination_hash {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "копия не совпала с исходником (BLAKE3)",
                    ));
                }
                clear_readonly_for_removal(destination)?;
                clear_readonly_for_removal(source)?;
                fs::remove_file(source)?;
                Ok(())
            })();
            match copied {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = fs::remove_file(destination);
                    Err(error)
                }
            }
        }
    }
}

/// Перенос каталога без перезаписи. Основной путь — атомарный `rename`;
/// если каталог на другом томе, дерево копируется и исходник удаляется.
fn move_directory_no_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    clear_readonly_for_removal(source)?;
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            if destination.exists() {
                return Err(rename_error);
            }
            let copied = (|| -> io::Result<()> {
                fs::create_dir_all(destination)?;
                for entry in WalkDir::new(source).min_depth(1).follow_links(false) {
                    let entry = entry.map_err(io::Error::other)?;
                    let relative = entry.path().strip_prefix(source).map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
                    })?;
                    let target = destination.join(relative);
                    if entry.file_type().is_dir() {
                        fs::create_dir_all(&target)?;
                    } else if entry.file_type().is_file() {
                        if let Some(parent) = target.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        clear_readonly_for_removal(entry.path())?;
                        fs::copy(entry.path(), &target)?;
                        clear_readonly_for_removal(&target)?;
                    }
                }
                fs::remove_dir_all(source)?;
                Ok(())
            })();
            match copied {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = fs::remove_dir_all(destination);
                    Err(error)
                }
            }
        }
    }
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

/// Создаёт каталог и запоминает только реально созданные звенья (от корня
/// к листу), чтобы Undo мог их удалить, не трогая существовавшие ранее папки.
fn create_dir_all_tracked(directory: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    // Проверяем именно тип записи, а не `Path::exists()`: скрытый/системный
    // файл или junction с именем категории («Аудио» и т. п.) должен дать
    // понятную ошибку, а не молчаливый Access Denied от create_dir_all.
    match fs::symlink_metadata(directory) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_reparse_point(directory) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "путь занят junction/символической ссылкой, а не папкой: {}",
                        directory.display()
                    ),
                ));
            }
            if meta.is_dir() {
                // Каталог категории мог остаться с атрибутом Read-Only — это
                // частая причина os error 5 при создании вложенных элементов.
                clear_readonly_for_removal(directory)?;
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("путь занят файлом, а не папкой: {}", directory.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut missing = Vec::new();
    let mut cursor = Some(directory);
    while let Some(current) = cursor {
        match fs::symlink_metadata(current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || is_reparse_point(current) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "путь занят junction/символической ссылкой, а не папкой: {}",
                            current.display()
                        ),
                    ));
                }
                if !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("путь занят файлом, а не папкой: {}", current.display()),
                    ));
                }
                // Снимаем Read-Only с ближайшего существующего предка
                // (включая target_root) ДО первой попытки создания.
                clear_readonly_for_removal(current)?;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(current.to_path_buf());
            }
            Err(error) => return Err(error),
        }
        cursor = current.parent();
    }
    missing.reverse();
    if missing.is_empty() {
        return Ok(());
    }
    // Быстрый путь: один вызов create_dir_all.
    if fs::create_dir_all(directory).is_ok() {
        for path in missing {
            if !created.contains(&path) {
                created.push(path);
            }
        }
        return Ok(());
    }
    // Точная пошаговая попытка: если одно звено заблокировано, ошибка
    // указывает именно его путь и Win32-код. Уже созданные звенья
    // запоминаются для Undo, чтобы не потерять частичный прогресс.
    for path in missing {
        match fs::create_dir(&path) {
            Ok(()) => {
                if !created.contains(&path) {
                    created.push(path);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&path) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "путь занят файлом или ссылкой, а не папкой: {}",
                            path.display()
                        ),
                    ));
                }
                clear_readonly_for_removal(&path)?;
            }
            Err(_) => {
                // Повтор после снятия Read-Only с самого звена и его родителя.
                let _ = clear_readonly_for_removal(&path);
                if let Some(parent) = path.parent() {
                    let _ = clear_readonly_for_removal(parent);
                }
                match fs::create_dir(&path) {
                    Ok(()) => {
                        if !created.contains(&path) {
                            created.push(path);
                        }
                    }
                    Err(second_error) => {
                        return Err(io::Error::new(
                            second_error.kind(),
                            format!(
                                "не удалось создать папку {}: {}",
                                path.display(),
                                second_error
                            ),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Возвращает перенесённые файлы и каталоги-спутники обратно на исходные
/// места (в обратном порядке). Если исходное место занято, ничего не
/// перезаписывается.
pub fn undo_moves(records: &[MoveRecord]) -> UndoOutcome {
    let mut outcome = UndoOutcome::default();
    for record in records.iter().rev() {
        let Ok(metadata) = fs::symlink_metadata(&record.destination) else {
            outcome
                .errors
                .push(format!("нет файла: {}", record.destination.display()));
            outcome.failed_records.push(record.clone());
            continue;
        };
        if !metadata.is_file() && !metadata.is_dir() {
            outcome
                .errors
                .push(format!("нет файла: {}", record.destination.display()));
            outcome.failed_records.push(record.clone());
            continue;
        }
        if record.source.exists() {
            outcome.errors.push(format!(
                "исходное место занято: {}",
                record.source.display()
            ));
            outcome.failed_records.push(record.clone());
            continue;
        }
        if let Some(parent) = record.source.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                outcome
                    .errors
                    .push(format!("{}: {error}", parent.display()));
                outcome.failed_records.push(record.clone());
                continue;
            }
        }
        let moved = if metadata.is_dir() {
            move_directory_no_overwrite(&record.destination, &record.source)
        } else {
            move_file_no_overwrite(&record.destination, &record.source)
        };
        match moved {
            Ok(()) => outcome.restored += 1,
            Err(error) => {
                outcome
                    .errors
                    .push(format!("{}: {error}", record.destination.display()));
                outcome.failed_records.push(record.clone());
            }
        }
    }
    outcome.failed_records.reverse();
    outcome
}

// ---------------------------------------------------------------------------
fn same_directory(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    normalize(left) == normalize(right)
}

// «Умный сортировщик папок»: категории, расширения, предохранители, Dry-Run
// ---------------------------------------------------------------------------

/// Смысловые категории сортировки (порядок важен для UI).
pub const SEMANTIC_CATEGORIES: [&str; 7] = [
    "Изображения",
    "Документы",
    "Видео",
    "Аудио",
    "Архивы",
    "Программы",
    "Прочее",
];

/// Категория-приёмник для одиночных файлов и всего неопознанного.
pub const OTHER_CATEGORY: &str = "Прочее";

/// Маркеры разработки: подпапки с ними никогда не разбираются.
pub const DEV_MARKERS: [&str; 11] = [
    ".git",
    ".svn",
    "node_modules",
    ".venv",
    "__pycache__",
    "target",
    ".toolchain",
    "vendor",
    ".gradle",
    ".idea",
    ".vscode",
];

const JUNK_FILES: [&str; 2] = ["desktop.ini", "thumbs.db"];
const PARTIAL_EXTENSIONS: [&str; 4] = ["crdownload", "part", "tmp", "download"];
const SUBTITLE_EXTENSIONS: [&str; 3] = ["srt", "ass", "vtt"];
const IMAGE_EXTENSIONS: [&str; 18] = [
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "ico", "svg", "heic", "heif", "raw",
    "cr2", "nef", "arw", "dng", "psd",
];
const DOCUMENT_EXTENSIONS: [&str; 24] = [
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "odt", "ods", "odp", "csv",
    "md", "epub", "djvu", "fb2", "log", "xml", "json", "html", "htm", "mht", "mhtml",
];
const AUDIO_EXTENSIONS: [&str; 14] = [
    "mp3", "wav", "flac", "aac", "ogg", "oga", "m4a", "wma", "opus", "ape", "aiff", "aif", "mid",
    "midi",
];
const ARCHIVE_EXTENSIONS: [&str; 14] = [
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "cab", "lz4", "zst", "tgz", "tbz2", "txz",
];
const PROGRAM_EXTENSIONS: [&str; 15] = [
    "exe", "msi", "bat", "cmd", "com", "ps1", "scr", "jar", "apk", "appx", "msix", "reg", "vbs",
    "wsf", "lnk",
];

/// Системные каталоги, внутри которых сортировка запрещена.
const SYSTEM_VACUUM_NAMES: [&str; 11] = [
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "appdata",
    "system32",
    "syswow64",
    "$recycle.bin",
    "system volume information",
    "recovery",
    "boot",
];

/// Имена каталогов игровых лаунчеров и установленных игр: такие папки
/// пропускаются целиком, даже если внутри нет характерных расширений.
const GAME_APP_MARKERS: [&str; 6] = [
    "steamlibrary",
    "steamapps",
    "epic games",
    "gog games",
    "ubisoft",
    "riot games",
];

/// Системные и служебные каталоги, которые обход пропускает сразу, не
/// заходя внутрь. Это дешёвая проверка по имени до любых обращений к диску.
const SYSTEM_SKIP_DIRS: [&str; 6] = [
    "$recycle.bin",
    "system volume information",
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
];

/// Расширение файла в нижнем регистре (без точки); пустая строка, если его нет.
pub fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

/// Смысловая категория по расширению (без точки).
pub fn semantic_category(extension: &str) -> &'static str {
    let ext = extension.to_ascii_lowercase();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        "Изображения"
    } else if DOCUMENT_EXTENSIONS.contains(&ext.as_str()) {
        "Документы"
    } else if crate::cli::is_supported_video_extension(&ext)
        || SUBTITLE_EXTENSIONS.contains(&ext.as_str())
    {
        "Видео"
    } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        "Аудио"
    } else if ARCHIVE_EXTENSIONS.contains(&ext.as_str()) {
        "Архивы"
    } else if PROGRAM_EXTENSIONS.contains(&ext.as_str()) {
        "Программы"
    } else {
        OTHER_CATEGORY
    }
}

/// Имя папки-категории для выбранного режима группировки.
pub fn category_for_extension(extension: &str, mode: SmartMode) -> String {
    match mode {
        SmartMode::SemanticCategories => semantic_category(extension).to_string(),
        SmartMode::Extensions => {
            if extension.is_empty() {
                "БЕЗ РАСШИРЕНИЯ".to_string()
            } else {
                extension.to_ascii_uppercase()
            }
        }
    }
}

fn name_lower(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_dev_marker_directory(path: &Path) -> bool {
    let name = name_lower(path);
    DEV_MARKERS.contains(&name.as_str())
}

/// Каталог игрового лаунчера/библиотеки игр (SteamLibrary, steamapps,
/// Epic Games, GOG Games, Ubisoft, Riot Games и их варианты с суффиксами).
fn is_game_or_launcher_directory(path: &Path) -> bool {
    let name = name_lower(path);
    GAME_APP_MARKERS
        .iter()
        .any(|marker| name == *marker || name.contains(marker))
}

/// Признаки установленной программы/игры: рядом лежат `.exe` и
/// `.dll`/`.pak`/`.dat`, либо есть папки `bin`/`data`/`*_data`.
fn looks_like_program_directory(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    let mut has_exe = false;
    let mut has_data = false;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if file_type.is_dir() {
            if name == "bin" || name == "data" || name.ends_with("_data") {
                has_data = true;
            }
            continue;
        }
        let extension = extension_lower(Path::new(&name));
        match extension.as_str() {
            "exe" => has_exe = true,
            "dll" | "pak" | "vpk" | "bin" | "dat" | "unity3d" | "asi" => has_data = true,
            _ => {}
        }
    }
    has_exe && has_data
}

/// Защищённая подпапка: маркер разработки или установленная программа/игра.
pub fn is_protected_dir(path: &Path) -> bool {
    is_dev_marker_directory(path)
        || is_game_or_launcher_directory(path)
        || looks_like_program_directory(path)
}

/// Имя каталога-спутника HTML-сохранения: `page_files` или `page.files`.
fn html_companion_stem(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with("_files") {
        Some(&name[..name.len() - "_files".len()])
    } else if lower.ends_with(".files") {
        Some(&name[..name.len() - ".files".len()])
    } else {
        None
    }
}

/// Папка-спутник HTML-сохранения `<имя>_files` / `<имя>.files` с соседним
/// `<имя>.html` или `<имя>.htm`.
fn is_html_companion_dir(path: &Path) -> bool {
    let name = name_lower(path);
    let Some(stem) = html_companion_stem(&name) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    parent.join(format!("{stem}.html")).is_file() || parent.join(format!("{stem}.htm")).is_file()
}

/// Уже отсортированная папка-категория (чтобы повторный проход её не трогал).
fn is_category_dir_name(name: &str, mode: SmartMode) -> bool {
    let lower = name.to_ascii_lowercase();
    match mode {
        SmartMode::SemanticCategories => SEMANTIC_CATEGORIES
            .iter()
            .any(|category| category.to_ascii_lowercase() == lower),
        SmartMode::Extensions => {
            !lower.is_empty()
                && lower
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && (IMAGE_EXTENSIONS.contains(&lower.as_str())
                    || DOCUMENT_EXTENSIONS.contains(&lower.as_str())
                    || AUDIO_EXTENSIONS.contains(&lower.as_str())
                    || ARCHIVE_EXTENSIONS.contains(&lower.as_str())
                    || PROGRAM_EXTENSIONS.contains(&lower.as_str())
                    || crate::cli::is_supported_video_extension(&lower)
                    || lower == "без расширения")
        }
    }
}

/// Жёсткий предохранитель выбранной папки: корни дисков, системные
/// каталоги, корень `C:\Users` и домашний каталог пользователя
/// (подпапки вроде Desktop/Downloads разрешены), а также сами папки
/// ПО/игр/проектов. Возвращает причину запрета.
pub fn vacuum_guard(root: &Path) -> Result<(), String> {
    if crate::config::is_drive_root(root) || root.parent().is_none() {
        return Err(
            "Сортировка запрещена на корне диска (C:\\, D:\\ и т. д.) — выберите конкретную папку."
                .to_string(),
        );
    }
    // C:\Users и C:\Users\<username> — целиком запрещены; вложенные
    // пользовательские папки (Desktop, Downloads, Documents) разрешены.
    if is_users_root_or_profile(root) {
        return Err(
            "Сортировка запрещена в корне C:\\Users или в домашнем каталоге пользователя — выберите конкретную папку вроде Desktop или Downloads."
                .to_string(),
        );
    }
    for component in root.components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        let name = part.to_string_lossy().to_ascii_lowercase();
        if SYSTEM_VACUUM_NAMES.contains(&name.as_str()) {
            return Err(format!(
                "Сортировка запрещена в системной директории «{name}». Выберите пользовательскую папку."
            ));
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile = PathBuf::from(profile);
        if same_directory(&profile, root) {
            return Err(
                "Сортировка запрещена в корне профиля пользователя — выберите конкретную папку."
                    .to_string(),
            );
        }
    }
    // Сама выбранная папка не должна быть установленной программой/игрой,
    // игровой библиотекой или каталогом проекта.
    if is_protected_dir(root) {
        return Err(
            "Папка похожа на установленную программу, игру или проект — сортировка запрещена, выберите папку с файлами для разбора."
                .to_string(),
        );
    }
    Ok(())
}

/// `true` для `C:\Users` (одноимённый корень) и `C:\Users\<username>`
/// (домашний каталог), но не для вложенных папок пользователя.
fn is_users_root_or_profile(root: &Path) -> bool {
    let mut parts: Vec<String> = Vec::new();
    for component in root.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {}
            std::path::Component::Normal(part) => {
                parts.push(part.to_string_lossy().to_ascii_lowercase());
            }
            _ => return false,
        }
    }
    parts.first().is_some_and(|first| first == "users") && parts.len() <= 2
}

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

/// Атрибуты файла/каталога Windows; вне Windows — 0.
fn file_attributes(path: &Path) -> u32 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(metadata) = fs::symlink_metadata(path) {
            return metadata.file_attributes();
        }
    }
    let _ = path;
    0
}

/// Скрытый или «только для чтения» элемент, который можно добрать повтором.
fn is_hidden_or_readonly(path: &Path) -> bool {
    file_attributes(path) & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY) != 0
}

fn has_system_attribute(path: &Path) -> bool {
    file_attributes(path) & FILE_ATTRIBUTE_SYSTEM != 0
}

/// Точка повторной обработки (симлинк, junction, mount point). Обход не
/// должен заходить в такие каталоги, иначе возможны циклы и выход за пределы
/// выбранной папки.
fn is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if let Ok(metadata) = fs::symlink_metadata(path) {
            return metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        }
    }
    let _ = path;
    false
}

/// Имя системного/служебного каталога, который нельзя обходить.
fn is_system_skip_dir(path: &Path) -> bool {
    let name = name_lower(path);
    SYSTEM_SKIP_DIRS.contains(&name.as_str()) || name == "appdata"
}

/// Каталог, скрытый для браузера папок и обхода: системный, служебный,
/// junction или маркер разработки. Пользовательские каталоги с атрибутами
/// HIDDEN/READONLY показываются: они не являются системными.
pub fn is_browsing_hidden_dir(path: &Path) -> bool {
    is_system_skip_dir(path)
        || is_dev_marker_directory(path)
        || is_reparse_point(path)
        || has_system_attribute(path)
}

/// Каталог, недоступный для показа в браузере папок по соображениям
/// безопасности: системный/служебный, junction, маркер разработки, папка
/// установленной программы/игры или каталог с атрибутом SYSTEM.
///
/// Обычные пользовательские скрытые папки (`FILE_ATTRIBUTE_HIDDEN` без
/// SYSTEM) показываются: скрытость сама по себе не делает папку системной.
pub fn is_browsing_blocked_dir(path: &Path) -> bool {
    is_system_skip_dir(path)
        || is_dev_marker_directory(path)
        || is_reparse_point(path)
        || has_system_attribute(path)
        || is_protected_dir(path)
}

/// Локальные диски (фиксированные, съёмные, RAM-диск) для плиток выбора.
#[cfg(windows)]
pub fn available_drives() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    // SAFETY: GetLogicalDrives не принимает аргументов и не владеет памятью.
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for index in 0..26_u32 {
        if mask & (1_u32 << index) == 0 {
            continue;
        }
        let letter = (b'A' + index as u8) as char;
        let root = format!("{letter}:\\");
        let wide: Vec<u16> = std::ffi::OsStr::new(&root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: указатель на NUL-терминированную UTF-16 строку валиден.
        let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
        // DRIVE_REMOVABLE = 2, DRIVE_FIXED = 3, DRIVE_RAMDISK = 6.
        if matches!(drive_type, 2 | 3 | 6) {
            drives.push(PathBuf::from(root));
        }
    }
    drives
}

#[cfg(not(windows))]
pub fn available_drives() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

/// Проверка занятости файла другим процессом через WinAPI (открытие на запись
/// без совместного доступа). Для файлов «только чтение» блокировкой не считается.
pub fn is_file_locked(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{
            CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: указатель на NUL-терминированную UTF-16 строку валиден на время вызова.
        let write_handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if write_handle != INVALID_HANDLE_VALUE {
            // SAFETY: дескриптор успешно открыт нами.
            unsafe { CloseHandle(write_handle) };
            return false;
        }
        // SAFETY: аналогичная проверка только для чтения.
        let read_handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if read_handle == INVALID_HANDLE_VALUE {
            return true;
        }
        // SAFETY: дескриптор успешно открыт нами.
        unsafe { CloseHandle(read_handle) };
        false
    }
    #[cfg(not(windows))]
    {
        OpenOptions::new().write(true).open(path).is_err()
    }
}

fn directory_size(path: &Path, cancel: Option<&AtomicBool>) -> u64 {
    WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !entry.file_type().is_symlink()
                && !is_reparse_point(entry.path())
                && !scan_cancelled(cancel)
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .take_while(|_| !scan_cancelled(cancel))
        .map(|metadata| metadata.len())
        .sum()
}

fn is_fresh_file(path: &Path, now: SystemTime, cooldown_minutes: u64) -> bool {
    if cooldown_minutes == 0 {
        return false;
    }
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    match now.duration_since(modified) {
        Ok(age) => age < std::time::Duration::from_secs(cooldown_minutes.saturating_mul(60)),
        Err(_) => true,
    }
}

/// Настройки «Умного сортировщика» на один проход.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmartOptions {
    pub depth: ScanDepth,
    pub min_files_threshold: usize,
    pub cooldown_minutes: u64,
    /// Обход скрытых и «только для чтения» пользовательских файлов/папок.
    /// Включён по умолчанию; системные каталоги исключаются всегда.
    pub include_hidden_and_readonly: bool,
    /// Раскладывать «Изображения» и «Видео» по локальной дате файла:
    /// `<Категория>\<YYYY>\<YYYY-MM>\<файл>`. По умолчанию выключено.
    pub organize_media_by_date: bool,
}

impl Default for SmartOptions {
    fn default() -> Self {
        Self {
            depth: ScanDepth::Vacuum,
            min_files_threshold: 3,
            cooldown_minutes: 20,
            include_hidden_and_readonly: true,
            organize_media_by_date: false,
        }
    }
}

/// Один запланированный к переносу файл (или папка-спутник HTML).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartItem {
    pub root: PathBuf,
    pub category: String,
    /// Общий номер неразлучной пары/связки; `None` — одиночный файл.
    #[serde(default)]
    pub bundle: Option<u32>,
    #[serde(default = "default_true")]
    pub selected: bool,
    pub source: PathBuf,
    pub destination: PathBuf,
    pub size: u64,
    #[serde(default)]
    pub is_dir: bool,
    /// В целевой папке уже есть идентичный файл — дубль предлагается удалить в корзину.
    #[serde(default)]
    pub duplicate_of: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

/// Результат Dry-Run-планирования «Умного сортировщика» (до любых изменений на диске).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SmartPlan {
    pub items: Vec<SmartItem>,
    pub scanned: u64,
    /// Сколько подпапок пропущено как проекты/программы.
    pub skipped_protected: u64,
    pub skipped_junk: u64,
    /// Сколько файлов/папок пропущено из-за атрибутов HIDDEN/READONLY,
    /// пока обход идёт без `include_hidden_and_readonly`.
    #[serde(default)]
    pub skipped_hidden_readonly: usize,
    pub skipped_locked: u64,
    pub skipped_cooldown: u64,
    pub skipped_duplicates: u64,
    pub protected_paths: Vec<PathBuf>,
    pub errors: Vec<String>,
    #[serde(default)]
    pub depth: ScanDepth,
    #[serde(default)]
    pub grouping: SmartMode,
}

impl SmartPlan {
    /// Учитывает неразлучные связки: если отмечен любой элемент связки,
    /// переносятся все её элементы.
    pub fn effective_selection(&self) -> Vec<bool> {
        let mut bundle_any: HashMap<u32, bool> = HashMap::new();
        for item in &self.items {
            if let Some(bundle) = item.bundle {
                let entry = bundle_any.entry(bundle).or_insert(false);
                *entry = *entry || (item.selected && item.duplicate_of.is_none());
            }
        }
        self.items
            .iter()
            .map(|item| match item.bundle {
                Some(bundle) => bundle_any.get(&bundle).copied().unwrap_or(false),
                None => item.selected,
            })
            .collect()
    }

    /// Файлы, которые будут реально перенесены (без дублей).
    pub fn selected_move_count(&self) -> usize {
        let selection = self.effective_selection();
        self.items
            .iter()
            .zip(selection)
            .filter(|(item, selected)| *selected && item.duplicate_of.is_none())
            .count()
    }

    /// Уникальные каталоги, которые будут созданы при переносе.
    pub fn planned_directories(&self) -> Vec<PathBuf> {
        let selection = self.effective_selection();
        let mut dirs: Vec<PathBuf> = Vec::new();
        for (item, selected) in self.items.iter().zip(selection) {
            if !selected || item.duplicate_of.is_some() {
                continue;
            }
            if let Some(parent) = item.destination.parent() {
                if !parent.exists() && !dirs.iter().any(|known| known == parent) {
                    dirs.push(parent.to_path_buf());
                }
            }
        }
        dirs
    }

    /// Ключи категорий (`root` + `category`) для дерева предпросмотра.
    pub fn category_keys(&self) -> Vec<(PathBuf, String)> {
        let mut keys: Vec<(PathBuf, String)> = Vec::new();
        for item in &self.items {
            let key = (item.root.clone(), item.category.clone());
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    pub fn set_category_selected(&mut self, root: &Path, category: &str, selected: bool) {
        for item in &mut self.items {
            if item.root == root && item.category == category {
                item.selected = selected;
            }
        }
    }

    pub fn category_selection(&self, root: &Path, category: &str) -> CategorySelection {
        let mut any = false;
        let mut all = true;
        for item in &self.items {
            if item.root == root && item.category == category {
                any = true;
                all &= item.selected;
            }
        }
        if !any {
            CategorySelection::None
        } else if all {
            CategorySelection::All
        } else {
            CategorySelection::Some
        }
    }

    pub fn set_bundle_selected(&mut self, root: &Path, bundle: u32, selected: bool) {
        for item in &mut self.items {
            if item.root == root && item.bundle == Some(bundle) {
                item.selected = selected;
            }
        }
    }

    /// Верхняя сводка Dry-Run.
    pub fn summary(&self) -> (usize, usize, u64) {
        (
            self.planned_directories().len(),
            self.selected_move_count(),
            self.skipped_protected,
        )
    }
}

/// Состояние галочки категории в дереве предпросмотра.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategorySelection {
    None,
    Some,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawKind {
    Single,
    Html,
    HtmlFiles,
    Video,
    Subtitle,
}

#[derive(Debug, Clone)]
struct RawItem {
    source: PathBuf,
    scope: PathBuf,
    category: String,
    size: u64,
    is_dir: bool,
    stem: String,
    extension: String,
    kind: RawKind,
    bundle: Option<u32>,
}

/// Список файлов в каталоге: нижний регистр имени → фактическое имя.
fn dir_name_map(directory: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            map.insert(
                entry.file_name().to_string_lossy().to_ascii_lowercase(),
                entry.file_name().to_string_lossy().into_owned(),
            );
        }
    }
    map
}

/// Планирует «Умную сортировку» источников без единой записи на диск (Dry-Run).
pub fn smart_sort_plan(
    sources: &[PathBuf],
    layout: SmartLayout,
    options: SmartOptions,
    cancel: Option<&AtomicBool>,
) -> SmartPlan {
    smart_sort_plan_with_progress(sources, layout, options, cancel, None)
}

fn scan_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Публикует текущий каталог обхода без блокировки фонового потока.
fn publish_current_dir(current_dir: Option<&Mutex<String>>, path: &Path) {
    let Some(slot) = current_dir else {
        return;
    };
    if let Ok(mut guard) = slot.try_lock() {
        let next = path.display().to_string();
        if *guard != next {
            *guard = next;
        }
    }
}

/// То же, что [`smart_sort_plan`], но дополнительно сообщает в `progress`
/// количество уже просмотренных файлов. UI читает счётчик в каждом кадре,
/// пока идёт построение Dry-Run плана.
pub fn smart_sort_plan_with_progress(
    sources: &[PathBuf],
    layout: SmartLayout,
    options: SmartOptions,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> SmartPlan {
    smart_sort_plan_with_progress_and_dir(sources, layout, options, cancel, progress, None)
}

/// Полная версия планировщика: дополнительно сообщает текущий каталог обхода
/// через разделяемую строку. Мьютекс обновляется только при смене каталога,
/// а UI читает его через `try_lock`, поэтому конкуренции за блокировку нет.
pub fn smart_sort_plan_with_progress_and_dir(
    sources: &[PathBuf],
    layout: SmartLayout,
    options: SmartOptions,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    current_dir: Option<&Mutex<String>>,
) -> SmartPlan {
    let mut plan = SmartPlan {
        depth: options.depth,
        grouping: layout.mode,
        ..Default::default()
    };
    if !layout.mode.is_smart() {
        return plan;
    }
    let now = SystemTime::now();
    let mut next_bundle = 0_u32;
    for source in sources {
        if scan_cancelled(cancel) {
            break;
        }
        if options.depth == ScanDepth::Flatten {
            plan_flatten_root(
                &mut plan,
                source,
                options,
                now,
                cancel,
                progress,
                current_dir,
            );
        } else {
            plan_root(
                &mut plan,
                source,
                layout.mode,
                options,
                now,
                &mut next_bundle,
                cancel,
                progress,
                current_dir,
            );
        }
    }
    plan.items.sort_by(|left, right| {
        left.root
            .cmp(&right.root)
            .then_with(|| left.category.cmp(&right.category))
            .then_with(|| left.destination.cmp(&right.destination))
    });
    plan
}

#[allow(clippy::too_many_arguments)]
fn plan_flatten_root(
    plan: &mut SmartPlan,
    source: &Path,
    options: SmartOptions,
    now: SystemTime,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    current_dir: Option<&Mutex<String>>,
) {
    if !source.is_dir() {
        plan.errors
            .push(format!("источник не найден: {}", source.display()));
        return;
    }
    if crate::config::is_drive_root(source) || source.parent().is_none() {
        plan.errors.push(
            "Выравнивание корня диска целиком запрещено — выберите конкретную папку.".to_string(),
        );
        return;
    }
    if let Err(reason) = vacuum_guard(source) {
        plan.errors.push(reason);
        return;
    }
    let root = normalize_destination_root(source);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut filter_errors = 0_u64;
    let protected_counter = std::cell::Cell::new(0_u64);
    let protected_list = std::cell::RefCell::new(Vec::<PathBuf>::new());
    let hidden_readonly_counter = std::cell::Cell::new(0_usize);
    // «Достать всё наверх» не откладывает свежие файлы: буфер свежести
    // отключён, но системные, заблокированные и служебные файлы по-прежнему
    // защищены общими предохранителями.
    let mut flatten_options = options;
    flatten_options.cooldown_minutes = 0;
    let walker = WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if scan_cancelled(cancel) {
                return false;
            }
            let path = entry.path();
            if entry.file_type().is_symlink() {
                return false;
            }
            if entry.file_type().is_dir() {
                if is_reparse_point(path) || is_system_skip_dir(path) {
                    return false;
                }
                if is_protected_dir(path) {
                    protected_counter.set(protected_counter.get() + 1);
                    protected_list.borrow_mut().push(path.to_path_buf());
                    return false;
                }
                if has_system_attribute(path) {
                    return false;
                }
                if !options.include_hidden_and_readonly && is_hidden_or_readonly(path) {
                    hidden_readonly_counter.set(hidden_readonly_counter.get() + 1);
                    return false;
                }
            }
            true
        });
    for entry in walker {
        if scan_cancelled(cancel) {
            return;
        }
        match entry {
            Ok(entry) => {
                if entry.file_type().is_dir() {
                    publish_current_dir(current_dir, entry.path());
                    continue;
                }
                if !entry.file_type().is_file() {
                    continue;
                }
                // Файлы, уже лежащие в корне, остаются на месте.
                if entry.depth() <= 1 {
                    continue;
                }
                if let Some(counter) = progress {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let path = entry.path();
                let Ok(metadata) = fs::metadata(path) else {
                    continue;
                };
                let lower = name_lower(path);
                if passes_file_filters(plan, path, &metadata, flatten_options, now, &lower) {
                    files.push(path.to_path_buf());
                }
            }
            Err(_) => filter_errors += 1,
        }
    }
    if scan_cancelled(cancel) {
        return;
    }
    plan.skipped_protected += protected_counter.get();
    plan.skipped_hidden_readonly += hidden_readonly_counter.get();
    plan.protected_paths.extend(protected_list.into_inner());
    plan.errors
        .push_matches_or_add(filter_errors, "ошибок обхода");
    files.sort_by(|left, right| {
        name_lower(left)
            .cmp(&name_lower(right))
            .then_with(|| left.cmp(right))
    });
    let mut occupied: HashSet<String> = HashSet::new();
    for file in files {
        if scan_cancelled(cancel) {
            return;
        }
        let Ok(metadata) = fs::metadata(&file) else {
            continue;
        };
        let original = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut index = 0_u32;
        let selected_name = loop {
            let name = suffixed_name(&original, index);
            let destination = root.join(&name);
            let key = destination.to_string_lossy().to_ascii_lowercase();
            if !occupied.contains(&key) && !destination.exists() {
                break name;
            }
            index += 1;
            if index > 100_000 {
                plan.errors
                    .push(format!("не удалось подобрать имя для {}", file.display()));
                break suffixed_name(&original, 0);
            }
        };
        let destination = root.join(&selected_name);
        occupied.insert(destination.to_string_lossy().to_ascii_lowercase());
        plan.scanned += 1;
        plan.items.push(SmartItem {
            root: root.clone(),
            category: "В корень папки".to_string(),
            bundle: None,
            selected: true,
            source: file,
            destination,
            size: metadata.len(),
            is_dir: false,
            duplicate_of: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_root(
    plan: &mut SmartPlan,
    source: &Path,
    mode: SmartMode,
    options: SmartOptions,
    now: SystemTime,
    next_bundle: &mut u32,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    current_dir: Option<&Mutex<String>>,
) {
    if !source.is_dir() {
        plan.errors
            .push(format!("источник не найден: {}", source.display()));
        return;
    }
    if crate::config::is_drive_root(source) || source.parent().is_none() {
        plan.errors.push(
            "Сортировка корня диска целиком запрещена — откройте диск в браузере папок и выберите конкретную папку."
                .to_string(),
        );
        return;
    }
    // Жёсткий предохранитель действует для любого режима: и «Пылесос»,
    // и точечная сортировка, и локальная рекурсия не должны запускаться на
    // корнях дисков, системных/пользовательских корнях и папках ПО/игр.
    if let Err(reason) = vacuum_guard(source) {
        plan.errors.push(reason);
        return;
    }
    let mut raw: Vec<RawItem> = Vec::new();
    // Назначение всегда строим от обычного пути без `\\?\`: вербатимный
    // префикс ломает часть Win32-вызовов и сравнение путей.
    let root = normalize_destination_root(source);

    // Собираем каталоги-области (scope), в которых будут создаваться категории.
    let mut scopes: Vec<PathBuf> = Vec::new();
    let walker = WalkDir::new(source).follow_links(false).into_iter();
    let mut filter_errors = 0_u64;
    let protected_counter = std::cell::Cell::new(0_u64);
    let protected_list = std::cell::RefCell::new(Vec::<PathBuf>::new());
    let hidden_readonly_counter = std::cell::Cell::new(0_usize);
    let walker = walker.filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        if scan_cancelled(cancel) {
            return false;
        }
        let path = entry.path();
        if entry.file_type().is_symlink() {
            return false;
        }
        if entry.file_type().is_dir() {
            // Системные/служебные каталоги и junction/reparse-point не
            // обходим никогда: обход не должен выходить за пределы выбранной
            // папки и зацикливаться, даже с включёнными скрытыми элементами.
            if is_reparse_point(path) || is_system_skip_dir(path) {
                return false;
            }
            if options.depth == ScanDepth::TopLevel {
                return false;
            }
            let name = name_lower(path);
            if is_category_dir_name(&name, mode) || is_html_companion_dir(path) {
                return false;
            }
            if is_protected_dir(path) {
                protected_counter.set(protected_counter.get() + 1);
                protected_list.borrow_mut().push(path.to_path_buf());
                return false;
            }
            // Каталоги с системным атрибутом не обходим даже при повторе.
            if has_system_attribute(path) {
                return false;
            }
            // Скрытый/read-only каталог — именно та причина пропуска, которую
            // устраняет повтор с include_hidden_and_readonly.
            if !options.include_hidden_and_readonly && is_hidden_or_readonly(path) {
                hidden_readonly_counter.set(hidden_readonly_counter.get() + 1);
                return false;
            }
        }
        true
    });
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in walker {
        if scan_cancelled(cancel) {
            return;
        }
        match entry {
            Ok(entry) => {
                if entry.file_type().is_dir() {
                    publish_current_dir(current_dir, entry.path());
                    if entry.depth() == 0 || options.depth == ScanDepth::LocalRecursive {
                        scopes.push(entry.path().to_path_buf());
                    }
                } else if entry.file_type().is_file() {
                    if let Some(counter) = progress {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    let path = entry.path();
                    let Ok(metadata) = fs::metadata(path) else {
                        continue;
                    };
                    let lower = name_lower(path);
                    if passes_file_filters(plan, path, &metadata, options, now, &lower) {
                        files.push(path.to_path_buf());
                    }
                }
            }
            Err(_) => filter_errors += 1,
        }
    }
    if scan_cancelled(cancel) {
        return;
    }
    plan.skipped_protected += protected_counter.get();
    plan.skipped_hidden_readonly += hidden_readonly_counter.get();
    plan.protected_paths.extend(protected_list.into_inner());
    plan.errors
        .push_matches_or_add(filter_errors, "ошибок обхода");
    if matches!(options.depth, ScanDepth::TopLevel | ScanDepth::Vacuum) {
        scopes = vec![root.clone()];
    }
    scopes.sort();
    scopes.dedup();

    // Группируем файлы по родительским каталогам один раз: раньше каждая
    // область заново фильтровала весь список, что на больших деревьях давало
    // квадратичную сложность.
    let files_by_parent: HashMap<PathBuf, Vec<&PathBuf>> = if options.depth == ScanDepth::Vacuum {
        HashMap::new()
    } else {
        let mut map: HashMap<PathBuf, Vec<&PathBuf>> = HashMap::new();
        for file in &files {
            if let Some(parent) = file.parent() {
                map.entry(parent.to_path_buf()).or_default().push(file);
            }
        }
        map
    };

    // Группируем файлы по областям и формируем неразлучные связки.
    for scope in &scopes {
        if scan_cancelled(cancel) {
            return;
        }
        let scope_files: Vec<&PathBuf> = if options.depth == ScanDepth::Vacuum {
            files.iter().collect()
        } else {
            files_by_parent.get(scope).cloned().unwrap_or_default()
        };
        if scope_files.is_empty() {
            continue;
        }
        let mut consumed: HashSet<String> = HashSet::new();
        let lower_name = |path: &Path| name_lower(path);
        // Ключ — полный путь, а не только имя: в «Пылесосе» одноимённые
        // файлы из разных подпапок должны обрабатываться независимо.
        let path_key = |path: &Path| path.to_string_lossy().to_ascii_lowercase();

        // 1) HTML + <имя>_files / <имя>.files.
        for file in &scope_files {
            if scan_cancelled(cancel) {
                return;
            }
            let lower = lower_name(file);
            let Some(file_stem) = lower
                .strip_suffix(".html")
                .or_else(|| lower.strip_suffix(".htm"))
            else {
                continue;
            };
            // В «Пылесосе» файлы собираются из вложенных папок, поэтому
            // спутник ищем рядом с конкретным HTML-файлом, а не в корне.
            let file_parent = file.parent().unwrap_or(scope);
            let names = dir_name_map(file_parent);
            let companion = ["_files", ".files"].into_iter().find_map(|suffix| {
                let key = format!("{file_stem}{suffix}");
                names
                    .get(&key)
                    .cloned()
                    .filter(|actual| file_parent.join(actual).is_dir())
            });
            let Some(actual_dir) = companion else {
                continue;
            };
            let file_key = path_key(file);
            let directory = file_parent.join(&actual_dir);
            let directory_key = path_key(&directory);
            if consumed.contains(&file_key) || consumed.contains(&directory_key) {
                continue;
            }
            let base = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(metadata) = fs::metadata(file) else {
                continue;
            };
            let ext = extension_lower(file);
            consumed.insert(file_key);
            consumed.insert(directory_key);
            let bundle = *next_bundle;
            *next_bundle += 1;
            plan.scanned += 1;
            let category = category_for_extension(&ext, mode);
            raw.push(RawItem {
                source: (*file).clone(),
                scope: scope.clone(),
                category: category.clone(),
                size: metadata.len(),
                is_dir: false,
                stem: base.clone(),
                extension: ext,
                kind: RawKind::Html,
                bundle: Some(bundle),
            });
            raw.push(RawItem {
                source: directory.clone(),
                scope: scope.clone(),
                category,
                size: directory_size(&directory, cancel),
                is_dir: true,
                stem: base,
                extension: String::new(),
                kind: RawKind::HtmlFiles,
                bundle: Some(bundle),
            });
        }

        // 2) Видео + одноимённые субтитры.
        for file in &scope_files {
            if scan_cancelled(cancel) {
                return;
            }
            if consumed.contains(&path_key(file)) {
                continue;
            }
            let ext = extension_lower(file);
            if !crate::cli::is_supported_video_extension(&ext) {
                continue;
            }
            let stem = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stem_lower = stem.to_ascii_lowercase();
            let mut subtitles: Vec<(PathBuf, String)> = Vec::new();
            for candidate in &scope_files {
                if scan_cancelled(cancel) {
                    return;
                }
                if consumed.contains(&path_key(candidate)) {
                    continue;
                }
                if candidate.parent() != file.parent() {
                    continue;
                }
                let candidate_ext = extension_lower(candidate);
                if !SUBTITLE_EXTENSIONS.contains(&candidate_ext.as_str()) {
                    continue;
                }
                let candidate_stem = candidate
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if candidate_stem == stem_lower {
                    subtitles.push(((*candidate).clone(), candidate_ext));
                }
            }

            let Ok(video_meta) = fs::metadata(file) else {
                continue;
            };
            let bundle_id = if subtitles.is_empty() {
                None
            } else {
                let id = *next_bundle;
                *next_bundle += 1;
                Some(id)
            };
            consumed.insert(path_key(file));
            plan.scanned += 1;
            let category = category_for_extension(&ext, mode);
            raw.push(RawItem {
                source: (*file).clone(),
                scope: scope.clone(),
                category: category.clone(),
                size: video_meta.len(),
                is_dir: false,
                stem: stem.clone(),
                extension: ext,
                kind: if bundle_id.is_some() {
                    RawKind::Video
                } else {
                    RawKind::Single
                },
                bundle: bundle_id,
            });
            for (subtitle, subtitle_ext) in subtitles {
                if scan_cancelled(cancel) {
                    return;
                }
                let Ok(meta) = fs::metadata(&subtitle) else {
                    continue;
                };
                consumed.insert(path_key(&subtitle));
                plan.scanned += 1;
                raw.push(RawItem {
                    source: subtitle,
                    scope: scope.clone(),
                    category: category.clone(),
                    size: meta.len(),
                    is_dir: false,
                    stem: stem.clone(),
                    extension: subtitle_ext,
                    kind: RawKind::Subtitle,
                    bundle: bundle_id,
                });
            }
        }

        // 3) Остальные файлы — одиночные.
        for file in &scope_files {
            if scan_cancelled(cancel) {
                return;
            }
            let key = path_key(file);
            if consumed.contains(&key) {
                continue;
            }
            let Ok(meta) = fs::metadata(file) else {
                continue;
            };
            consumed.insert(key);
            plan.scanned += 1;
            let ext = extension_lower(file);
            let stem = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            raw.push(RawItem {
                source: (*file).clone(),
                scope: scope.clone(),
                category: category_for_extension(&ext, mode),
                size: meta.len(),
                is_dir: false,
                stem,
                extension: ext,
                kind: RawKind::Single,
                bundle: None,
            });
        }
    }

    // Порог срабатывания: категория с числом файлов < N отправляется в «Прочее».
    let threshold = options.min_files_threshold.max(1);
    if threshold > 1 {
        let mut counts: HashMap<(PathBuf, String), usize> = HashMap::new();
        for item in &raw {
            if !item.is_dir {
                let key = if mode == SmartMode::SemanticCategories {
                    (root.clone(), item.category.clone())
                } else {
                    (item.scope.clone(), item.category.clone())
                };
                *counts.entry(key).or_insert(0) += 1;
            }
        }
        for item in &mut raw {
            let key = if mode == SmartMode::SemanticCategories {
                (root.clone(), item.category.clone())
            } else {
                (item.scope.clone(), item.category.clone())
            };
            if item.category != OTHER_CATEGORY && counts.get(&key).copied().unwrap_or(0) < threshold
            {
                item.category = OTHER_CATEGORY.to_string();
            }
        }
    }

    // Уникальные назначения с разрешением конфликтов через BLAKE3/суффикс.
    let mut occupied: HashSet<String> = HashSet::new();
    let mut index = 0;
    while index < raw.len() {
        if scan_cancelled(cancel) {
            return;
        }
        let bundle = raw[index].bundle;
        let end = if bundle.is_some() {
            raw[index..]
                .iter()
                .position(|item| item.bundle != bundle)
                .map(|offset| index + offset)
                .unwrap_or(raw.len())
        } else {
            index + 1
        };
        let group = &raw[index..end];
        // Смысловые категории всегда лежат плоско и непосредственно в выбранной
        // папке: никаких вложенных категорий, дат, исполнителей или обёрток.
        // Режим «Строго по расширениям» сохраняет прежнюю локальную раскладку.
        let mut destination_dir = match (mode, options.depth) {
            (SmartMode::SemanticCategories, _) => root.join(&raw[index].category),
            (SmartMode::Extensions, ScanDepth::LocalRecursive) => {
                normalize_destination_root(&raw[index].scope).join(&raw[index].category)
            }
            (SmartMode::Extensions, _) => root.join(&raw[index].category),
        };
        // Медиа-категории можно дополнительно разложить по локальной дате
        // изменения файла: Изображения\2026\2026-12\photo.jpg.
        if options.organize_media_by_date
            && mode == SmartMode::SemanticCategories
            && matches!(raw[index].category.as_str(), "Изображения" | "Видео")
        {
            if let Some((year, month)) = local_file_year_month(&raw[index].source) {
                destination_dir = destination_dir.join(year).join(month);
            }
        }
        let base_stem = raw[index].stem.clone();
        let mut suffix = 0_u32;
        let mut duplicate_of: Option<PathBuf> = None;
        let names: Vec<String> = loop {
            if scan_cancelled(cancel) {
                return;
            }
            let candidate_names: Vec<String> = group
                .iter()
                .map(|item| match item.kind {
                    RawKind::Single => suffixed_name(
                        &item
                            .source
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        suffix,
                    ),
                    RawKind::Html => format!("{}{}.html", base_stem, suffix_tag(suffix)),
                    RawKind::HtmlFiles => {
                        let dot_style = item.source.file_name().is_some_and(|name| {
                            name.to_string_lossy()
                                .to_ascii_lowercase()
                                .ends_with(".files")
                        });
                        let tag = suffix_tag(suffix);
                        if dot_style {
                            format!("{base_stem}{tag}.files")
                        } else {
                            format!("{base_stem}{tag}_files")
                        }
                    }
                    RawKind::Video | RawKind::Subtitle => {
                        format!("{}{}.{}", base_stem, suffix_tag(suffix), item.extension)
                    }
                })
                .collect();
            let busy = candidate_names.iter().any(|name| {
                let key = destination_dir
                    .join(name)
                    .to_string_lossy()
                    .to_ascii_lowercase();
                occupied.contains(&key) || destination_dir.join(name).exists()
            });
            if !busy {
                break candidate_names;
            }
            // Одиночный файл: если совпадает размер и BLAKE3 — это дубль.
            if scan_cancelled(cancel) {
                return;
            }
            if group.len() == 1 && !group[0].is_dir {
                let destination = destination_dir.join(&candidate_names[0]);
                if destination.exists() {
                    match files_identical_cancellable(&group[0].source, &destination, cancel) {
                        Ok(Some(true)) => {
                            duplicate_of = Some(destination);
                            break candidate_names;
                        }
                        Ok(_) => {}
                        Err(_) => {}
                    }
                    if scan_cancelled(cancel) {
                        return;
                    }
                }
            }
            suffix += 1;
            if suffix > 100_000 {
                plan.errors.push(format!(
                    "не удалось подобрать свободное имя для {}",
                    group[0].source.display()
                ));
                break candidate_names;
            }
        };
        if duplicate_of.is_some() {
            plan.skipped_duplicates += 1;
        }
        for (offset, item) in group.iter().enumerate() {
            let destination = destination_dir.join(&names[offset]);
            if duplicate_of.is_none() {
                occupied.insert(destination.to_string_lossy().to_ascii_lowercase());
            }
            plan.items.push(SmartItem {
                root: root.clone(),
                category: item.category.clone(),
                bundle: item.bundle,
                selected: true,
                source: item.source.clone(),
                destination: destination.clone(),
                size: item.size,
                is_dir: item.is_dir,
                duplicate_of: duplicate_of.clone(),
            });
        }
        index = end;
    }
}

fn suffix_tag(suffix: u32) -> String {
    if suffix == 0 {
        String::new()
    } else {
        format!(" ({suffix})")
    }
}

/// Локальные год и месяц изменения файла в форматах `YYYY` и `YYYY-MM`.
fn local_file_year_month(path: &Path) -> Option<(String, String)> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let local: chrono::DateTime<chrono::Local> = modified.into();
    Some((
        local.format("%Y").to_string(),
        local.format("%Y-%m").to_string(),
    ))
}

/// Общие фильтры целостности. Возвращает `true`, если файл можно планировать.
fn passes_file_filters(
    plan: &mut SmartPlan,
    path: &Path,
    metadata: &fs::Metadata,
    options: SmartOptions,
    now: SystemTime,
    lower_name: &str,
) -> bool {
    if JUNK_FILES.contains(&lower_name) {
        plan.skipped_junk += 1;
        return false;
    }
    let extension = extension_lower(path);
    if PARTIAL_EXTENSIONS.contains(&extension.as_str()) {
        plan.skipped_junk += 1;
        return false;
    }
    if metadata.len() == 0 {
        plan.skipped_junk += 1;
        return false;
    }
    if has_system_attribute(path) {
        plan.skipped_junk += 1;
        return false;
    }
    if is_file_locked(path) {
        plan.skipped_locked += 1;
        return false;
    }
    if is_fresh_file(path, now, options.cooldown_minutes) {
        plan.skipped_cooldown += 1;
        return false;
    }
    // Проверяем скрытость/read-only последней: если файл всё равно не прошёл
    // бы по другой причине, повтор с включёнными скрытыми элементами его не
    // доберёт, и баннер не должен его учитывать.
    if !options.include_hidden_and_readonly && is_hidden_or_readonly(path) {
        plan.skipped_hidden_readonly += 1;
        return false;
    }
    true
}

/// Удобный small helper, чтобы не раздувать основной цикл.
trait ErrorCountExt {
    fn push_matches_or_add(&mut self, count: u64, label: &str);
}

impl ErrorCountExt for Vec<String> {
    fn push_matches_or_add(&mut self, count: u64, label: &str) {
        if count > 0 {
            self.push(format!("{label}: {count}"));
        }
    }
}

fn child_directories(path: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                directories.push(entry.path());
            }
        }
    }
    directories
}

/// Есть ли в каталоге непосредственные элементы с атрибутами HIDDEN/READONLY.
/// Такой каталог нельзя считать пустым и удалять при уборке подпапок.
fn has_hidden_or_readonly_children(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| is_hidden_or_readonly(&entry.path()))
    })
}

/// Удаляет пустые подпапки снизу вверх (сам корень и папки-категории не трогает).
fn vacuum_remove_empty_dirs(root: &Path, keep: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut directories: Vec<(usize, PathBuf)> = WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || (!entry.file_type().is_symlink()
                    && !(entry.file_type().is_dir() && is_protected_dir(entry.path())))
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_dir())
        .map(|entry| (entry.depth(), entry.path().to_path_buf()))
        .collect();
    directories.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    let mut removed = Vec::new();
    for (_, directory) in directories {
        let key = directory.to_string_lossy().to_ascii_lowercase();
        if keep
            .iter()
            .any(|path| path.to_string_lossy().to_ascii_lowercase() == key)
        {
            continue;
        }
        if is_protected_dir(&directory) {
            continue;
        }
        if child_directories(&directory).is_empty()
            && fs::read_dir(&directory).is_ok_and(|mut entries| entries.next().is_none())
            && !has_hidden_or_readonly_children(&directory)
        {
            // Каталог мог остаться с атрибутом «только для чтения» — снимаем
            // его, иначе Windows может отклонить удаление пустой подпапки.
            let _ = clear_readonly_for_removal(&directory);
            if fs::remove_dir(&directory).is_ok() {
                removed.push(directory);
            }
        }
    }
    removed
}

/// Расширенная запись Undo-журнала: файлы + созданные каталоги + удалённые
/// «Пылесосом» пустые подпапки. Сериализуется в JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SortTransaction {
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub moved_files: Vec<MoveRecord>,
    #[serde(default)]
    pub created_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub removed_empty_dirs: Vec<PathBuf>,
}

/// Итог одного переноса «Умного сортировщика».
#[derive(Debug, Clone, Default)]
pub struct SmartMoveOutcome {
    pub transaction: SortTransaction,
    pub moved: usize,
    pub duplicates: Vec<(PathBuf, PathBuf)>,
    pub renamed: u64,
    pub skipped_unselected: usize,
    pub errors: Vec<String>,
}

/// Выполняет выбранные в Dry-Run элементы: переносит файлы/связки, разрешает
/// конфликты, создаёт категории и (для «Пылесоса») удаляет опустевшие подпапки.
pub fn execute_smart_plan(plan: &SmartPlan) -> SmartMoveOutcome {
    let mut outcome = SmartMoveOutcome::default();
    let selection = plan.effective_selection();
    let mut skip_dirs: HashSet<PathBuf> = HashSet::new();
    let mut failed_dirs: HashSet<PathBuf> = HashSet::new();
    let mut prepared_roots: HashSet<PathBuf> = HashSet::new();
    for item in &plan.items {
        if let Some(parent) = item.destination.parent() {
            skip_dirs.insert(parent.to_path_buf());
        }
        // Явно снимаем Read-Only с целевого корня (target_root) до создания
        // категорий: на Windows каталог с таким атрибутом может давать
        // Access Denied при создании в него новых элементов.
        if prepared_roots.insert(item.root.clone()) {
            let _ = clear_readonly_for_removal(&item.root);
        }
    }
    let mut destination_occupied: HashSet<String> = HashSet::new();
    for (item, selected) in plan.items.iter().zip(selection.iter().copied()) {
        if !selected {
            outcome.skipped_unselected += 1;
            continue;
        }
        if let Some(existing) = &item.duplicate_of {
            outcome
                .duplicates
                .push((item.source.clone(), existing.clone()));
            continue;
        }
        if !item.source.exists() {
            outcome
                .errors
                .push(format!("файл не найден: {}", item.source.display()));
            continue;
        }
        let Some(parent) = item.destination.parent() else {
            outcome.errors.push(format!(
                "некорректное назначение: {}",
                item.destination.display()
            ));
            continue;
        };
        if failed_dirs.contains(parent) {
            // Причина уже записана один раз для этого каталога категории:
            // не размножаем одну и ту же ошибку на сотни файлов.
            continue;
        }
        if let Err(error) = create_dir_all_tracked(parent, &mut outcome.transaction.created_dirs) {
            if failed_dirs.insert(parent.to_path_buf()) {
                outcome
                    .errors
                    .push(format!("[шаг: create_dir] {}: {error}", parent.display()));
            }
            continue;
        }
        let original_name = item
            .destination
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut index = 0_u32;
        let mut placed = false;
        while index <= 100_000 {
            let name = suffixed_name(&original_name, index);
            let destination = parent.join(&name);
            let key = destination.to_string_lossy().to_ascii_lowercase();
            if destination.exists() || destination_occupied.contains(&key) {
                if index == 0
                    && !item.is_dir
                    && destination.is_file()
                    && files_identical(&item.source, &destination).unwrap_or(false)
                {
                    outcome.duplicates.push((item.source.clone(), destination));
                    break;
                }
                index += 1;
                continue;
            }
            // Папки-спутники HTML нельзя копировать через fs::copy: для них
            // нужен отдельный directory-fallback.
            let moved = if item.is_dir {
                move_directory_no_overwrite(&item.source, &destination)
            } else {
                move_file_no_overwrite(&item.source, &destination)
            };
            match moved {
                Ok(()) => {
                    destination_occupied.insert(key);
                    if index > 0 {
                        outcome.renamed += 1;
                    }
                    outcome.transaction.moved_files.push(MoveRecord {
                        source: item.source.clone(),
                        destination,
                    });
                    placed = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    index += 1;
                }
                Err(error) => {
                    outcome.errors.push(format!(
                        "[шаг: move_file] {} -> {}: {error}",
                        item.source.display(),
                        destination.display()
                    ));
                    break;
                }
            }
        }
        if !placed && index > 100_000 {
            outcome.errors.push(format!(
                "не удалось подобрать свободное имя для {}",
                item.source.display()
            ));
        }
    }
    if matches!(plan.depth, ScanDepth::Vacuum | ScanDepth::Flatten) {
        let roots: HashSet<PathBuf> = plan.items.iter().map(|item| item.root.clone()).collect();
        for root in roots {
            let removed = vacuum_remove_empty_dirs(&root, &skip_dirs);
            outcome.transaction.removed_empty_dirs.extend(removed);
        }
    }
    outcome.moved = outcome.transaction.moved_files.len();
    outcome.transaction.timestamp = chrono::Local::now().to_rfc3339();
    outcome.transaction.label = if plan.depth == ScanDepth::Flatten {
        "Умная сортировка: выровнять папку".to_string()
    } else {
        match plan.grouping {
            SmartMode::SemanticCategories => "Умная сортировка: смысловые категории".to_string(),
            SmartMode::Extensions => "Умная сортировка: расширения".to_string(),
        }
    };
    outcome
}

/// Итог отката одной JSON-транзакции.
#[derive(Debug, Clone, Default)]
pub struct TransactionUndoOutcome {
    pub restored: usize,
    pub removed_created_dirs: usize,
    pub restored_dirs: usize,
    pub errors: Vec<String>,
    pub failed_records: Vec<MoveRecord>,
}

/// Полный откат транзакции: файлы обратно, созданные каталоги удаляются
/// (только если пусты), удалённые «Пылесосом» подпапки восстанавливаются.
pub fn undo_transaction(transaction: &SortTransaction) -> TransactionUndoOutcome {
    let mut outcome = TransactionUndoOutcome::default();
    let missing_before: Vec<PathBuf> = transaction
        .removed_empty_dirs
        .iter()
        .filter(|directory| !directory.exists())
        .cloned()
        .collect();
    let moved = undo_moves(&transaction.moved_files);
    outcome.restored = moved.restored;
    outcome.errors = moved.errors;
    outcome.failed_records = moved.failed_records;

    let mut created = transaction.created_dirs.clone();
    created.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });
    for directory in created {
        if directory.is_dir()
            && fs::read_dir(&directory).is_ok_and(|mut entries| entries.next().is_none())
            && !has_hidden_or_readonly_children(&directory)
            && fs::remove_dir(&directory).is_ok()
        {
            outcome.removed_created_dirs += 1;
        }
    }

    let mut removed = transaction.removed_empty_dirs.clone();
    removed.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    for directory in removed {
        if directory.exists() {
            continue;
        }
        match fs::create_dir_all(&directory) {
            Ok(()) => outcome.restored_dirs += 1,
            Err(error) => outcome
                .errors
                .push(format!("{}: {error}", directory.display())),
        }
    }
    outcome.restored_dirs = missing_before
        .iter()
        .filter(|directory| directory.is_dir())
        .count();
    outcome
}

/// Каталог расширенного Undo-журнала рядом с `config.json`
/// (`./void_cleaner_data/` в портативном режиме).
pub fn undo_journal_dir() -> PathBuf {
    crate::config::config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("void_cleaner_data")
}

/// Путь к JSON-журналу транзакций сортировки.
pub fn undo_journal_path() -> PathBuf {
    undo_journal_dir().join("undo_journal.json")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct UndoJournalFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    transactions: Vec<SortTransaction>,
}

/// Читает журнал (устойчиво к пустому/битому файлу и к старому формату-массиву).
pub fn load_undo_journal(path: &Path) -> Vec<SortTransaction> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(file) = serde_json::from_str::<UndoJournalFile>(text) {
        return file.transactions;
    }
    serde_json::from_str::<Vec<SortTransaction>>(text).unwrap_or_default()
}

/// Атомарная запись журнала (через временный файл рядом).
pub fn save_undo_journal(path: &Path, transactions: &[SortTransaction]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = UndoJournalFile {
        version: 1,
        transactions: transactions.to_vec(),
    };
    let json = serde_json::to_string_pretty(&file)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, json)?;
    fs::rename(&temporary, path).or_else(|_| {
        let _ = fs::remove_file(&temporary);
        fs::write(path, b"")
    })?;
    Ok(())
}

/// Добавляет транзакцию в журнал (храним последние 30).
pub fn record_undo_transaction_at(path: &Path, transaction: &SortTransaction) -> io::Result<()> {
    let mut transactions = load_undo_journal(path);
    transactions.push(transaction.clone());
    if transactions.len() > 30 {
        let excess = transactions.len() - 30;
        transactions.drain(0..excess);
    }
    save_undo_journal(path, &transactions)
}

/// Добавляет транзакцию в активный журнал.
pub fn record_undo_transaction(transaction: &SortTransaction) -> io::Result<()> {
    record_undo_transaction_at(&undo_journal_path(), transaction)
}

/// Есть ли что отменять в журнале.
pub fn has_undo_journal(path: &Path) -> bool {
    !load_undo_journal(path).is_empty()
}

/// Итог отката последней транзакции из журнала.
#[derive(Debug, Clone, Default)]
pub struct JournalUndoOutcome {
    pub had_transaction: bool,
    pub outcome: TransactionUndoOutcome,
    pub remaining_transactions: usize,
}

/// Откатывает последнюю транзакцию журнала. Неудачные переносы остаются
/// в журнале для повторной попытки; успешная транзакция удаляется.
pub fn undo_last_transaction_at(path: &Path) -> JournalUndoOutcome {
    let mut transactions = load_undo_journal(path);
    let Some(transaction) = transactions.pop() else {
        return JournalUndoOutcome::default();
    };
    let outcome = undo_transaction(&transaction);
    if outcome.failed_records.is_empty() && outcome.errors.is_empty() {
        let _ = save_undo_journal(path, &transactions);
    } else {
        let mut retry = transaction;
        retry.moved_files = outcome.failed_records.clone();
        transactions.push(retry);
        let _ = save_undo_journal(path, &transactions);
    }
    JournalUndoOutcome {
        had_transaction: true,
        outcome,
        remaining_transactions: transactions.len(),
    }
}

/// Откат последней сортировки из активного журнала.
pub fn undo_last_transaction() -> JournalUndoOutcome {
    undo_last_transaction_at(&undo_journal_path())
}

// ---------------------------------------------------------------------------
// Автозапуск (Startup .lnk через IShellLinkW), системный трей и расписание
// ---------------------------------------------------------------------------

/// Заголовок главного окна — по нему трей находит окно для скрытия/показа.
pub const MAIN_WINDOW_TITLE: &str = "VOID_CLEANER — очистка, сортировка и контроль медиа";

/// Путь ярлыка автозапуска в пользовательской папке Startup (реестр не используется).
pub fn startup_shortcut_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|appdata| {
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join("VOID_CLEANER.lnk")
    })
}

/// Существует ли ярлык автозапуска.
pub fn autostart_enabled() -> bool {
    startup_shortcut_path().is_some_and(|path| path.is_file())
}

/// Включает/выключает автозапуск: создаёт или удаляет `.lnk` в Startup
/// с аргументом `--minimized` (через `IShellLinkW`/`IPersistFile`).
#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let shortcut = startup_shortcut_path()
        .ok_or_else(|| "не удалось определить папку Startup (APPDATA не задана)".to_string())?;
    if !enabled {
        if shortcut.exists() {
            fs::remove_file(&shortcut)
                .map_err(|error| format!("не удалось удалить ярлык автозапуска: {error}"))?;
            refresh_shell_icons();
        }
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map_err(|error| format!("не удалось определить путь к программе: {error}"))?;
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let exe_wide = wide(&exe.to_string_lossy());
    let arguments_wide = wide("--minimized");
    let working_dir = exe
        .parent()
        .map(|dir| wide(&dir.to_string_lossy()))
        .unwrap_or_else(|| wide(""));
    let description_wide = wide("VOID_CLEANER — фоновая автосортировка");
    let shortcut_wide = wide(&shortcut.to_string_lossy());
    // SAFETY: все PCWSTR указывают на живые NUL-терминированные UTF-16 буферы;
    // COM инициализируется в текущем потоке, ошибки CoInitializeEx не фатальны.
    unsafe {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            IPersistFile,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        use windows::core::{Interface, PCWSTR};
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|error| format!("не удалось создать IShellLinkW: {error}"))?;
        link.SetPath(PCWSTR(exe_wide.as_ptr()))
            .map_err(|error| format!("IShellLinkW::SetPath: {error}"))?;
        link.SetArguments(PCWSTR(arguments_wide.as_ptr()))
            .map_err(|error| format!("IShellLinkW::SetArguments: {error}"))?;
        if !working_dir.is_empty() {
            link.SetWorkingDirectory(PCWSTR(working_dir.as_ptr()))
                .map_err(|error| format!("IShellLinkW::SetWorkingDirectory: {error}"))?;
        }
        link.SetDescription(PCWSTR(description_wide.as_ptr()))
            .map_err(|error| format!("IShellLinkW::SetDescription: {error}"))?;
        link.SetIconLocation(PCWSTR(exe_wide.as_ptr()), 0)
            .map_err(|error| format!("IShellLinkW::SetIconLocation: {error}"))?;
        let persist: IPersistFile = link
            .cast()
            .map_err(|error| format!("не удалось получить IPersistFile: {error}"))?;
        if let Some(parent) = shortcut.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("не удалось создать папку Startup: {error}"))?;
        }
        persist
            .Save(PCWSTR(shortcut_wide.as_ptr()), true)
            .map_err(|error| format!("не удалось сохранить ярлык автозапуска: {error}"))?;
    }
    // Ярлык ссылается на значок из ресурсов exe; уведомляем оболочку, чтобы
    // Проводник сразу перечитал его и не показывал закэшированный пустой значок.
    refresh_shell_icons();
    Ok(())
}

/// Сбрасывает кэш значков Проводника после создания/удаления ярлыка.
#[cfg(windows)]
fn refresh_shell_icons() {
    use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// Заглушка для не-Windows сборок (проект — Windows-приложение).
#[cfg(not(windows))]
pub fn set_autostart(_enabled: bool) -> Result<(), String> {
    Err("автозапуск через Startup .lnk поддерживается только в Windows".to_string())
}

/// Отчёт тихой/ручной автосортировки по сохранённому профилю.
#[derive(Debug, Clone, Default)]
pub struct AutoSortReport {
    pub moved: usize,
    pub created_dirs: usize,
    pub removed_empty_dirs: usize,
    pub duplicates: usize,
    pub protected: u64,
    pub errors: Vec<String>,
    /// Запуск был пробным: на диске ничего не менялось.
    pub dry_run: bool,
    /// Сколько переносов и каталогов запланировал Dry-Run.
    pub planned_moves: usize,
    pub planned_dirs: usize,
}

/// Тихая автосортировка «Разбора свалки» по сохранённому профилю.
/// «Пылесос» в автоматическом режиме запрещён. Каждый перенос пишется
/// в расширенный Undo-журнал (файлы, созданные каталоги, удалённые подпапки).
pub fn run_auto_sort_from_config(
    config: &SmartOrganizerConfig,
    silent: bool,
) -> Result<AutoSortReport, String> {
    run_auto_sort_from_config_with_dry_run(config, silent, false)
}

/// Автосортировка с поддержкой пробного режима. При `dry_run` строится и
/// печатается план, но каталоги не создаются, файлы не переносятся и
/// Undo-журнал не пополняется.
pub fn run_auto_sort_from_config_with_dry_run(
    config: &SmartOrganizerConfig,
    silent: bool,
    dry_run: bool,
) -> Result<AutoSortReport, String> {
    if config.depth == ScanDepth::Vacuum {
        return Err(
            "«Пылесос» запрещён в фоновой автосортировке. Выберите «Только верхний уровень» или «Локальная рекурсивная сортировка»."
                .to_string(),
        );
    }
    if config.sources.is_empty() {
        return Err("в профиле «Разбор свалки» не заданы исходные папки".to_string());
    }
    let layout = SmartLayout {
        mode: config.mode,
        depth: config.depth,
    };
    let mut report = AutoSortReport::default();
    let plan = smart_sort_plan(
        &config.sources,
        layout,
        SmartOptions {
            depth: config.depth,
            min_files_threshold: config.min_files_threshold,
            cooldown_minutes: config.cooldown_minutes,
            include_hidden_and_readonly: true,
            organize_media_by_date: config.organize_media_by_date,
        },
        None,
    );
    report.protected = plan.skipped_protected;
    report.errors.extend(plan.errors.iter().cloned());
    report.planned_moves = plan.selected_move_count();
    report.planned_dirs = plan.planned_directories().len();
    if dry_run {
        report.dry_run = true;
        report.duplicates = usize::try_from(plan.skipped_duplicates).unwrap_or(usize::MAX);
        if !silent {
            println!(
                "Автосортировка (dry-run): будет перенесено {}; будет создано папок {}; дублей {}; защищено папок {}; ошибок {}.",
                report.planned_moves,
                report.planned_dirs,
                report.duplicates,
                report.protected,
                report.errors.len()
            );
            for error in report.errors.iter().take(10) {
                eprintln!("  ⚠ {error}");
            }
        }
        return Ok(report);
    }
    let outcome = execute_smart_plan(&plan);
    report.moved += outcome.moved;
    report.created_dirs += outcome.transaction.created_dirs.len();
    report.removed_empty_dirs += outcome.transaction.removed_empty_dirs.len();
    report.duplicates += outcome.duplicates.len();
    report.errors.extend(outcome.errors.iter().cloned());
    if !outcome.transaction.moved_files.is_empty() {
        record_undo_transaction(&outcome.transaction)
            .map_err(|error| format!("не удалось записать Undo-журнал: {error}"))?;
    }
    if !silent {
        println!(
            "Автосортировка: перенесено {}; создано папок {}; удалено пустых папок {}; дублей {}; защищено папок {}; ошибок {}.",
            report.moved,
            report.created_dirs,
            report.removed_empty_dirs,
            report.duplicates,
            report.protected,
            report.errors.len()
        );
        for error in report.errors.iter().take(10) {
            eprintln!("  ⚠ {error}");
        }
    }
    Ok(report)
}

/// Автосортировка по текущему сохранённому `config.json` (для `--auto-sort`).
pub fn run_auto_sort(silent: bool) -> Result<AutoSortReport, String> {
    run_auto_sort_with_dry_run(silent, false)
}

/// То же, что [`run_auto_sort`], но с явным пробным режимом.
pub fn run_auto_sort_with_dry_run(silent: bool, dry_run: bool) -> Result<AutoSortReport, String> {
    let config = crate::config::load();
    run_auto_sort_from_config_with_dry_run(&config.smart_organizer, silent, dry_run)
}

/// Файл состояния расписания (`last_run_date` в формате YYYY-MM-DD).
pub fn auto_sort_state_path() -> PathBuf {
    undo_journal_dir().join("auto_sort_state.json")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AutoSortState {
    #[serde(default)]
    last_run_date: String,
}

/// Пора ли выполнять ежедневный запуск: раз в календарный день после 03:00
/// локального времени. Если ПК спал и день сменился — запуск не пропускается.
pub fn auto_sort_due(now: chrono::DateTime<chrono::Local>, last_run_date: &str) -> bool {
    use chrono::Timelike;
    let today = now.format("%Y-%m-%d").to_string();
    if last_run_date == today {
        return false;
    }
    now.hour() >= 3
}

/// Один тик фонового таймера: проверяет расписание и при необходимости тихо
/// запускает автосортировку, сохраняет дату и показывает Toast-уведомление.
pub fn scheduled_auto_sort_tick() -> Option<AutoSortReport> {
    let config = crate::config::load();
    if !config.smart_organizer.auto_sort_enabled {
        return None;
    }
    let state_path = auto_sort_state_path();
    let mut state: AutoSortState = fs::read_to_string(&state_path)
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    let now = chrono::Local::now();
    if !auto_sort_due(now, &state.last_run_date) {
        return None;
    }
    let result = run_auto_sort_from_config(&config.smart_organizer, true);
    state.last_run_date = now.format("%Y-%m-%d").to_string();
    if let Some(parent) = state_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&state) {
        let _ = fs::write(&state_path, json);
    }
    let body = match &result {
        Ok(report) => format!(
            "Перенесено файлов: {}; создано папок: {}; дублей: {}; защищено папок: {}. Откат — кнопка Undo.",
            report.moved, report.created_dirs, report.duplicates, report.protected
        ),
        Err(error) => format!("Автосортировка не выполнена: {error}"),
    };
    // Тихий Toast без звука; ошибка уведомления не должна ронять приложение.
    let _ = notify_rust::Notification::new()
        .summary("VOID_CLEANER — автосортировка")
        .body(&body)
        .timeout(notify_rust::Timeout::Milliseconds(7000))
        .show();
    Some(result.unwrap_or_else(|error| AutoSortReport {
        errors: vec![error],
        ..Default::default()
    }))
}

/// Запускает лёгкий фоновый таймер ежедневной автосортировки (раз в минуту).
pub fn spawn_auto_sort_timer() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("void-cleaner-auto-sort".to_string())
        .spawn(|| {
            loop {
                let _ = scheduled_auto_sort_tick();
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        })
        .ok();
}

/// Windows-трей и управление видимостью главного окна через WinAPI.
#[cfg(windows)]
mod tray_win {
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IDI_APPLICATION, IsIconic,
        LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
        SW_HIDE, SW_RESTORE, SetForegroundWindow, ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_LBUTTONUP, WM_NULL,
        WM_RBUTTONUP, WNDCLASSW,
    };

    const TRAY_CALLBACK: u32 = WM_APP + 1;
    const TRAY_ADD: u32 = WM_APP + 2;
    const TRAY_REMOVE: u32 = WM_APP + 3;
    const MENU_OPEN: usize = 1;
    const MENU_EXIT: usize = 2;

    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static RESTORE_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SPAWNED: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn main_window() -> HWND {
        let title = wide(super::MAIN_WINDOW_TITLE);
        // SAFETY: указатель на живой NUL-терминированный UTF-16 заголовок.
        unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) }
    }

    fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY_CALLBACK;
        // SAFETY: IDI_APPLICATION — стандартный значок; дескриптор принадлежит системе.
        data.hIcon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
        let tip = wide("VOID_CLEANER — сортировка (ЛКМ — открыть, ПКМ — выход)");
        let take = tip.len().min(data.szTip.len() - 1);
        data.szTip[..take].copy_from_slice(&tip[..take]);
        data
    }

    fn restore_main_window() {
        let window = main_window();
        if !window.is_null() {
            // SAFETY: window — найденный HWND главного окна приложения.
            unsafe {
                ShowWindow(window, SW_RESTORE);
                SetForegroundWindow(window);
            }
            RESTORE_REQUESTED.store(true, Ordering::SeqCst);
        }
    }

    /// Контекстное меню трея: «Открыть окно» и гарантированный полный выход.
    fn show_context_menu(hwnd: HWND) {
        // SAFETY: CreatePopupMenu не требует предусловий и возвращает новый HMENU.
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        let open_label = wide("Открыть окно");
        let exit_label = wide("Выход (закрыть полностью)");
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: menu — наш живой HMENU; строки живы до конца вызова; hwnd принадлежит
        // потоку-владельцу окна трея, а координаты курсора запрашиваются у системы.
        let command = unsafe {
            AppendMenuW(menu, MF_STRING, MENU_OPEN, open_label.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, MENU_EXIT, exit_label.as_ptr());
            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            );
            // Без WM_NULL меню иногда не закрывается при клике вне его.
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            command
        };
        match command as usize {
            MENU_OPEN => restore_main_window(),
            MENU_EXIT => {
                // Убираем значок синхронно и завершаем процесс, не оставляя его в фоне.
                let data = tray_data(hwnd);
                // SAFETY: структура инициализирована, вызов удаляет наш значок.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &data);
                }
                std::process::exit(0);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            TRAY_ADD => {
                let data = tray_data(hwnd);
                // SAFETY: структура инициализирована и живёт на время вызова.
                unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
                0
            }
            TRAY_REMOVE => {
                let data = tray_data(hwnd);
                // SAFETY: структура инициализирована и живёт на время вызова.
                unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
                0
            }
            TRAY_CALLBACK => {
                let mouse_message = (lparam as u32) & 0xFFFF;
                if mouse_message == WM_LBUTTONUP {
                    restore_main_window();
                } else if mouse_message == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            // SAFETY: делегирование стандартной процедуре окна.
            0x0002 => unsafe {
                PostQuitMessage(0);
                0
            },
            _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
    }

    fn tray_thread() {
        let class_name = wide("VoidCleanerOrganizerTrayWindow");
        // SAFETY: GetModuleHandleW(null) возвращает дескриптор текущего модуля.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let window_class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            lpfnWndProc: Some(window_proc),
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: класс регистрируется один раз для окна-приёмника трея.
        unsafe {
            RegisterClassW(&window_class);
        }
        let window_title = wide("VoidCleanerOrganizerTrayWindow");
        // SAFETY: создаётся скрытое message-only-подобное окно для сообщений трея.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return;
        }
        TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);
        // SAFETY: добавляем значок в область уведомлений.
        unsafe {
            let data = tray_data(hwnd);
            Shell_NotifyIconW(NIM_ADD, &data);
        }
        let mut message: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: стандартный цикл сообщений потока-владельца окна трея.
        while unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        // SAFETY: поток завершает работу — убираем значок и окно.
        unsafe {
            let data = tray_data(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &data);
            DestroyWindow(hwnd);
        }
        TRAY_HWND.store(0, Ordering::SeqCst);
    }

    fn ensure_thread() {
        if SPAWNED.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("void-cleaner-tray".to_string())
            .spawn(tray_thread);
        for _ in 0..100 {
            if TRAY_HWND.load(Ordering::SeqCst) != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub(super) fn enter() {
        ensure_thread();
        let window = main_window();
        if !window.is_null() {
            // SAFETY: window — главное окно приложения; скрываем его в трей.
            unsafe {
                ShowWindow(window, SW_HIDE);
            }
        }
        let tray = TRAY_HWND.load(Ordering::SeqCst) as HWND;
        if !tray.is_null() {
            // SAFETY: окно трея принадлежит нашему потоку; сообщение лишь ставится в очередь.
            unsafe {
                PostMessageW(tray, TRAY_ADD, 0, 0);
            }
        }
    }

    pub(super) fn leave() {
        let tray = TRAY_HWND.load(Ordering::SeqCst) as HWND;
        if !tray.is_null() {
            // SAFETY: окно трея принадлежит нашему потоку; сообщение лишь ставится в очередь.
            unsafe {
                PostMessageW(tray, TRAY_REMOVE, 0, 0);
            }
        }
    }

    /// Синхронно снять значок трея (вызывается перед завершением процесса).
    pub(super) fn remove_icon_now() {
        let tray = TRAY_HWND.load(Ordering::SeqCst) as HWND;
        if !tray.is_null() {
            let data = tray_data(tray);
            // SAFETY: структура инициализирована; вызов удаляет наш значок.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &data);
            }
        }
    }

    pub(super) fn main_minimized() -> bool {
        let window = main_window();
        !window.is_null() && unsafe { IsIconic(window) != 0 }
    }

    pub(super) fn take_restore_request() -> bool {
        RESTORE_REQUESTED.swap(false, Ordering::SeqCst)
    }
}

/// Скрыть главное окно в системный трей и показать значок.
pub fn enter_tray() {
    #[cfg(windows)]
    tray_win::enter();
}

/// Убрать значок трея (после восстановления окна).
pub fn leave_tray() {
    #[cfg(windows)]
    tray_win::leave();
}

/// Синхронно снять значок трея перед полным завершением приложения.
pub fn remove_tray_icon_now() {
    #[cfg(windows)]
    tray_win::remove_icon_now();
}

/// Свёрнуто ли главное окно (опрос WinAPI `IsIconic`).
pub fn main_window_minimized() -> bool {
    #[cfg(windows)]
    {
        tray_win::main_minimized()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Пользователь выбрал «открыть» в трее — снять запрос.
pub fn take_tray_restore_request() -> bool {
    #[cfg(windows)]
    {
        tray_win::take_restore_request()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smart_test_root(tag: &str) -> PathBuf {
        // Не в AppData\Temp: предохранитель «Пылесоса» намеренно запрещает AppData.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("organizer_test_tmp")
            .join(format!(
                "vd_smart_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn smart_layout(mode: SmartMode, depth: ScanDepth) -> SmartLayout {
        SmartLayout { mode, depth }
    }

    fn smart_options(depth: ScanDepth) -> SmartOptions {
        SmartOptions {
            depth,
            min_files_threshold: 1,
            cooldown_minutes: 0,
            include_hidden_and_readonly: false,
            organize_media_by_date: false,
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[cfg(windows)]
    fn set_windows_attributes(path: &Path, flags: &[&str]) {
        let status = std::process::Command::new("attrib")
            .args(flags)
            .arg(path)
            .status()
            .expect("attrib должен запускаться");
        assert!(status.success(), "attrib {flags:?} для {}", path.display());
    }

    #[cfg(windows)]
    fn clear_windows_readonly(root: &Path) {
        fn clear(path: &Path) {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    let child = entry.path();
                    if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                        clear(&child);
                    }
                    if let Ok(metadata) = fs::symlink_metadata(&child) {
                        let mut permissions = metadata.permissions();
                        if permissions.readonly() {
                            #[allow(clippy::permissions_set_readonly_false)]
                            permissions.set_readonly(false);
                            let _ = fs::set_permissions(&child, permissions);
                        }
                    }
                }
            }
            if let Ok(metadata) = fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                if permissions.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    permissions.set_readonly(false);
                    let _ = fs::set_permissions(path, permissions);
                }
            }
        }
        clear(root);
    }

    #[cfg(windows)]
    #[test]
    fn vacuum_never_removes_dirs_with_hidden_or_readonly_entries() {
        let root = smart_test_root("vacuum_attributes");
        let hidden_dir = root.join("hidden-child");
        let readonly_dir = root.join("readonly-child");
        write_file(&hidden_dir.join("secret.txt"), b"hidden");
        write_file(&readonly_dir.join("locked.txt"), b"readonly");
        set_windows_attributes(&hidden_dir.join("secret.txt"), &["+h"]);
        set_windows_attributes(&readonly_dir.join("locked.txt"), &["+r"]);

        let removed = vacuum_remove_empty_dirs(&root, &HashSet::new());
        assert!(!removed.contains(&hidden_dir), "{removed:?}");
        assert!(!removed.contains(&readonly_dir), "{removed:?}");
        assert!(hidden_dir.is_dir());
        assert!(readonly_dir.is_dir());

        clear_windows_readonly(&root);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn smart_retry_includes_hidden_and_readonly_after_zero_plan() {
        let root = smart_test_root("hidden_retry");
        let source = root.join("in");
        write_file(&source.join("secret.jpg"), b"hidden-jpeg");
        write_file(&source.join("locked.jpg"), b"readonly-jpeg");
        write_file(
            &source.join("hidden_dir").join("inside.jpg"),
            b"hidden-dir-jpeg",
        );
        write_file(
            &source.join("readonly_dir").join("inside.jpg"),
            b"readonly-dir-jpeg",
        );
        // Защищённые каталоги должны остаться заблокированными и в повторе.
        write_file(&source.join("Windows").join("system.jpg"), b"system-jpeg");
        write_file(&source.join("Game").join("game.exe"), b"exe");
        write_file(&source.join("Game").join("engine.dll"), b"dll");
        write_file(&source.join("Game").join("texture.jpg"), b"game-jpeg");

        set_windows_attributes(&source.join("secret.jpg"), &["+h"]);
        set_windows_attributes(&source.join("locked.jpg"), &["+r"]);
        set_windows_attributes(&source.join("hidden_dir"), &["+h"]);
        set_windows_attributes(&source.join("readonly_dir"), &["+r"]);

        let layout = smart_layout(SmartMode::SemanticCategories, ScanDepth::LocalRecursive);
        let normal = smart_sort_plan(
            std::slice::from_ref(&source),
            layout,
            smart_options(ScanDepth::LocalRecursive),
            None,
        );
        assert!(normal.items.is_empty(), "{:?}", normal.items);
        assert_eq!(normal.skipped_hidden_readonly, 4, "2 файла + 2 папки");
        assert_eq!(normal.skipped_junk, 0);
        assert_eq!(normal.scanned, 0);
        assert!(
            normal.skipped_protected >= 1,
            "{}",
            normal.skipped_protected
        );

        let mut options = smart_options(ScanDepth::LocalRecursive);
        options.include_hidden_and_readonly = true;
        let retry = smart_sort_plan(std::slice::from_ref(&source), layout, options, None);
        assert!(retry.errors.is_empty(), "{:?}", retry.errors);
        assert_eq!(retry.skipped_hidden_readonly, 0);
        assert_eq!(retry.items.len(), 4, "{:?}", retry.items);
        assert!(
            retry
                .items
                .iter()
                .all(|item| !item.source.to_string_lossy().contains("Windows")),
            "системный каталог не должен попасть в план"
        );
        assert!(
            retry
                .items
                .iter()
                .all(|item| !item.source.to_string_lossy().contains("Game")),
            "защищённая папка игры не должна попасть в план"
        );
        for expected in [
            "secret.jpg",
            "locked.jpg",
            "hidden_dir\\inside.jpg",
            "readonly_dir\\inside.jpg",
        ] {
            assert!(
                retry
                    .items
                    .iter()
                    .any(|item| item.source.ends_with(expected)),
                "{expected} должен быть в плане повтора: {:?}",
                retry.items
            );
        }

        let outcome = execute_smart_plan(&retry);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 4);
        assert!(source.join("Изображения").join("secret.jpg").is_file());
        assert!(source.join("Изображения").join("locked.jpg").is_file());
        assert!(
            source.join("Изображения").join("inside.jpg").is_file(),
            "файл из вложенной папки должен попасть в плоскую категорию выбранной папки"
        );
        assert!(
            source.join("Изображения").join("inside (1).jpg").is_file(),
            "одноимённый файл из второй подпапки получает суффикс в той же категории"
        );
        for nested in ["hidden_dir", "readonly_dir"] {
            assert!(
                !source.join(nested).join("Изображения").exists(),
                "вложенные категории в смысловом режиме не создаются"
            );
        }

        clear_windows_readonly(&root);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn smart_execute_isolates_blocked_category_and_reports_step() {
        let root = smart_test_root("blocked_category");
        let source = root.join("in");
        write_file(&source.join("song.mp3"), b"audio");
        write_file(&source.join("pic.jpg"), b"image");
        // Файл с именем категории блокирует только «Аудио»; остальные
        // категории обязаны обработаться, а ошибка — быть одна и с шагом.
        write_file(&source.join("Аудио"), b"not-a-directory");
        // Скрытый файл-блокиратор не попадает в план, но остаётся на диске
        // и воспроизводит «занятый» путь категории.
        set_windows_attributes(&source.join("Аудио"), &["+h"]);

        let layout = smart_layout(SmartMode::SemanticCategories, ScanDepth::Vacuum);
        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            layout,
            smart_options(ScanDepth::Vacuum),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 2, "{:?}", plan.items);

        let outcome = execute_smart_plan(&plan);
        assert_eq!(outcome.moved, 1, "{:?}", outcome.errors);
        assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
        assert!(
            outcome.errors[0].contains("[шаг: create_dir]"),
            "{:?}",
            outcome.errors
        );
        assert!(outcome.errors[0].contains("Аудио"), "{:?}", outcome.errors);
        assert!(
            source.join("Изображения").join("pic.jpg").is_file(),
            "незаблокированная категория должна перенестись"
        );
        assert!(
            source.join("song.mp3").is_file(),
            "неперенесённый файл должен остаться на месте"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_keeps_html_pairs_and_video_subtitles_together() {
        let root = smart_test_root("pairs");
        let source = root.join("in");
        write_file(&source.join("page.html"), b"<html>page</html>");
        write_file(&source.join("page_files").join("style.css"), b"body{}");
        write_file(&source.join("clip.mp4"), b"video-bytes");
        write_file(&source.join("clip.srt"), b"1\nsubtitle\n");
        write_file(&source.join("clip.ass"), b"[Script Info]\n");
        write_file(&source.join("clip.vtt"), b"WEBVTT\n");

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            smart_options(ScanDepth::TopLevel),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        let html = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("page.html"))
            .expect("html в плане");
        let html_files = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("page_files"))
            .expect("папка _files в плане");
        assert!(html_files.is_dir);
        assert_eq!(html.bundle, html_files.bundle);
        assert!(html.bundle.is_some(), "html и _files должны быть связкой");
        assert_eq!(html.category, "Документы");
        assert_eq!(html_files.category, "Документы");
        assert_eq!(html.destination, source.join("Документы").join("page.html"));
        assert_eq!(
            html_files.destination,
            source.join("Документы").join("page_files")
        );

        let video = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("clip.mp4"))
            .expect("видео в плане");
        let video_bundle = video.bundle.expect("видео+субтитры — связка");
        for subtitle in ["clip.srt", "clip.ass", "clip.vtt"] {
            let item = plan
                .items
                .iter()
                .find(|item| item.source.ends_with(subtitle))
                .unwrap_or_else(|| panic!("{subtitle} в плане"));
            assert_eq!(item.bundle, Some(video_bundle));
            assert_eq!(item.category, "Видео");
            assert_eq!(
                item.destination.parent(),
                Some(source.join("Видео").as_path())
            );
        }
        assert_eq!(video.category, "Видео");
        // Все элементы связки переносятся вместе, даже если снята часть галочек.
        let mut partial = plan.clone();
        for item in &mut partial.items {
            item.selected = item.source.ends_with("clip.srt");
        }
        let selection = partial.effective_selection();
        for (item, selected) in partial.items.iter().zip(selection) {
            if item.bundle == Some(video_bundle) {
                assert!(selected, "связка должна переноситься целиком");
            }
        }

        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 6);
        assert!(source.join("Документы").join("page.html").is_file());
        assert!(
            source
                .join("Документы")
                .join("page_files")
                .join("style.css")
                .is_file()
        );
        for name in ["clip.mp4", "clip.srt", "clip.ass", "clip.vtt"] {
            assert!(
                source.join("Видео").join(name).is_file(),
                "{name} перенесён"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_threshold_moves_small_categories_to_other() {
        let root = smart_test_root("threshold");
        let source = root.join("in");
        for index in 0..3 {
            write_file(&source.join(format!("pic{index}.jpg")), b"jpeg");
        }
        write_file(&source.join("doc1.pdf"), b"pdf-one");
        write_file(&source.join("doc2.pdf"), b"pdf-two");

        let options = SmartOptions {
            depth: ScanDepth::TopLevel,
            min_files_threshold: 3,
            cooldown_minutes: 0,
            include_hidden_and_readonly: false,
            organize_media_by_date: false,
        };
        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            options,
            None,
        );
        let category_of = |name: &str| {
            plan.items
                .iter()
                .find(|item| item.source.file_name().is_some_and(|n| n == name))
                .map(|item| item.category.clone())
                .unwrap_or_default()
        };
        assert_eq!(category_of("pic0.jpg"), "Изображения");
        assert_eq!(category_of("pic1.jpg"), "Изображения");
        assert_eq!(category_of("pic2.jpg"), "Изображения");
        assert_eq!(category_of("doc1.pdf"), OTHER_CATEGORY);
        assert_eq!(category_of("doc2.pdf"), OTHER_CATEGORY);
        assert_eq!(
            plan.items
                .iter()
                .find(|item| item.source.ends_with("doc1.pdf"))
                .unwrap()
                .destination
                .parent(),
            Some(source.join(OTHER_CATEGORY).as_path())
        );
        // Ровно N файлов (3) — порог уже сработал; 2 файла — ещё нет.
        let three_images = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            SmartOptions {
                min_files_threshold: 4,
                ..options
            },
            None,
        );
        assert!(
            three_images
                .items
                .iter()
                .all(|item| item.category == OTHER_CATEGORY)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_skips_dev_and_program_directories() {
        let root = smart_test_root("protected");
        let source = root.join("in");
        write_file(&source.join(".git").join("config"), b"[core]");
        write_file(
            &source.join("target").join("debug").join("app.jpg"),
            b"jpeg",
        );
        write_file(
            &source.join("node_modules").join("pkg").join("index.js"),
            b"js",
        );
        write_file(&source.join("Game").join("game.exe"), b"exe");
        write_file(&source.join("Game").join("engine.dll"), b"dll");
        write_file(&source.join("Game").join("texture.jpg"), b"jpeg");
        write_file(&source.join("Normal").join("photo.jpg"), b"jpeg");
        assert!(is_protected_dir(&source.join(".git")));
        assert!(is_protected_dir(&source.join("target")));
        assert!(is_protected_dir(&source.join("Game")));
        assert!(!is_protected_dir(&source.join("Normal")));

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::LocalRecursive),
            smart_options(ScanDepth::LocalRecursive),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 1, "{:?}", plan.items);
        let only = &plan.items[0];
        assert!(only.source.ends_with("photo.jpg"));
        assert_eq!(
            only.destination,
            source.join("Изображения").join("photo.jpg")
        );
        assert!(plan.skipped_protected >= 4, "{}", plan.skipped_protected);
        assert!(
            plan.protected_paths
                .iter()
                .any(|path| path.ends_with("Game"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vacuum_is_forbidden_on_drive_roots_and_system_directories() {
        assert!(vacuum_guard(Path::new(r"C:\")).is_err());
        assert!(vacuum_guard(Path::new(r"D:\")).is_err());
        let root = smart_test_root("vacuum_guard");
        assert!(vacuum_guard(&root).is_ok());
        for protected in ["Windows", "Program Files", "AppData"] {
            let path = root.join("x").join(protected).join("inner");
            assert!(
                vacuum_guard(&path).is_err(),
                "{protected} должен запрещать Пылесос"
            );
        }
        write_file(&root.join("sub").join("a.jpg"), b"jpeg");
        let plan = smart_sort_plan(
            std::slice::from_ref(&root),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::Vacuum),
            smart_options(ScanDepth::Vacuum),
            None,
        );
        // Сам по себе корень диска не разбирается: движок возвращает ошибку
        // и не планирует ни одного файла.
        let drive_plan = smart_sort_plan(
            &[PathBuf::from(r"C:\")],
            smart_layout(SmartMode::SemanticCategories, ScanDepth::Vacuum),
            smart_options(ScanDepth::Vacuum),
            None,
        );
        assert!(drive_plan.items.is_empty());
        assert!(!drive_plan.errors.is_empty());
        assert!(
            !plan.items.is_empty(),
            "root={} errors={:?} scanned={}",
            root.display(),
            plan.errors,
            plan.scanned
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_plan_refuses_drive_roots_at_any_depth_and_default_is_empty() {
        assert!(
            SmartOrganizerConfig::default().sources.is_empty(),
            "корни дисков не должны выбираться автоматически"
        );
        for depth in [
            ScanDepth::TopLevel,
            ScanDepth::LocalRecursive,
            ScanDepth::Vacuum,
        ] {
            let plan = smart_sort_plan(
                &[PathBuf::from(r"C:\")],
                smart_layout(SmartMode::SemanticCategories, depth),
                smart_options(depth),
                None,
            );
            assert!(plan.items.is_empty(), "{depth:?}");
            assert!(
                plan.errors
                    .iter()
                    .any(|error| error.contains("корня диска")),
                "{depth:?}: {:?}",
                plan.errors
            );
        }
    }

    #[test]
    fn smart_conflicts_rename_or_report_blake3_duplicates() {
        let root = smart_test_root("conflicts");
        let source = root.join("in");
        write_file(&source.join("photo.jpg"), b"new-photo");
        write_file(&source.join("same.jpg"), b"identical-bytes");
        let target_dir = source.join("Изображения");
        write_file(&target_dir.join("photo.jpg"), b"old-photo");
        write_file(&target_dir.join("same.jpg"), b"identical-bytes");

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            smart_options(ScanDepth::TopLevel),
            None,
        );
        let photo = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("photo.jpg"))
            .unwrap();
        assert_eq!(photo.destination, target_dir.join("photo (1).jpg"));
        assert!(photo.duplicate_of.is_none());
        let same = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("same.jpg"))
            .unwrap();
        assert_eq!(
            same.duplicate_of.as_deref(),
            Some(target_dir.join("same.jpg").as_path()),
            "идентичный файл — дубль (BLAKE3)"
        );
        assert_eq!(plan.skipped_duplicates, 1);

        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 1);
        assert_eq!(outcome.duplicates.len(), 1);
        assert_eq!(
            fs::read(target_dir.join("photo (1).jpg")).unwrap(),
            b"new-photo"
        );
        assert_eq!(
            fs::read(target_dir.join("photo.jpg")).unwrap(),
            b"old-photo"
        );
        assert!(
            source.join("same.jpg").is_file(),
            "дубль не удаляется молча"
        );
        assert!(!source.join("photo.jpg").exists());

        let undo = undo_transaction(&outcome.transaction);
        assert_eq!(undo.restored, 1);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert_eq!(fs::read(source.join("photo.jpg")).unwrap(), b"new-photo");
        assert!(!target_dir.join("photo (1).jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vacuum_keeps_distinct_same_named_files_with_suffixes() {
        let root = smart_test_root("vacuum_collision");
        let source = root.join("in");
        write_file(
            &source.join("January").join("report.pdf"),
            b"january-report",
        );
        write_file(
            &source.join("February").join("report.pdf"),
            b"february-report",
        );

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::Vacuum),
            smart_options(ScanDepth::Vacuum),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 2, "{:?}", plan.items);
        let destinations: HashSet<PathBuf> = plan
            .items
            .iter()
            .map(|item| item.destination.clone())
            .collect();
        assert_eq!(
            destinations,
            HashSet::from([
                source.join("Документы").join("report.pdf"),
                source.join("Документы").join("report (1).pdf"),
            ])
        );

        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 2);
        let mut contents = vec![
            fs::read(source.join("Документы").join("report.pdf")).unwrap(),
            fs::read(source.join("Документы").join("report (1).pdf")).unwrap(),
        ];
        contents.sort();
        assert_eq!(
            contents,
            vec![b"february-report".to_vec(), b"january-report".to_vec()]
        );

        let undo = undo_transaction(&outcome.transaction);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert_eq!(
            fs::read(source.join("January").join("report.pdf")).unwrap(),
            b"january-report"
        );
        assert_eq!(
            fs::read(source.join("February").join("report.pdf")).unwrap(),
            b"february-report"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn undo_restores_html_companion_directory_from_journal() {
        let root = smart_test_root("html_companion_undo");
        let source = root.join("in");
        write_file(&source.join("page.html"), b"<html>page</html>");
        write_file(&source.join("page.files").join("style.css"), b"body{}");
        write_file(
            &source.join("page.files").join("nested").join("image.png"),
            b"png-bytes",
        );

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            smart_options(ScanDepth::TopLevel),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 2, "{:?}", plan.items);
        let html = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("page.html"))
            .expect("html в плане");
        let companion = plan
            .items
            .iter()
            .find(|item| item.source.ends_with("page.files"))
            .expect("каталог .files в плане");
        assert!(companion.is_dir);
        assert_eq!(html.bundle, companion.bundle);
        assert!(html.bundle.is_some());

        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert!(source.join("Документы").join("page.html").is_file());
        assert!(
            source
                .join("Документы")
                .join("page.files")
                .join("nested")
                .join("image.png")
                .is_file()
        );

        let journal = root.join("void_cleaner_data").join("undo_journal.json");
        record_undo_transaction_at(&journal, &outcome.transaction).unwrap();
        let undone = undo_last_transaction_at(&journal);
        assert!(undone.had_transaction);
        assert!(
            undone.outcome.errors.is_empty(),
            "{:?}",
            undone.outcome.errors
        );
        assert!(source.join("page.html").is_file());
        assert!(source.join("page.files").join("style.css").is_file());
        assert!(
            source
                .join("page.files")
                .join("nested")
                .join("image.png")
                .is_file()
        );
        assert!(!source.join("Документы").join("page.files").exists());
        assert!(!source.join("Документы").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vacuum_journal_roundtrip_restores_files_and_empty_dirs() {
        let root = smart_test_root("vacuum_undo");
        let source = root.join("in");
        write_file(&source.join("sub1").join("a.jpg"), b"a");
        write_file(&source.join("sub1").join("b.jpg"), b"b");
        write_file(&source.join("sub2").join("deep").join("c.jpg"), b"c");
        write_file(&source.join("sub2").join("deep").join("note.txt"), b"note");

        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::Vacuum),
            smart_options(ScanDepth::Vacuum),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 4);
        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved, 4);
        assert!(source.join("Изображения").join("a.jpg").is_file());
        assert!(source.join("Документы").join("note.txt").is_file());
        assert!(!source.join("sub1").exists(), "опустевшая подпапка удалена");
        assert!(!source.join("sub2").exists());
        assert!(outcome.transaction.removed_empty_dirs.len() >= 3);
        assert!(
            outcome
                .transaction
                .created_dirs
                .iter()
                .any(|dir| dir.ends_with("Изображения"))
        );

        let journal = root.join("void_cleaner_data").join("undo_journal.json");
        record_undo_transaction_at(&journal, &outcome.transaction).unwrap();
        let raw_json = fs::read_to_string(&journal).unwrap();
        for key in ["moved_files", "created_dirs", "removed_empty_dirs"] {
            assert!(raw_json.contains(key), "в JSON-журнале нет {key}");
        }
        let loaded = load_undo_journal(&journal);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], outcome.transaction);

        let undone = undo_last_transaction_at(&journal);
        assert!(undone.had_transaction);
        assert_eq!(undone.remaining_transactions, 0);
        assert_eq!(undone.outcome.restored, 4);
        assert!(
            undone.outcome.errors.is_empty(),
            "{:?}",
            undone.outcome.errors
        );
        assert_eq!(undone.outcome.restored_dirs, 3);
        assert!(source.join("sub1").join("a.jpg").is_file());
        assert!(source.join("sub1").join("b.jpg").is_file());
        assert!(source.join("sub2").join("deep").join("c.jpg").is_file());
        assert!(source.join("sub2").join("deep").join("note.txt").is_file());
        assert!(
            !source.join("Изображения").exists(),
            "созданная папка удалена"
        );
        assert!(!source.join("Документы").exists());
        assert!(load_undo_journal(&journal).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_sort_refuses_vacuum_and_detects_missed_daily_run() {
        let config = SmartOrganizerConfig {
            depth: ScanDepth::Vacuum,
            sources: vec![std::env::temp_dir()],
            ..SmartOrganizerConfig::default()
        };
        let error = run_auto_sort_from_config(&config, true).unwrap_err();
        assert!(error.contains("Пылесос"), "{error}");

        use chrono::TimeZone;
        let morning = chrono::Local
            .with_ymd_and_hms(2026, 12, 25, 1, 0, 0)
            .single()
            .unwrap();
        let afternoon = chrono::Local
            .with_ymd_and_hms(2026, 12, 25, 14, 0, 0)
            .single()
            .unwrap();
        assert!(!auto_sort_due(morning, "2026-12-25"));
        // ПК спал: вчерашний запуск пропущен, после пробуждения пора запускать.
        assert!(auto_sort_due(afternoon, "2026-12-24"));
        assert!(!auto_sort_due(afternoon, "2026-12-25"));
    }

    #[test]
    fn auto_sort_dry_run_reports_plan_without_touching_disk() {
        let root = smart_test_root("auto_sort_dry_run");
        let source = root.join("in");
        write_file(&source.join("report.pdf"), b"dry-run-report");
        let config = SmartOrganizerConfig {
            sources: vec![source.clone()],
            mode: SmartMode::SemanticCategories,
            depth: ScanDepth::TopLevel,
            min_files_threshold: 1,
            cooldown_minutes: 0,
            ..SmartOrganizerConfig::default()
        };

        let report = run_auto_sort_from_config_with_dry_run(&config, true, true).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.moved, 0, "в пробном режиме ничего не переносится");
        assert_eq!(report.planned_moves, 1);
        assert_eq!(report.planned_dirs, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(source.join("report.pdf").is_file());
        assert!(!source.join("Документы").exists(), "папки не создаются");
        assert!(
            !source.join("Документы").join("report.pdf").exists(),
            "файл остаётся на месте"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_sort_silent_and_minimized_cli_flags_route_to_smart_flow() {
        use clap::Parser;

        let cli =
            crate::cli::Cli::try_parse_from(["video_dupes", "--auto-sort", "--silent"]).unwrap();
        assert!(cli.auto_sort);
        assert!(cli.silent);
        assert!(!cli.minimized);
        let cli = crate::cli::Cli::try_parse_from(["video_dupes", "--minimized"]).unwrap();
        assert!(cli.minimized);
        assert!(!cli.auto_sort);
        // --silent имеет смысл только вместе с --auto-sort.
        assert!(crate::cli::Cli::try_parse_from(["video_dupes", "--silent"]).is_err());
    }

    #[test]
    fn smart_plan_reports_live_progress_and_honours_cancel() {
        let root = smart_test_root("progress");
        let source = root.join("in");
        for index in 0..8 {
            write_file(&source.join(format!("photo_{index}.jpg")), b"jpeg-bytes");
        }
        let progress = AtomicU64::new(0);
        let cancel = AtomicBool::new(false);
        let plan = smart_sort_plan_with_progress(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            smart_options(ScanDepth::TopLevel),
            Some(&cancel),
            Some(&progress),
        );
        assert_eq!(progress.load(Ordering::Relaxed), 8);
        assert_eq!(plan.scanned, 8);
        assert_eq!(plan.items.len(), 8);

        let cancel = AtomicBool::new(true);
        let progress = AtomicU64::new(0);
        let cancelled = smart_sort_plan_with_progress(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            smart_options(ScanDepth::TopLevel),
            Some(&cancel),
            Some(&progress),
        );
        assert!(cancelled.items.is_empty());
        assert_eq!(progress.load(Ordering::Relaxed), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn smart_plan_does_not_descend_into_junction_cycle() {
        let root = smart_test_root("junction_cycle");
        let source = root.join("in");
        write_file(&source.join("photo.jpg"), b"jpeg-bytes");
        let sub = source.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let loop_dir = sub.join("loop");
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&loop_dir)
            .arg(&source)
            .status()
            .is_ok_and(|status| status.success())
            && loop_dir.exists();
        if created {
            let plan = smart_sort_plan(
                std::slice::from_ref(&source),
                smart_layout(SmartMode::SemanticCategories, ScanDepth::LocalRecursive),
                smart_options(ScanDepth::LocalRecursive),
                None,
            );
            assert_eq!(plan.items.len(), 1, "{:?}", plan.items);
            assert!(
                plan.items
                    .iter()
                    .all(|item| !item.source.to_string_lossy().contains("loop"))
            );
            // Сначала снимаем junction, чтобы remove_dir_all не трогал цель.
            let _ = fs::remove_dir(&loop_dir);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_semantic_categories_are_flat_in_selected_folder() {
        let root = smart_test_root("flat_semantic");
        let source = root.join("chosen");
        write_file(&source.join("111.mp3"), b"audio");
        write_file(&source.join("sub").join("clip.mp4"), b"video");
        write_file(&source.join("doc.pdf"), b"pdf");
        write_file(&source.join("pic.jpg"), b"jpeg");
        write_file(&source.join("app.msi"), b"msi");
        write_file(&source.join("arch.zip"), b"zip");
        write_file(&source.join("blob.xyz"), b"other");
        for depth in [ScanDepth::Vacuum, ScanDepth::LocalRecursive] {
            let plan = smart_sort_plan(
                std::slice::from_ref(&source),
                smart_layout(SmartMode::SemanticCategories, depth),
                SmartOptions {
                    depth,
                    min_files_threshold: 1,
                    cooldown_minutes: 0,
                    include_hidden_and_readonly: false,
                    organize_media_by_date: false,
                },
                None,
            );
            assert!(plan.errors.is_empty(), "{:?}", plan.errors);
            for (name, category) in [
                ("111.mp3", "Аудио"),
                ("clip.mp4", "Видео"),
                ("doc.pdf", "Документы"),
                ("pic.jpg", "Изображения"),
                ("app.msi", "Программы"),
                ("arch.zip", "Архивы"),
                ("blob.xyz", OTHER_CATEGORY),
            ] {
                let item = plan
                    .items
                    .iter()
                    .find(|item| item.source.file_name().is_some_and(|n| n == name))
                    .unwrap_or_else(|| panic!("{depth:?}: нет {name}"));
                assert_eq!(
                    item.destination,
                    source.join(category).join(name),
                    "{depth:?}: только плоская категория в выбранной папке"
                );
            }
            assert!(
                plan.items.iter().all(|item| {
                    item.destination
                        .parent()
                        .and_then(Path::parent)
                        .is_some_and(|parent| parent == source)
                }),
                "{depth:?}: никаких промежуточных обёрток и вложенных папок"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn media_by_date_places_images_in_year_and_month_folders() {
        let root = smart_test_root("media_by_date");
        let source = root.join("source");
        let image = source.join("photo.jpg");
        write_file(&image, b"jpeg");
        let when = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_715_774_400);
        File::options()
            .write(true)
            .open(&image)
            .expect("open image")
            .set_modified(when)
            .expect("set modified time");
        let local: chrono::DateTime<chrono::Local> = when.into();
        let year = local.format("%Y").to_string();
        let month = local.format("%Y-%m").to_string();
        let options = SmartOptions {
            organize_media_by_date: true,
            ..smart_options(ScanDepth::TopLevel)
        };
        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::TopLevel),
            options,
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        let item = plan
            .items
            .iter()
            .find(|item| item.source == image)
            .expect("image planned");
        assert_eq!(
            item.destination,
            source
                .join("Изображения")
                .join(&year)
                .join(&month)
                .join("photo.jpg")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn flatten_extracts_all_nested_files_and_undo_restores_them() {
        let root = smart_test_root("flatten");
        let source = root.join("source");
        write_file(&source.join("a").join("same.txt"), b"one");
        write_file(&source.join("b").join("same.txt"), b"two");
        write_file(&source.join("b").join("deep").join("other.txt"), b"three");
        let plan = smart_sort_plan(
            std::slice::from_ref(&source),
            smart_layout(SmartMode::SemanticCategories, ScanDepth::Flatten),
            smart_options(ScanDepth::Flatten),
            None,
        );
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 3);
        let names: HashSet<String> = plan
            .items
            .iter()
            .map(|item| {
                item.destination
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        assert!(names.contains("same.txt"));
        assert!(names.contains("same (1).txt"));
        assert!(names.contains("other.txt"));
        assert!(
            plan.items
                .iter()
                .all(|item| item.destination.parent() == Some(source.as_path()))
        );
        let outcome = execute_smart_plan(&plan);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert!(source.join("same.txt").is_file());
        assert!(source.join("same (1).txt").is_file());
        assert!(source.join("other.txt").is_file());
        assert!(!source.join("a").exists());
        assert!(!source.join("b").exists());
        let undo = undo_transaction(&outcome.transaction);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert!(source.join("a").join("same.txt").is_file());
        assert!(source.join("b").join("same.txt").is_file());
        assert!(source.join("b").join("deep").join("other.txt").is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
