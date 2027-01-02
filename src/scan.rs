//! Обход каталога и первичная фильтрация видеофайлов.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::cli::is_supported_video_extension;
use crate::progress::{Progress, Stage};

/// Сведения о видеофайле, прошедшем первичные фильтры.
#[derive(Debug, Clone)]
pub struct FileInfo {
    /// Абсолютный путь (без раскрытия символических ссылок внутри пути).
    pub path: PathBuf,
    /// Размер в байтах, полученный при обходе.
    pub size: u64,
    /// Время последнего изменения, полученное при обходе.
    pub modified: SystemTime,
}

/// Атрибуты файла, необходимые для безопасной работы и визуальных бейджей.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileAttributeFlags {
    pub hidden: bool,
    pub readonly: bool,
}

/// Физическая идентичность файла на томе: серийный номер тома и индекс файла.
///
/// Два пути с одинаковой идентичностью указывают на одни и те же данные
/// (жёсткие ссылки), даже если имена и метаданные у них разные.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileIdentity {
    /// Серийный номер тома (`dwVolumeSerialNumber`).
    pub volume_serial: u64,
    /// Индекс файла на томе (`nFileIndexHigh << 32 | nFileIndexLow`).
    pub file_index: u64,
}

/// Сведения о жёстких ссылках и reparse-точках, полученные через WinAPI
/// без перехода по символической ссылке/junction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardLinkInfo {
    /// Серийный номер тома.
    pub volume_serial: u64,
    /// Индекс файла (inode) на томе.
    pub file_index: u64,
    /// Текущее число жёстких ссылок на объект (`nNumberOfLinks`, не меньше 1).
    pub links: u32,
    /// Путь является reparse-точкой (символическая ссылка, junction и т. п.);
    /// по такой путь функции этого модуля не переходят.
    pub is_reparse_point: bool,
    /// Обычный файл (не каталог и не reparse-точка) с числом ссылок больше 1.
    pub is_hard_link: bool,
    /// Путь указывает на каталог.
    pub is_directory: bool,
    /// Логический размер содержимого в байтах.
    pub size: u64,
}

impl HardLinkInfo {
    /// Идентичность объекта на томе без учёта числа ссылок и атрибутов.
    pub fn identity(&self) -> FileIdentity {
        FileIdentity {
            volume_serial: self.volume_serial,
            file_index: self.file_index,
        }
    }

    /// Указывают ли два описания на один и тот же физический объект.
    pub fn same_file(&self, other: &HardLinkInfo) -> bool {
        self.identity() == other.identity()
    }
}

/// Читает сведения о жёстких ссылках/reparse-точке, не раскрывая ссылки.
///
/// На Windows открывает путь через `CreateFileW` с
/// `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`, читает
/// `BY_HANDLE_FILE_INFORMATION` и всегда закрывает handle. Для символической
/// ссылки или junction возвращается описание самой reparse-точки
/// (`is_reparse_point == true`), а не её цели.
///
/// На других платформах WinAPI недоступен: возвращается уникальная
/// идентичность на основе абсолютного пути, `links == 1`, `is_hard_link == false`.
pub fn hard_link_info(path: &Path) -> io::Result<HardLinkInfo> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            OPEN_EXISTING,
        };

        let wide_path = to_wide(path);
        // SAFETY: wide_path завершается NUL; все указатели действительны на
        // время вызова, handle закрывается до возврата из функции.
        unsafe {
            let handle = CreateFileW(
                wide_path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }

            let mut information: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            let ok = GetFileInformationByHandle(handle, &mut information);
            let failure = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            // Закрываем handle при любом исходе запроса.
            CloseHandle(handle);
            if let Some(error) = failure {
                return Err(error);
            }

            let attributes = information.dwFileAttributes;
            let is_directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            let is_reparse_point = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            let links = information.nNumberOfLinks.max(1);
            let file_index =
                ((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64;
            let size = ((information.nFileSizeHigh as u64) << 32) | information.nFileSizeLow as u64;
            Ok(HardLinkInfo {
                volume_serial: information.dwVolumeSerialNumber as u64,
                file_index,
                links,
                is_reparse_point,
                is_hard_link: !is_reparse_point && !is_directory && links > 1,
                is_directory,
                size,
            })
        }
    }
    #[cfg(not(windows))]
    {
        use std::hash::{Hash, Hasher};

        let metadata = fs::symlink_metadata(path)?;
        let is_reparse_point = metadata.file_type().is_symlink();
        let is_directory = metadata.file_type().is_dir();
        // WinAPI недоступен: детерминированно выводим псевдоидентичность из
        // абсолютного пути. Разные пути получают разные идентичности.
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        absolute.hash(&mut hasher);
        Ok(HardLinkInfo {
            volume_serial: 0,
            file_index: hasher.finish(),
            links: 1,
            is_reparse_point,
            is_hard_link: false,
            is_directory,
            size: metadata.len(),
        })
    }
}

/// Возвращает физическую идентичность файла `(том, индекс)`.
pub fn file_identity(path: &Path) -> io::Result<FileIdentity> {
    hard_link_info(path).map(|information| information.identity())
}

/// Кэш сведений о ссылках для отрисовки списков. Он не используется для
/// решений об удалении/замене: число ссылок может измениться без изменения
/// размера и времени модификации файла, поэтому такие решения всегда читают
/// свежие данные через [`hard_link_info`].
type LinkCacheEntry = (u64, Option<SystemTime>, HardLinkInfo);
type AttributeCacheEntry = (u64, Option<SystemTime>, FileAttributeFlags);

fn link_cache() -> &'static Mutex<HashMap<PathBuf, LinkCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, LinkCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn attribute_cache() -> &'static Mutex<HashMap<PathBuf, AttributeCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, AttributeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Читает `HIDDEN`/`READONLY` без перехода по символической ссылке.
fn read_file_attribute_flags(path: &Path) -> FileAttributeFlags {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        fs::symlink_metadata(path).map_or_else(
            |_| FileAttributeFlags::default(),
            |metadata| {
                let attributes = metadata.file_attributes();
                FileAttributeFlags {
                    hidden: attributes & FILE_ATTRIBUTE_HIDDEN != 0,
                    readonly: attributes & FILE_ATTRIBUTE_READONLY != 0,
                }
            },
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        FileAttributeFlags::default()
    }
}

/// Кэшированные атрибуты для отрисовки без файлового I/O в UI-потоке.
pub fn cached_file_attribute_flags(path: &Path) -> FileAttributeFlags {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return read_file_attribute_flags(path),
    };
    let fingerprint = (metadata.len(), metadata.modified().ok());
    {
        let cache = attribute_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((size, modified, flags)) = cache.get(path) {
            if *size == fingerprint.0 && *modified == fingerprint.1 {
                return *flags;
            }
        }
    }
    let flags = read_file_attribute_flags(path);
    let mut cache = attribute_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if cache.len() >= 4096 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (fingerprint.0, fingerprint.1, flags));
    flags
}

/// Кэшированный вариант [`hard_link_info`] по пути.
///
/// Запись переиспользуется, только пока не изменились размер и время
/// модификации пути. Кэш предназначен для UI (списки, бейджи); перед любым
/// изменением файловой системы используйте [`hard_link_info`] или очищайте кэш
/// через [`clear_hard_link_cache`].
pub fn cached_hard_link_info(path: &Path) -> io::Result<HardLinkInfo> {
    let metadata = fs::symlink_metadata(path)?;
    let fingerprint = (metadata.len(), metadata.modified().ok());
    {
        let cache = link_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((size, modified, information)) = cache.get(path) {
            if *size == fingerprint.0 && *modified == fingerprint.1 {
                return Ok(*information);
            }
        }
    }

    let information = hard_link_info(path)?;
    let mut cache = link_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if cache.len() >= 4096 {
        cache.clear();
    }
    cache.insert(
        path.to_path_buf(),
        (fingerprint.0, fingerprint.1, information),
    );
    Ok(information)
}

/// Полностью очищает sidecar-кэш сведений о ссылках.
pub fn clear_hard_link_cache() {
    link_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    attribute_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

/// Признак жёсткой ссылки для отрисовки без файлового I/O в UI-потоке.
///
/// Сведения заполняет фоновое сканирование через [`cached_hard_link_info`].
/// Если записи ещё нет, бейдж просто не показывается до завершения скана.
pub fn cached_hard_link_flag(path: &Path) -> bool {
    link_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(path)
        .is_some_and(|(_, _, information)| information.is_hard_link)
}

impl FileInfo {
    /// Свежие сведения о жёстких ссылках/reparse-точке для этого файла.
    pub fn hard_link_info(&self) -> io::Result<HardLinkInfo> {
        hard_link_info(&self.path)
    }

    /// Является ли путь обычным файлом с несколькими жёсткими ссылками.
    ///
    /// При ошибке WinAPI возвращается `false`: неизвестность не должна
    /// приводить к ложному утверждению о наличии жёстких ссылок.
    pub fn is_hard_link(&self) -> bool {
        self.hard_link_info()
            .map(|information| information.is_hard_link)
            .unwrap_or(false)
    }

    /// Кэшированные сведения для отрисовки (см. [`cached_hard_link_info`]).
    pub fn cached_hard_link_info(&self) -> io::Result<HardLinkInfo> {
        cached_hard_link_info(&self.path)
    }
}

#[cfg(windows)]
fn to_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Проверяет атрибут reparse-точки, не следуя по ссылке.
///
/// При ошибке получения атрибутов возвращает `true`: неизвестный каталог
/// безопаснее не обходить, а неизвестный файл — не считать обычным.
fn path_is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW,
        };
        let wide_path = to_wide(path);
        // SAFETY: строка завершается NUL и живёт на время вызова.
        let attributes = unsafe { GetFileAttributesW(wide_path.as_ptr()) };
        if attributes == u32::MAX {
            return true;
        }
        attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(true)
    }
}

/// Счётчики этапа обхода директории.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanStats {
    /// Видеофайлы, прошедшие фильтр расширений (до проверки размера).
    pub video_files_found: u64,
    /// Видеофайлы, прошедшие все фильтры и допущенные к сравнению.
    pub scanned_videos: u64,
    /// Пропущено пустых видеофайлов (0 байт).
    pub skipped_empty: u64,
    /// Пропущено непустых видеофайлов меньше минимального размера.
    pub skipped_small: u64,
    /// Ошибки доступа к метаданным файлов.
    pub metadata_errors: u64,
    /// Ошибки обхода каталогов (например, нет доступа к подкаталогу).
    pub walk_errors: u64,
    /// Служебные каталоги Windows, которые не обходятся: `$RECYCLE.BIN` и
    /// `System Volume Information`.
    pub skipped_system_dirs: u64,
}

/// Воронка первичного отбора файлов: сколько файлов просмотрено, сколько
/// прошло фильтры и почему остальные не дошли до сравнения.
///
/// Хранится отдельно от [`ScanStats`], чтобы не менять бинарный формат
/// `.video_dupes_cache` и не ломать загрузку уже сохранённых снимков.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanDiagnostics {
    /// Все обычные файлы, которые обходчик увидел в выбранных папках.
    pub visited_files: u64,
    /// Файлы, прошедшие фильтры расширения и минимального размера.
    pub matched_files: u64,
    /// Файлы подходящего формата, отсеянные фильтром «Мин. размер»
    /// (включая пустые файлы размером 0 байт).
    pub skipped_by_size: u64,
    /// Файлы, чьё расширение не подходит текущей вкладке или списку
    /// разрешённых расширений.
    pub skipped_by_ext: u64,
}

impl ScanDiagnostics {
    /// Складывает диагностику нескольких корневых папок одного запуска.
    pub fn accumulate(&mut self, part: Self) {
        self.visited_files = self.visited_files.saturating_add(part.visited_files);
        self.matched_files = self.matched_files.saturating_add(part.matched_files);
        self.skipped_by_size = self.skipped_by_size.saturating_add(part.skipped_by_size);
        self.skipped_by_ext = self.skipped_by_ext.saturating_add(part.skipped_by_ext);
    }

    /// Короткое объяснение пустого результата для центральной области UI.
    pub fn empty_result_message(&self) -> String {
        if self.visited_files == 0 {
            "В выбранных папках не найдено доступных файлов. Проверьте, выбраны ли диски или папки в блоке „Источники“ слева.".to_string()
        } else if self.matched_files == 0 {
            if self.skipped_by_size > 0 {
                format!(
                    "Просмотрено файлов: {}. Подходящих по размеру: 0 (отсеяно фильтром „Мин. размер“: {} шт.). Попробуйте уменьшить порог минимального размера слева.",
                    self.visited_files, self.skipped_by_size
                )
            } else {
                format!(
                    "Просмотрено файлов: {}, но файлов нужного формата для этой вкладки не найдено. Попробуйте переключиться на другую вкладку (Фото, Видео, Музыка или Документы).",
                    self.visited_files
                )
            }
        } else {
            format!(
                "Просмотрено файлов: {} (подходящих: {}) — все файлы уникальны, дубликаты не обнаружены.",
                self.visited_files, self.matched_files
            )
        }
    }
}

/// Результат обхода директории.
#[derive(Debug)]
pub struct ScanOutcome {
    pub files: Vec<FileInfo>,
    pub stats: ScanStats,
    pub diagnostics: ScanDiagnostics,
}

/// Имена служебных каталогов Windows, содержимое которых нельзя трогать
/// через поиск дубликатов. Файлы внутри `$RECYCLE.BIN` уже находятся в
/// корзине, поэтому повторное перемещение в корзину для них невозможно.
fn is_windows_service_directory(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.eq_ignore_ascii_case("$RECYCLE.BIN")
            || name.eq_ignore_ascii_case("System Volume Information")
    })
}

/// Является ли `path` корнем диска или файловой системы (`C:\`, `/`).
fn is_drive_or_filesystem_root(path: Option<&Path>) -> bool {
    path.is_some_and(|path| path.parent().is_none() && path.file_name().is_none())
}

/// Встроенная защита системных каталогов Windows. Работает даже со старым
/// `config.json`, в котором ещё нет новых пользовательских исключений.
///
/// Защищены каталоги верхнего уровня диска (`Windows`, `$WINDOWS.~BT`,
/// `$Windows.~WS`, `Windows.old`, `Program Files`, `Program Files (x86)`,
/// `ProgramData`, `System Volume Information`, `$RECYCLE.BIN`, `Recovery`,
/// `Boot`, `PerfLogs`) и вложенные `Windows\WinSxS`, `Windows\System32`,
/// `Windows\SysWOW64`. Корень обхода, явно выбранный пользователем, обходчик
/// не отбрасывает этой проверкой.
pub fn is_protected_windows_system_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    const ROOT_LEVEL: [&str; 12] = [
        "Windows",
        "$WINDOWS.~BT",
        "$Windows.~WS",
        "Windows.old",
        "Program Files",
        "Program Files (x86)",
        "ProgramData",
        "System Volume Information",
        "$RECYCLE.BIN",
        "Recovery",
        "Boot",
        "PerfLogs",
    ];
    if ROOT_LEVEL
        .iter()
        .any(|protected| name.eq_ignore_ascii_case(protected))
        && is_drive_or_filesystem_root(path.parent())
    {
        return true;
    }
    const WINDOWS_INTERNALS: [&str; 3] = ["WinSxS", "System32", "SysWOW64"];
    WINDOWS_INTERNALS
        .iter()
        .any(|protected| name.eq_ignore_ascii_case(protected))
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|parent| parent.to_str())
            .is_some_and(|parent| parent.eq_ignore_ascii_case("Windows"))
}

/// Имена, которые не обходятся даже при `include_hidden == true`.
fn is_protected_name(name: &OsStr) -> bool {
    is_windows_service_directory(name)
        || name.to_str().is_some_and(|name| {
            name.eq_ignore_ascii_case("windows")
                || name.eq_ignore_ascii_case("program files")
                || name.eq_ignore_ascii_case("program files (x86)")
                || name.eq_ignore_ascii_case("programdata")
                || name.eq_ignore_ascii_case(".git")
                || name.eq_ignore_ascii_case("desktop.ini")
                || name.eq_ignore_ascii_case("thumbs.db")
        })
}

/// Скрытый по имени элемент (ведущая точка).
fn is_dot_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

/// Атрибут `FILE_ATTRIBUTE_HIDDEN` (0x2) самой записи.
fn has_hidden_attribute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        let wide_path = to_wide(path);
        // SAFETY: строка завершается NUL и живёт на время вызова.
        let attributes = unsafe { GetFileAttributesW(wide_path.as_ptr()) };
        attributes != u32::MAX && attributes & FILE_ATTRIBUTE_HIDDEN != 0
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Рекурсивно обходит `root` и возвращает только обычные видеофайлы,
/// прошедшие фильтры по расширению, размеру и доступности времени изменения.
///
/// Символические ссылки не раскрываются и не считаются файлами. Расширение
/// проверяется по имени из записи каталога до обращения к метаданным файла;
/// посторонние типы файлов отсеиваются на этом же этапе. Пустой файл
/// невозможно распознать без запроса его длины, поэтому такие файлы
/// отсеиваются сразу после получения метаданных, до любого чтения содержимого.
/// Служебные каталоги Windows (`$RECYCLE.BIN` и `System Volume Information`)
/// не обходятся: их файлы не являются обычными кандидатами на удаление.
///
/// Ошибки обхода и метаданных выводятся в stderr и не прерывают сканирование.
pub fn scan_directory(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
) -> Result<ScanOutcome> {
    scan_directory_with_progress(
        root,
        allowed_extensions,
        min_size_bytes,
        &Progress::disabled(),
    )
}

/// То же, что [`scan_directory`], но сообщает о ходе обхода в `progress`.
pub fn scan_directory_with_progress(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
    progress: &Progress,
) -> Result<ScanOutcome> {
    scan_directory_with_exclusions(root, allowed_extensions, min_size_bytes, &[], progress)
}

/// То же, что [`scan_directory_with_progress`], но пропускает целые каталоги
/// из `excluded` прямо в `WalkDir::filter_entry`: содержимое исключённых
/// каталогов не читается и не перечисляется.
pub fn scan_directory_with_exclusions(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
    excluded: &[PathBuf],
    progress: &Progress,
) -> Result<ScanOutcome> {
    scan_directory_with_exclusions_and_hidden(
        root,
        allowed_extensions,
        min_size_bytes,
        excluded,
        true,
        progress,
    )
}

/// То же, что [`scan_directory_with_exclusions`], но с флагом `include_hidden`.
///
/// При `include_hidden == true` скрытые файлы и каталоги (атрибут
/// `FILE_ATTRIBUTE_HIDDEN` или ведущая точка в имени) обходятся, но служебные
/// имена (`$RECYCLE.BIN`, `System Volume Information`, `.git`, `desktop.ini`,
/// `thumbs.db`) не обходятся никогда.
pub fn scan_directory_with_exclusions_and_hidden(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
    excluded: &[PathBuf],
    include_hidden: bool,
    progress: &Progress,
) -> Result<ScanOutcome> {
    scan_directory_with_exclusions_for_and_hidden(
        root,
        allowed_extensions,
        min_size_bytes,
        excluded,
        include_hidden,
        progress,
        is_supported_video_extension,
    )
}

/// Универсальный обход для любой вкладки: `supported` проверяет расширение
/// (без точки и без учёта регистра) до запроса метаданных файла.
pub fn scan_directory_with_exclusions_for(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
    excluded: &[PathBuf],
    progress: &Progress,
    supported: fn(&str) -> bool,
) -> Result<ScanOutcome> {
    scan_directory_with_exclusions_for_and_hidden(
        root,
        allowed_extensions,
        min_size_bytes,
        excluded,
        true,
        progress,
        supported,
    )
}

/// То же, что [`scan_directory_with_exclusions_for`], но с флагом
/// `include_hidden`.
pub fn scan_directory_with_exclusions_for_and_hidden(
    root: &Path,
    allowed_extensions: Option<&HashSet<String>>,
    min_size_bytes: u64,
    excluded: &[PathBuf],
    include_hidden: bool,
    progress: &Progress,
    supported: fn(&str) -> bool,
) -> Result<ScanOutcome> {
    let root_metadata = fs::symlink_metadata(root)
        .with_context(|| format!("не удалось получить сведения о каталоге {}", root.display()))?;
    if root_metadata.file_type().is_symlink() {
        bail!(
            "корневой путь {} является символической ссылкой; укажите реальный каталог",
            root.display()
        );
    }
    if !root_metadata.is_dir() {
        bail!("путь {} не является каталогом", root.display());
    }
    if path_is_reparse_point(root) {
        bail!(
            "корневой путь {} является reparse-точкой (символической ссылкой или junction); укажите реальный каталог",
            root.display()
        );
    }

    // Абсолютный путь делает вывод однозначным и не зависит от текущего каталога.
    // canonicalize здесь не нужен: он раскрыл бы символические ссылки в пути.
    let root = std::path::absolute(root)
        .with_context(|| format!("не удалось определить абсолютный путь {}", root.display()))?;

    progress.begin_stage(Stage::Scan, None, None);

    let mut files = Vec::new();
    let mut stats = ScanStats::default();
    let mut diagnostics = ScanDiagnostics::default();
    let skipped_system_dirs = std::cell::Cell::new(0_u64);
    let excluded_keys: Vec<String> = excluded.iter().map(|path| path_key(path)).collect();

    let entries = WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name();
            // Корень обхода выбран пользователем явно: ни встроенная защита
            // ОС, ни служебные имена не должны отбрасывать саму корневую
            // запись (иначе явный выбор `C:\Windows` давал бы пустой обход).
            let is_root = entry.depth() == 0;
            if !is_root && is_protected_windows_system_dir(entry.path()) {
                if entry.file_type().is_dir() {
                    skipped_system_dirs.set(skipped_system_dirs.get().saturating_add(1));
                }
                return false;
            }
            if !is_root && is_protected_name(name) {
                if entry.file_type().is_dir() && is_windows_service_directory(name) {
                    skipped_system_dirs.set(skipped_system_dirs.get().saturating_add(1));
                }
                return false;
            }
            // Сам корень обхода выбран пользователем явно. У корня диска
            // Windows (`D:\` и т. п.) часто стоят атрибуты HIDDEN | SYSTEM,
            // поэтому проверка скрытости не должна отбрасывать корневую
            // запись: иначе WalkDir вернёт пустой список за доли секунды,
            // даже если внутри диска есть файлы. Скрытые вложенные элементы
            // по-прежнему фильтруются при `include_hidden == false`.
            if !is_root
                && !include_hidden
                && (is_dot_hidden(name) || has_hidden_attribute(entry.path()))
            {
                return false;
            }
            if entry.file_type().is_dir() {
                if is_excluded_directory(entry.path(), &excluded_keys) {
                    return false;
                }
                // Junction и прочие reparse-каталоги не обходим, даже если
                // WalkDir считает их обычными каталогами.
                if path_is_reparse_point(entry.path()) {
                    return false;
                }
            }
            true
        });

    for entry in entries {
        if progress.is_cancelled() {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                stats.walk_errors += 1;
                progress.clear();
                eprintln!("Предупреждение: ошибка обхода каталога: {error}");
                continue;
            }
        };

        // file_type() у WalkDir не следует по ссылкам. Символические ссылки
        // (в том числе на каталоги и видео) игнорируются; вложенные каталоги
        // обходчик посещает самостоятельно.
        let file_type = entry.file_type();
        if file_type.is_file() {
            progress.add_file();
        }
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if path_is_reparse_point(entry.path()) {
            continue;
        }

        diagnostics.visited_files += 1;
        let path = entry.path();

        // Фильтр расширений стоит ДО symlink_metadata и любого открытия файла:
        // для текстов, картинок, архивов и прочих типов метаданные размера
        // и содержимое не запрашиваются.
        let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
            diagnostics.skipped_by_ext += 1;
            continue;
        };
        if !supported(extension) {
            diagnostics.skipped_by_ext += 1;
            continue;
        }
        if let Some(allowed) = allowed_extensions {
            if !allowed
                .iter()
                .any(|item| item.eq_ignore_ascii_case(extension))
            {
                diagnostics.skipped_by_ext += 1;
                continue;
            }
        }

        stats.video_files_found += 1;

        // symlink_metadata не следует по ссылке: если файл подменили ссылкой
        // между обходом и этим запросом, он будет пропущен.
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                stats.metadata_errors += 1;
                progress.clear();
                eprintln!(
                    "Предупреждение: не удалось получить метаданные {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            continue;
        }

        let size = metadata.len();
        if size == 0 {
            stats.skipped_empty += 1;
            diagnostics.skipped_by_size += 1;
            continue;
        }
        if size < min_size_bytes {
            stats.skipped_small += 1;
            diagnostics.skipped_by_size += 1;
            continue;
        }

        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(error) => {
                stats.metadata_errors += 1;
                progress.clear();
                eprintln!(
                    "Предупреждение: не удалось получить время изменения {}: {error}",
                    path.display()
                );
                continue;
            }
        };

        stats.scanned_videos += 1;
        diagnostics.matched_files += 1;
        progress.add_video();
        progress.add_bytes(size);
        let _ = cached_hard_link_info(path);
        let _ = cached_file_attribute_flags(path);
        files.push(FileInfo {
            path: path.to_path_buf(),
            size,
            modified,
        });
    }

    stats.skipped_system_dirs = skipped_system_dirs.get();
    files.sort_unstable_by(|left, right| left.path.cmp(&right.path));

    Ok(ScanOutcome {
        files,
        stats,
        diagnostics,
    })
}

/// Единый ключ пути для сравнения исключений: абсолютный путь, прямые слэши
/// заменены на обратные, регистр понижен (Windows не различает регистр), а
/// завершающий разделитель отброшен, чтобы `C:\Foo` и `c:/foo/` совпадали.
fn path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = absolute.to_string_lossy().replace('/', "\\").to_lowercase();
    while key.len() > 2 && key.ends_with('\\') {
        key.pop();
    }
    key
}

fn is_excluded_directory(path: &Path, excluded_keys: &[String]) -> bool {
    if excluded_keys.is_empty() {
        return false;
    }
    let key = path_key(path);
    excluded_keys.iter().any(|excluded| {
        key == *excluded
            || key
                .strip_prefix(excluded)
                .is_some_and(|tail| tail.starts_with('\\'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn add_file_attributes(path: &Path, extra: u32) {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let attributes = fs::symlink_metadata(path).unwrap().file_attributes();
        // SAFETY: строка завершается NUL и живёт на время вызова.
        let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes | extra) };
        assert_ne!(ok, 0);
    }

    #[cfg(windows)]
    fn set_hidden(path: &Path) {
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        add_file_attributes(path, FILE_ATTRIBUTE_HIDDEN);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "video_dupes_scan_{label}_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn hard_link_info_reports_same_identity_and_link_count() {
        let directory = TempDir::new("hardlink_info");
        let original = directory.path().join("original.mp4");
        let linked = directory.path().join("linked.mp4");
        fs::write(&original, vec![4_u8; 512]).unwrap();
        if let Err(error) = fs::hard_link(&original, &linked) {
            eprintln!("Пропуск: ФС не поддерживает жёсткие ссылки: {error}");
            return;
        }

        let original_info = hard_link_info(&original).unwrap();
        let linked_info = hard_link_info(&linked).unwrap();
        assert_eq!(original_info.identity(), linked_info.identity());
        assert_eq!(
            file_identity(&original).unwrap(),
            file_identity(&linked).unwrap()
        );
        assert!(original_info.links >= 2);
        assert!(original_info.is_hard_link);
        assert!(!original_info.is_reparse_point);
        assert!(!original_info.is_directory);
        assert_eq!(original_info.size, 512);
        assert!(original_info.same_file(&linked_info));

        fs::remove_file(&linked).unwrap();
        let alone = hard_link_info(&original).unwrap();
        assert_eq!(alone.links, 1);
        assert!(!alone.is_hard_link);
        assert_eq!(alone.identity(), original_info.identity());

        let file = FileInfo {
            path: original.clone(),
            size: alone.size,
            modified: fs::metadata(&original).unwrap().modified().unwrap(),
        };
        assert!(!file.is_hard_link());
        assert_eq!(file.hard_link_info().unwrap().identity(), alone.identity());
    }

    #[cfg(windows)]
    #[test]
    fn junction_is_a_reparse_point_and_is_not_traversed() {
        let directory = TempDir::new("junction");
        let real = directory.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let clip = real.join("clip.mp4");
        fs::write(&clip, b"not a real video, just bytes").unwrap();
        let junction = directory.path().join("alias");

        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(&real)
            .status();
        if !matches!(status, Ok(status) if status.success()) || !junction.exists() {
            eprintln!("Пропуск: не удалось создать junction для проверки reparse");
            return;
        }

        let junction_info = hard_link_info(&junction).unwrap();
        assert!(junction_info.is_reparse_point);
        assert!(junction_info.is_directory);
        assert!(!junction_info.is_hard_link);

        let outcome = scan_directory(directory.path(), None, 0).unwrap();
        let found: Vec<&Path> = outcome
            .files
            .iter()
            .map(|file| file.path.as_path())
            .collect();
        assert_eq!(found, [clip.as_path()], "содержимое junction не обходится");
        assert_eq!(outcome.stats.scanned_videos, 1);

        let error = scan_directory(&junction, None, 0).expect_err("root-junction отвергается");
        let message = error.to_string();
        assert!(
            message.contains("reparse") || message.contains("символической ссылкой"),
            "{message}"
        );

        let _ = fs::remove_dir(&junction);
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_fallback_uses_unique_identity_and_no_hardlinks() {
        let directory = TempDir::new("fallback");
        let first = directory.path().join("first.mp4");
        let second = directory.path().join("second.mp4");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();

        let first_info = hard_link_info(&first).unwrap();
        let second_info = hard_link_info(&second).unwrap();
        assert_eq!(first_info.links, 1);
        assert_eq!(second_info.links, 1);
        assert!(!first_info.is_hard_link);
        assert!(!first_info.is_reparse_point);
        assert_ne!(first_info.identity(), second_info.identity());
    }

    #[cfg(windows)]
    #[test]
    fn hidden_attribute_file_is_skipped_unless_include_hidden() {
        let directory = TempDir::new("hidden_flag");
        fs::write(directory.path().join("visible.mp4"), b"visible").unwrap();
        let hidden_file = directory.path().join("hidden.mp4");
        fs::write(&hidden_file, b"hidden").unwrap();
        set_hidden(&hidden_file);
        let dot_dir = directory.path().join(".dot-dir");
        fs::create_dir_all(&dot_dir).unwrap();
        fs::write(dot_dir.join("inside.mp4"), b"dot").unwrap();
        let attr_dir = directory.path().join("attr-hidden-dir");
        fs::create_dir_all(&attr_dir).unwrap();
        fs::write(attr_dir.join("inside.mp4"), b"attr").unwrap();
        set_hidden(&attr_dir);

        let skipped = scan_directory_with_exclusions_and_hidden(
            directory.path(),
            None,
            0,
            &[],
            false,
            &Progress::disabled(),
        )
        .unwrap();
        assert_eq!(skipped.files.len(), 1);
        assert_eq!(
            skipped.files[0].path.file_name().unwrap(),
            OsStr::new("visible.mp4")
        );

        let included = scan_directory_with_exclusions_and_hidden(
            directory.path(),
            None,
            0,
            &[],
            true,
            &Progress::disabled(),
        )
        .unwrap();
        let names: HashSet<&OsStr> = included
            .files
            .iter()
            .map(|file| file.path.file_name().unwrap())
            .collect();
        for name in ["visible.mp4", "hidden.mp4", "inside.mp4"] {
            assert!(names.contains(OsStr::new(name)), "{name} не найден");
        }
        assert_eq!(included.files.len(), 4);
    }

    #[cfg(windows)]
    #[test]
    fn default_scan_includes_hidden_and_readonly_files_and_directories() {
        let directory = TempDir::new("hidden_readonly_default");
        let hidden_file = directory.path().join("hidden.mp4");
        fs::write(&hidden_file, b"hidden").unwrap();
        set_hidden(&hidden_file);
        let readonly_file = directory.path().join("readonly.mp4");
        fs::write(&readonly_file, b"readonly").unwrap();
        add_file_attributes(&readonly_file, 0x1);
        let hidden_dir = directory.path().join("hidden-dir");
        fs::create_dir_all(&hidden_dir).unwrap();
        fs::write(hidden_dir.join("inside-hidden.mp4"), b"inside").unwrap();
        set_hidden(&hidden_dir);
        let readonly_dir = directory.path().join("readonly-dir");
        fs::create_dir_all(&readonly_dir).unwrap();
        fs::write(readonly_dir.join("inside-readonly.mp4"), b"inside").unwrap();
        add_file_attributes(&readonly_dir, 0x1);

        let outcome = scan_directory(directory.path(), None, 0).unwrap();
        let names: HashSet<&OsStr> = outcome
            .files
            .iter()
            .map(|file| file.path.file_name().unwrap())
            .collect();
        for name in [
            "hidden.mp4",
            "readonly.mp4",
            "inside-hidden.mp4",
            "inside-readonly.mp4",
        ] {
            assert!(names.contains(OsStr::new(name)), "{name} не найден");
        }
        assert_eq!(outcome.files.len(), 4);
        assert_eq!(
            cached_file_attribute_flags(&hidden_file),
            FileAttributeFlags {
                hidden: true,
                readonly: false
            }
        );
        assert_eq!(
            cached_file_attribute_flags(&readonly_file),
            FileAttributeFlags {
                hidden: false,
                readonly: true
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn hidden_system_root_directory_is_not_filtered_when_include_hidden_false() {
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
        let directory = TempDir::new("hidden_system_root");
        let visible = directory.path().join("inside.mp4");
        fs::write(&visible, b"visible").unwrap();
        let hidden = directory.path().join("hidden.mp4");
        fs::write(&hidden, b"hidden").unwrap();
        set_hidden(&hidden);
        // Имитируем корень диска Windows (например, D:\): атрибуты
        // HIDDEN | SYSTEM стоят на самом корне, по которому идёт обход.
        add_file_attributes(
            directory.path(),
            FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
        );

        let outcome = scan_directory_with_exclusions_and_hidden(
            directory.path(),
            None,
            0,
            &[],
            false,
            &Progress::disabled(),
        )
        .unwrap();
        let found: Vec<&Path> = outcome
            .files
            .iter()
            .map(|file| file.path.as_path())
            .collect();
        assert_eq!(found, [visible.as_path()]);
        assert_eq!(outcome.stats.scanned_videos, 1);
        assert_eq!(outcome.stats.video_files_found, 1);
    }

    #[cfg(windows)]
    #[test]
    fn protected_names_never_scanned_even_with_include_hidden() {
        let directory = TempDir::new("protected_names");
        for folder in ["$RECYCLE.BIN", "System Volume Information", ".git"] {
            let dir = directory.path().join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("leak.mp4"), b"leak").unwrap();
        }
        for name in ["desktop.ini", "thumbs.db"] {
            fs::write(directory.path().join(name), b"protected").unwrap();
        }
        let visible = directory.path().join("visible.mp4");
        fs::write(&visible, b"visible").unwrap();

        let outcome = scan_directory_with_exclusions_for_and_hidden(
            directory.path(),
            None,
            0,
            &[],
            true,
            &Progress::disabled(),
            |_| true,
        )
        .unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].path, visible);
    }

    #[test]
    fn built_in_windows_guard_covers_system_dirs_and_internals() {
        for folder in [
            "Windows",
            "$WINDOWS.~BT",
            "$Windows.~WS",
            "Windows.old",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "System Volume Information",
            "$RECYCLE.BIN",
            "Recovery",
            "Boot",
            "PerfLogs",
        ] {
            assert!(
                is_protected_windows_system_dir(&Path::new(r"C:\").join(folder)),
                "C:\\{folder} должен быть защищён"
            );
            assert!(
                is_protected_windows_system_dir(&Path::new(r"D:\").join(folder)),
                "D:\\{folder} должен быть защищён"
            );
        }
        for internal in ["WinSxS", "System32", "SysWOW64"] {
            assert!(is_protected_windows_system_dir(
                &Path::new(r"C:\Windows").join(internal)
            ));
        }
        assert!(!is_protected_windows_system_dir(Path::new(
            r"C:\Windows\Resources"
        )));
        assert!(!is_protected_windows_system_dir(Path::new(r"C:\Users")));
        assert!(!is_protected_windows_system_dir(Path::new(
            r"D:\Backup\Windows"
        )));
        assert!(!is_protected_windows_system_dir(Path::new(
            r"D:\Backup\WinSxS"
        )));
    }

    #[test]
    fn diagnostics_count_visited_matched_size_and_extension_skips() {
        let directory = TempDir::new("diagnostics");
        fs::write(directory.path().join("ok.mp4"), vec![7_u8; 64]).unwrap();
        fs::write(directory.path().join("small.mp4"), vec![1_u8; 4]).unwrap();
        fs::write(directory.path().join("empty.mp4"), []).unwrap();
        fs::write(directory.path().join("notes.txt"), b"plain text").unwrap();
        fs::write(directory.path().join("no_extension"), b"no extension").unwrap();

        let outcome = scan_directory(directory.path(), None, 16).unwrap();
        assert_eq!(outcome.files.len(), 1);
        let diagnostics = outcome.diagnostics;
        assert_eq!(diagnostics.visited_files, 5);
        assert_eq!(diagnostics.matched_files, 1);
        assert_eq!(diagnostics.skipped_by_size, 2);
        assert_eq!(diagnostics.skipped_by_ext, 2);
        // Старые счётчики остаются согласованными с новой воронкой.
        assert_eq!(outcome.stats.video_files_found, 3);
        assert_eq!(outcome.stats.scanned_videos, 1);
        assert_eq!(outcome.stats.skipped_empty, 1);
        assert_eq!(outcome.stats.skipped_small, 1);
    }

    #[test]
    fn diagnostics_count_disallowed_extension_as_extension_skip() {
        let directory = TempDir::new("diagnostics_allowed");
        fs::write(directory.path().join("clip.mp4"), vec![3_u8; 32]).unwrap();
        fs::write(directory.path().join("notes.txt"), b"plain text").unwrap();
        let allowed: HashSet<String> = ["mp4".to_string()].into_iter().collect();

        let outcome = scan_directory_with_exclusions_for_and_hidden(
            directory.path(),
            Some(&allowed),
            1,
            &[],
            false,
            &Progress::disabled(),
            |_| true,
        )
        .unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.diagnostics.visited_files, 2);
        assert_eq!(outcome.diagnostics.matched_files, 1);
        assert_eq!(outcome.diagnostics.skipped_by_ext, 1);
        assert_eq!(outcome.diagnostics.skipped_by_size, 0);
    }

    #[test]
    fn empty_result_messages_explain_each_zero_case() {
        let nothing = ScanDiagnostics::default();
        assert_eq!(
            nothing.empty_result_message(),
            "В выбранных папках не найдено доступных файлов. Проверьте, выбраны ли диски или папки в блоке „Источники“ слева."
        );

        let only_small = ScanDiagnostics {
            visited_files: 12,
            matched_files: 0,
            skipped_by_size: 9,
            skipped_by_ext: 3,
        };
        assert_eq!(
            only_small.empty_result_message(),
            "Просмотрено файлов: 12. Подходящих по размеру: 0 (отсеяно фильтром „Мин. размер“: 9 шт.). Попробуйте уменьшить порог минимального размера слева."
        );

        let wrong_format = ScanDiagnostics {
            visited_files: 12,
            matched_files: 0,
            skipped_by_size: 0,
            skipped_by_ext: 12,
        };
        assert_eq!(
            wrong_format.empty_result_message(),
            "Просмотрено файлов: 12, но файлов нужного формата для этой вкладки не найдено. Попробуйте переключиться на другую вкладку (Фото, Видео, Музыка или Документы)."
        );

        let unique = ScanDiagnostics {
            visited_files: 20,
            matched_files: 7,
            skipped_by_size: 3,
            skipped_by_ext: 10,
        };
        assert_eq!(
            unique.empty_result_message(),
            "Просмотрено файлов: 20 (подходящих: 7) — все файлы уникальны, дубликаты не обнаружены."
        );
    }
}
