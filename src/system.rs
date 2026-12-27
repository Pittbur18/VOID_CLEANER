//! Безопасная очистка системного диска: строго перечисленные категории,
//! автоопределение системного тома и профиля пользователя, фильтрация
//! кандидатов на удаление и устойчивое к блокировкам удаление файлов.

use std::env;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use walkdir::WalkDir;

use crate::removal::{
    RemovalFailureKind, RemovalMode, RemovalOutcome, remove_scanned_file_detailed,
};
use crate::scan::FileInfo;

/// Файлы TEMP моложе 24 часов не трогаем: их могут держать активные
/// процессы, браузеры, установщики и драйверы.
pub const TEMP_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Сколько самых крупных файлов категории показывать в раскрытом списке.
pub const TOP_FILES_LIMIT: usize = 12;
/// Порог «крупной» папки для предпросмотра осиротевших данных (1 ГиБ).
pub const ORPHAN_MIN_BYTES: u64 = 1024 * 1024 * 1024;
/// Папка считается неактивной, если внутри нет файлов моложе 180 дней.
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// Предохранитель для предпросмотра: слишком большие деревья не обходим
/// целиком и не помечаем как осиротевшие.
const ORPHAN_SCAN_MAX_ENTRIES: u64 = 150_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SystemCategory {
    Temp,
    GpuCache,
    Thumbnails,
    ErrorDumps,
    WindowsUpdate,
    RecycleBin,
    /// Тяжёлые кэши разработки, шейдеров и лаунчеров. Новая категория
    /// выключена по умолчанию; каталоги сборки дополнительно требуют
    /// явной отметки каждого кандидата.
    DevCaches,
}

impl SystemCategory {
    pub const ALL: [Self; 7] = [
        Self::Temp,
        Self::GpuCache,
        Self::Thumbnails,
        Self::ErrorDumps,
        Self::WindowsUpdate,
        Self::RecycleBin,
        Self::DevCaches,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Temp => 0,
            Self::GpuCache => 1,
            Self::Thumbnails => 2,
            Self::ErrorDumps => 3,
            Self::WindowsUpdate => 4,
            Self::RecycleBin => 5,
            Self::DevCaches => 6,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Temp => "ВРЕМЕННЫЕ ФАЙЛЫ (TEMP)",
            Self::GpuCache => "КЭШ ШЕЙДЕРОВ GPU (NVIDIA / AMD / DIRECTX)",
            Self::Thumbnails => "КЭШ ЭСКИЗОВ ПРОВОДНИКА WINDOWS",
            Self::ErrorDumps => "ДАМПЫ СБОЕВ И ОТЧЁТЫ ОБ ОШИБКАХ (WER)",
            Self::WindowsUpdate => "КЭШ ЗАГРУЗОК ЦЕНТРА ОБНОВЛЕНИЙ WINDOWS",
            Self::RecycleBin => "СИСТЕМНАЯ КОРЗИНА ($Recycle.Bin)",
            Self::DevCaches => "ТЯЖЁЛЫЕ КЭШИ РАЗРАБОТКИ, ШЕЙДЕРОВ И ЛАУНЧЕРОВ",
        }
    }

    /// Короткое название категории для компактных строк и графиков.
    pub fn short_title(self) -> &'static str {
        match self {
            Self::Temp => "TEMP",
            Self::GpuCache => "Кэш GPU",
            Self::Thumbnails => "Эскизы",
            Self::ErrorDumps => "Дампы",
            Self::WindowsUpdate => "Центр обновлений",
            Self::RecycleBin => "Корзина",
            Self::DevCaches => "Кэши разработки",
        }
    }

    /// Описание безопасности категории для карточки в интерфейсе.
    pub fn safety(self) -> &'static str {
        match self {
            Self::Temp => {
                "Безопасно: только файлы старше 24 часов. Свежие файлы активных программ и установщиков не затрагиваются."
            }
            Self::GpuCache => {
                "Безопасно: драйверы заново создадут кэш шейдеров при необходимости. Возможна короткая подгрузка при первом запуске игр."
            }
            Self::Thumbnails => {
                "Безопасно: Проводник заново построит миниатюры. Удаляются только файлы thumbcache_*.db и iconcache_*.db."
            }
            Self::ErrorDumps => {
                "Безопасно: дампы и отчёты об уже завершённых сбоях не нужны для работы системы."
            }
            Self::WindowsUpdate => {
                "Безопасно, очищает только скачанные установщики. При необходимости Центр обновлений загрузит их снова."
            }
            Self::RecycleBin => {
                "Безопасно: очищает только корзину — файлы будут удалены безвозвратно, минуя её. Остальные папки не затрагиваются."
            }
            Self::DevCaches => {
                "Осторожно: очищаются только перечисленные кэши шейдеров и лаунчеров, плюс отдельно отмеченные каталоги сборки в выбранных вами папках. Всё перемещается в корзину Windows; заблокированные файлы пропускаются. Папки из списка «только предпросмотр» никогда не удаляются."
            }
        }
    }

    /// Галочка по умолчанию: кэш обновлений и новая категория выключены,
    /// остальные категории включены (поведение прежних шести сохранено).
    pub fn default_selected(self) -> bool {
        !matches!(self, Self::WindowsUpdate | Self::DevCaches)
    }
}

/// Конкретные безопасные каталоги, вычисленные из окружения.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemLocations {
    pub system_drive: PathBuf,
    pub temp_dirs: Vec<PathBuf>,
    pub gpu_cache_dirs: Vec<PathBuf>,
    pub thumbnail_dirs: Vec<PathBuf>,
    pub wer_dirs: Vec<PathBuf>,
    pub update_dirs: Vec<PathBuf>,
    /// Корни `%LOCALAPPDATA%` / `%APPDATA%` для только предпросматриваемых
    /// «осиротевших» папок. Никогда не используются как цели удаления.
    pub local_app_data: PathBuf,
    pub roaming_app_data: PathBuf,
    /// Каталог `%ProgramData%` (для белого списка `NVIDIA Corporation\NV_Cache`).
    pub program_data: PathBuf,
    /// Выбранные пользователем корни разработки. Список отдельный от
    /// медиа-фильтров; очистка идёт только внутри этих папок.
    pub dev_roots: Vec<PathBuf>,
}

impl SystemLocations {
    /// Автоопределение: `SystemDrive` (по умолчанию `C:\`), профиль через
    /// `LOCALAPPDATA` / `TEMP` / `ProgramData`.
    pub fn detect() -> Self {
        let drive = system_drive_from(env::var("SystemDrive").ok().as_deref());
        let local = env_path("LOCALAPPDATA")
            .or_else(|| {
                env_path("USERPROFILE").map(|profile| profile.join("AppData").join("Local"))
            })
            .unwrap_or_else(|| {
                drive
                    .join("Users")
                    .join("Default")
                    .join("AppData")
                    .join("Local")
            });
        let temp = env_path("TEMP").unwrap_or_else(|| local.join("Temp"));
        let program_data = env_path("ProgramData").unwrap_or_else(|| drive.join("ProgramData"));
        let profile = env_path("USERPROFILE").unwrap_or_else(|| {
            local
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| drive.join("Users").join("Default"))
        });
        let roaming =
            env_path("APPDATA").unwrap_or_else(|| profile.join("AppData").join("Roaming"));
        let windows = drive.join("Windows");
        let nvidia = local.join("NVIDIA");
        let wer = program_data.join("Microsoft").join("Windows").join("WER");
        Self {
            temp_dirs: dedupe(vec![temp, windows.join("Temp")]),
            gpu_cache_dirs: dedupe(vec![
                nvidia.join("DXCache"),
                nvidia.join("GLCache"),
                program_data.join("NVIDIA Corporation").join("NV_Cache"),
                local.join("AMD").join("DxCache"),
                local.join("D3DSCache"),
            ]),
            thumbnail_dirs: vec![local.join("Microsoft").join("Windows").join("Explorer")],
            wer_dirs: dedupe(vec![
                local.join("CrashDumps"),
                wer.join("ReportArchive"),
                wer.join("ReportQueue"),
            ]),
            update_dirs: vec![windows.join("SoftwareDistribution").join("Download")],
            system_drive: drive,
            local_app_data: local,
            roaming_app_data: roaming,
            program_data,
            dev_roots: Vec::new(),
        }
    }

    /// Список папок категории для отображения и обхода.
    pub fn folders(&self, category: SystemCategory) -> Vec<PathBuf> {
        match category {
            SystemCategory::Temp => self.temp_dirs.clone(),
            SystemCategory::GpuCache => self.gpu_cache_dirs.clone(),
            SystemCategory::Thumbnails => self.thumbnail_dirs.clone(),
            SystemCategory::ErrorDumps => self.wer_dirs.clone(),
            SystemCategory::WindowsUpdate => self.update_dirs.clone(),
            SystemCategory::RecycleBin => {
                vec![self.system_drive.join("$Recycle.Bin")]
            }
            SystemCategory::DevCaches => self.dev_cache_dirs(),
        }
    }

    /// Строгий белый список безопасных подкаталогов для кэшей шейдеров и
    /// лаунчеров. Сюда не входят уже охваченные категорией `GpuCache`
    /// `NVIDIA\DXCache`, `NVIDIA\GLCache`, `NVIDIA Corporation\NV_Cache`,
    /// `AMD\DxCache` и `D3DSCache`, а также целые каталоги Steam/Epic.
    pub fn dev_cache_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if self.local_app_data.is_absolute() {
            let local = &self.local_app_data;
            dirs.push(local.join("AMD").join("GLCache"));
            dirs.push(local.join("AMD").join("DxcCache"));
            dirs.push(local.join("Microsoft").join("DirectX Shader Cache"));
            for name in ["htmlcache", "appcache", "httpcache"] {
                dirs.push(local.join("Steam").join(name));
            }
            let saved = local.join("EpicGamesLauncher").join("Saved");
            dirs.push(saved.join("webcache"));
            dirs.push(saved.join("shadercache"));
            // Версии CEF-кэша Epic: только `webcache` и `webcache_<цифры>`
            // непосредственно внутри `Saved`.
            if let Ok(entries) = fs::read_dir(&saved) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    let is_versioned = name.strip_prefix("webcache_").is_some_and(|tail| {
                        !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit())
                    });
                    if is_versioned {
                        dirs.push(entry.path());
                    }
                }
            }
        }
        dedupe(dirs)
    }

    /// Проверка, что каталог входит в белый список новых кэшей. Нужна как
    /// дополнительный барьер перед обходом и удалением.
    pub fn is_whitelisted_dev_cache_root(&self, path: &Path) -> bool {
        let key = normalized_key(path);
        self.dev_cache_dirs()
            .iter()
            .any(|allowed| normalized_key(allowed) == key)
    }

    /// Корни, среди прямых дочерних каталогов которых ищется только
    /// предпросмотр осиротевших данных.
    pub fn orphan_preview_roots(&self) -> Vec<PathBuf> {
        dedupe(vec![
            self.local_app_data.clone(),
            self.roaming_app_data.clone(),
        ])
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn dedupe(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut result: Vec<PathBuf> = Vec::new();
    for path in paths {
        let key = normalized_key(&path);
        if !result
            .iter()
            .any(|existing| normalized_key(existing) == key)
        {
            result.push(path);
        }
    }
    result
}

/// Корень системного тома из значения `SystemDrive` (по умолчанию `C:\`).
pub fn system_drive_from(value: Option<&str>) -> PathBuf {
    let Some(raw) = value else {
        return PathBuf::from("C:\\");
    };
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return PathBuf::from(format!("{trimmed}\\"));
    }
    PathBuf::from("C:\\")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CategoryScan {
    pub files: u64,
    pub bytes: u64,
    pub top_files: Vec<FileEntry>,
    pub errors: u64,
}

/// Вид каталога сборки, найденного в выбранном пользователем корне.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DevBuildKind {
    NodeModules,
    CargoTarget,
    Gradle,
    PythonCache,
    VirtualEnv,
}

impl DevBuildKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::NodeModules => "node_modules",
            Self::CargoTarget => "Rust target (рядом Cargo.toml)",
            Self::Gradle => ".gradle",
            Self::PythonCache => "__pycache__",
            Self::VirtualEnv => ".venv",
        }
    }
}

/// Кандидат на ручную очистку: каталог сборки внутри выбранного корня.
/// Никогда не отмечается автоматически.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevBuildCandidate {
    pub path: PathBuf,
    pub root: PathBuf,
    pub kind: DevBuildKind,
    pub bytes: u64,
    pub files: u64,
    pub last_activity: Option<SystemTime>,
    /// Всегда `false`: UI обязан получить отдельную явную отметку.
    pub default_selected: bool,
}

/// Только предпросматриваемая «осиротевшая» папка. Удалять её приложение
/// не умеет и никогда не будет: структура не передаётся в очистку.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanFolder {
    pub path: PathBuf,
    pub bytes: u64,
    pub files: u64,
    pub last_activity: Option<SystemTime>,
    pub age_days: u64,
    pub reason: String,
}

/// Порог и возраст для консервативного предпросмотра осиротевших папок.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrphanPolicy {
    pub min_bytes: u64,
    pub min_age: Duration,
}

impl Default for OrphanPolicy {
    fn default() -> Self {
        Self {
            min_bytes: ORPHAN_MIN_BYTES,
            min_age: ORPHAN_MIN_AGE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanVerdict {
    pub age_days: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct SystemScan {
    pub categories: [CategoryScan; 7],
    pub free_bytes: u64,
    pub total_bytes: u64,
    /// Каталоги сборки в выбранных пользователем корнях. Только для ручной
    /// поштучной отметки; в `CategoryScan` и `selected_bytes` не входят.
    pub dev_build_candidates: Vec<DevBuildCandidate>,
    /// Только предпросмотр: эти пути никогда не попадают в очистку.
    pub orphan_preview: Vec<OrphanFolder>,
    /// Был ли выполнен (только по явной кнопке) тяжёлый предпросмотр.
    pub orphan_preview_scanned: bool,
}

impl SystemScan {
    pub fn category(&self, category: SystemCategory) -> &CategoryScan {
        &self.categories[category.index()]
    }

    pub fn total_bytes(&self) -> u64 {
        self.categories
            .iter()
            .map(|category| category.bytes)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn total_files(&self) -> u64 {
        self.categories
            .iter()
            .map(|category| category.files)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn selected_bytes(&self, selected: &[bool; 7]) -> u64 {
        SystemCategory::ALL
            .iter()
            .filter(|category| selected[category.index()])
            .map(|category| self.category(*category).bytes)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn selected_files(&self, selected: &[bool; 7]) -> u64 {
        SystemCategory::ALL
            .iter()
            .filter(|category| selected[category.index()])
            .map(|category| self.category(*category).files)
            .fold(0_u64, u64::saturating_add)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CategoryClean {
    pub freed_bytes: u64,
    pub freed_files: u64,
    pub skipped_locked: u64,
    pub skipped_other: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub freed_bytes: u64,
    pub freed_files: u64,
    pub skipped_locked: u64,
    pub skipped_other: u64,
    /// Файлы, которые не были тронуты базовым фильтром данных браузеров.
    pub skipped_protected: u64,
    /// Сколько байт новой категории перенесено в корзину (место освободится
    /// после её очистки). Входит и в `freed_bytes` как «убрано с исходного места».
    pub trashed_bytes: u64,
    pub per_category: [CategoryClean; 7],
}

impl CleanReport {
    pub fn category(&self, category: SystemCategory) -> CategoryClean {
        self.per_category[category.index()]
    }
}

// ---------------------------------------------------------------------------
// Безопасные пути и фильтрация
// ---------------------------------------------------------------------------

/// Нормализованный ключ пути: нижний регистр, прямые слэши, без `.`.
fn normalized_key(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                out.push_str(&prefix.as_os_str().to_string_lossy().to_lowercase())
            }
            Component::RootDir => out.push('\\'),
            Component::CurDir => {}
            Component::ParentDir => out.push_str("\\.."),
            Component::Normal(name) => {
                if !out.is_empty() && !out.ends_with('\\') {
                    out.push('\\');
                }
                out.push_str(&name.to_string_lossy().to_lowercase());
            }
        }
    }
    out.replace('/', "\\")
}

/// `candidate` строго внутри `root` (сам корень и пути вне него — нет).
pub fn is_within(root: &Path, candidate: &Path) -> bool {
    // Никаких «..»: путь с обходом вверх не считается находящимся внутри
    // разрешённого корня, даже если лексически начинается с его префикса.
    if root
        .components()
        .chain(candidate.components())
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let root_key = normalized_key(root);
    let candidate_key = normalized_key(candidate);
    if root_key.is_empty() || candidate_key.len() <= root_key.len() {
        return false;
    }
    candidate_key.starts_with(&root_key)
        && (root_key.ends_with('\\')
            || candidate_key.as_bytes().get(root_key.len()) == Some(&b'\\'))
}

/// Системный корень, который нельзя удалять или выбирать корнем очистки:
/// корень диска, `Windows`, `System32`, `Program Files*`, `ProgramData`,
/// `Users`, `$Recycle.Bin`, `System Volume Information` и т.п.
pub fn is_protected_root(path: &Path) -> bool {
    let key = normalized_key(path);
    if key.is_empty() {
        return true;
    }
    let without_root = key.trim_start_matches('\\');
    let rest = match without_root.split_once('\\') {
        Some((_drive, rest)) => rest,
        None => return true,
    };
    let rest = rest.trim_end_matches('\\');
    if rest.is_empty() {
        return true;
    }
    let parts: Vec<&str> = rest.split('\\').collect();
    match parts[0] {
        "windows" => {
            parts.len() == 1
                || (parts.len() == 2
                    && matches!(
                        parts[1],
                        "system32" | "syswow64" | "winsxs" | "servicing" | "boot" | "resources"
                    ))
        }
        "program files"
        | "program files (x86)"
        | "programdata"
        | "users"
        | "$recycle.bin"
        | "system volume information"
        | "recovery" => parts.len() == 1,
        _ => false,
    }
}

/// Каталоги браузеров и файлы их профилей, которые запрещено трогать всегда.
const BROWSER_DIR_PAIRS: [(&str, &str); 4] = [
    ("google", "chrome"),
    ("microsoft", "edge"),
    ("yandex", "yandexbrowser"),
    ("mozilla", "firefox"),
];
const BROWSER_DIR_SINGLE: [&str; 3] = ["opera software", "bravesoftware", "vivaldi"];
const BROWSER_PROFILE_FILES: [&str; 4] = ["login data", "cookies", "web data", "local state"];

/// Жёсткий фильтр данных браузеров: путь внутри каталога любого из
/// поддерживаемых браузеров либо файл профиля с защищённым именем.
/// Проверка не зависит от пользовательской настройки и применяется всегда.
pub fn is_browser_protected(path: &Path) -> bool {
    let key = normalized_key(path);
    let segments: Vec<&str> = key.split('\\').filter(|part| !part.is_empty()).collect();
    let in_browser_dir = BROWSER_DIR_PAIRS.iter().any(|(vendor, browser)| {
        segments
            .windows(2)
            .any(|pair| pair[0] == *vendor && pair[1] == *browser)
    }) || segments
        .iter()
        .any(|segment| BROWSER_DIR_SINGLE.contains(segment));
    if in_browser_dir {
        return true;
    }
    segments
        .last()
        .is_some_and(|name| BROWSER_PROFILE_FILES.contains(name))
}

/// Единственная точка принятия решения об удалении: кандидат строго внутри
/// разрешённого корня, корень не системный, сам кандидат не защищён и не
/// относится к данным браузеров.
pub fn is_safe_delete_target(root: &Path, candidate: &Path) -> bool {
    !is_protected_root(root)
        && !is_protected_root(candidate)
        && is_within(root, candidate)
        && !is_browser_protected(candidate)
}

/// Защищённый корень разработки: диск, системные каталоги, профиль
/// пользователя целиком, `AppData*`, сетевые пути. Вложенные рабочие папки
/// (например `C:\Users\User\source`) разрешены.
pub fn is_protected_dev_root(path: &Path) -> bool {
    if is_protected_root(path) || !path.is_absolute() {
        return true;
    }
    let key = normalized_key(path);
    let parts: Vec<&str> = key.split('\\').filter(|part| !part.is_empty()).collect();
    let Some(first) = parts.first() else {
        return true;
    };
    if first.len() != 2 || !first.as_bytes()[0].is_ascii_alphabetic() || first.as_bytes()[1] != b':'
    {
        return true;
    }
    let rest = &parts[1..];
    if rest.is_empty() || rest[0] == "windows" {
        return true;
    }
    // Внутри Program Files/ProgramData и служебных каталогов тома корней
    // разработки быть не должно: это установленные/системные данные.
    if matches!(
        rest[0],
        "program files"
            | "program files (x86)"
            | "programdata"
            | "$recycle.bin"
            | "system volume information"
            | "recovery"
    ) {
        return true;
    }
    if rest[0] == "users" {
        // C:\Users\<имя> и всё дерево AppData (включая Local\Programs, Temp).
        if rest.len() <= 2 {
            return true;
        }
        if rest[2] == "appdata" {
            return true;
        }
    }
    false
}

/// Проверяет, что путь действительно можно добавить как корень разработки:
/// абсолютный, существует, каталог, не reparse-точка и не защищённый.
pub fn is_valid_dev_root(path: &Path) -> bool {
    if is_protected_dev_root(path) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.is_dir() && !is_reparse_meta(&meta) && !has_reparse_ancestor(path)
}

/// Есть ли reparse-точка (симлинк/junction) в самом пути или у его предков.
/// Ошибка чтения метаданных трактуется как потенциальная ссылка.
fn has_reparse_ancestor(path: &Path) -> bool {
    let mut current = Some(path);
    while let Some(item) = current {
        let Some(parent) = item.parent() else {
            break;
        };
        match fs::symlink_metadata(item) {
            Ok(meta) => {
                if is_reparse_meta(&meta) {
                    return true;
                }
            }
            Err(_) => return true,
        }
        current = Some(parent);
    }
    false
}

/// `Cargo.toml` в самом каталоге `target` не считается: файл должен лежать
/// рядом с `target` или выше, но не выше выбранного корня.
fn has_cargo_toml_within_root(root: &Path, dir: &Path) -> bool {
    let Some(mut current) = dir.parent() else {
        return false;
    };
    let root_key = normalized_key(root);
    loop {
        if normalized_key(current) == root_key {
            return current.join("Cargo.toml").is_file();
        }
        if !is_within(root, current) {
            return false;
        }
        if current.join("Cargo.toml").is_file() {
            return true;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return false,
        }
    }
}

/// Классифицирует имя каталога сборки. `target` признаётся кандидатом только
/// при наличии `Cargo.toml` рядом или выше в пределах выбранного корня.
pub fn dev_build_kind(root: &Path, dir: &Path) -> Option<DevBuildKind> {
    if !is_within(root, dir) {
        return None;
    }
    let name = dir.file_name()?.to_string_lossy().to_ascii_lowercase();
    match name.as_str() {
        "node_modules" => Some(DevBuildKind::NodeModules),
        ".gradle" => Some(DevBuildKind::Gradle),
        "__pycache__" => Some(DevBuildKind::PythonCache),
        ".venv" => Some(DevBuildKind::VirtualEnv),
        "target" => has_cargo_toml_within_root(root, dir).then_some(DevBuildKind::CargoTarget),
        _ => None,
    }
}

/// Имена и части путей, которые нельзя трогать даже внутри белого списка
/// кэшей: профили входа, пароли, куки, сессии, токены, учётные данные, логи.
fn dev_cache_component_sensitive(component: &str) -> bool {
    let lower = component.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "login",
        "logins",
        "logins.json",
        "login data",
        "password",
        "passwords",
        "web data",
        "local state",
        "cookies",
        "cookies.sqlite",
        "session",
        "sessions",
        "sessionstore",
        "sessionstore.js",
        "auth",
        "account",
        "accounts",
        "credentials",
        "credential",
        "token",
        "tokens",
        "wallet",
        "wallets",
        "user data",
        "profile",
        "profiles",
        "local storage",
        "indexeddb",
        "service worker",
        "network",
        "extensions",
        "key3.db",
        "key4.db",
        "cert9.db",
        "signons.sqlite",
        "places.sqlite",
    ];
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    const NEEDLES: &[&str] = &[
        "cookie",
        "password",
        "passwd",
        "login",
        "session",
        "token",
        "credential",
        "account",
        "wallet",
        "signon",
        ".log",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Имя файла кэша новой категории: только безопасные имена.
fn is_safe_dev_cache_name(name: &std::ffi::OsStr) -> bool {
    !dev_cache_component_sensitive(&name.to_string_lossy())
}

/// Дополнительно проверяет все компоненты пути внутри корня кэша.
fn dev_cache_relative_allowed(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut has_component = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                has_component = true;
                if dev_cache_component_sensitive(&name.to_string_lossy()) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    has_component
}

/// Консервативная оценка «осиротевшей» папки. При любом сомнении — `None`.
pub fn orphan_verdict(
    bytes: u64,
    last_activity: Option<SystemTime>,
    now: SystemTime,
    policy: OrphanPolicy,
) -> Option<OrphanVerdict> {
    if bytes <= policy.min_bytes {
        return None;
    }
    let last = last_activity?;
    let age = now.duration_since(last).ok()?;
    if age < policy.min_age {
        return None;
    }
    let age_days = age.as_secs() / (24 * 60 * 60);
    Some(OrphanVerdict {
        age_days,
        reason: format!(
            "Нет явных признаков установленного приложения; файлы не менялись {age_days} дн. Только предпросмотр."
        ),
    })
}

/// Проверка возраста файла TEMP: файл должен быть старше 24 часов.
pub fn temp_age_ok(modified: Option<SystemTime>, now: SystemTime) -> bool {
    let Some(modified) = modified else {
        return false;
    };
    now.duration_since(modified)
        .map(|age| age >= TEMP_MIN_AGE)
        .unwrap_or(false)
}

/// Для кэша эскизов разрешены только `thumbcache_*.db` и `iconcache_*.db`.
pub fn name_allowed(category: SystemCategory, file_name: &std::ffi::OsStr) -> bool {
    match category {
        SystemCategory::Thumbnails => {
            let name = file_name.to_string_lossy().to_ascii_lowercase();
            (name.starts_with("thumbcache_") || name.starts_with("iconcache_"))
                && name.ends_with(".db")
        }
        SystemCategory::DevCaches => is_safe_dev_cache_name(file_name),
        _ => true,
    }
}

fn is_reparse_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn is_reparse_entry(entry: &walkdir::DirEntry) -> bool {
    if entry.file_type().is_symlink() {
        return true;
    }
    fs::symlink_metadata(entry.path())
        .map(|meta| is_reparse_meta(&meta))
        .unwrap_or(true)
}

/// Файл заблокирован системой/драйвером или недоступен для удаления.
pub fn is_locked_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

fn push_top(top: &mut Vec<FileEntry>, entry: FileEntry) {
    if top.len() < TOP_FILES_LIMIT {
        top.push(entry);
        top.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    } else if top.last().is_some_and(|last| entry.bytes > last.bytes) {
        top.pop();
        top.push(entry);
        top.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    }
}

/// Обходит только указанный корень (без перехода по ссылкам и точкам
/// повторной обработки) и возвращает файлы, прошедшие фильтр категории.
#[cfg(test)]
fn collect_eligible(
    root: &Path,
    category: SystemCategory,
    now: SystemTime,
) -> (Vec<(PathBuf, u64)>, u64, u64) {
    collect_eligible_with_cancel(root, category, now, &AtomicBool::new(false))
}

fn collect_eligible_with_cancel(
    root: &Path,
    category: SystemCategory,
    now: SystemTime,
    cancel: &AtomicBool,
) -> (Vec<(PathBuf, u64)>, u64, u64) {
    let mut files = Vec::new();
    let mut errors = 0_u64;
    let mut protected = 0_u64;
    let Ok(meta) = fs::symlink_metadata(root) else {
        return (files, errors, protected);
    };
    if !meta.is_dir() || is_reparse_meta(&meta) {
        return (files, errors, protected);
    }
    let walker = WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !is_reparse_entry(entry));
    for entry in walker {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                errors = errors.saturating_add(1);
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(path) else {
            errors = errors.saturating_add(1);
            continue;
        };
        if !meta.is_file() || is_reparse_meta(&meta) {
            continue;
        }
        if is_browser_protected(path) {
            protected = protected.saturating_add(1);
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        if !name_allowed(category, name) {
            continue;
        }
        if category == SystemCategory::DevCaches && !dev_cache_relative_allowed(root, path) {
            continue;
        }
        if !is_safe_delete_target(root, path) {
            continue;
        }
        if category == SystemCategory::Temp && !temp_age_ok(meta.modified().ok(), now) {
            continue;
        }
        files.push((path.to_path_buf(), meta.len()));
    }
    (files, errors, protected)
}

// ---------------------------------------------------------------------------
// Системный API: свободное место, корзина
// ---------------------------------------------------------------------------

/// Свободно / всего байт на системном томе.
#[cfg(windows)]
pub fn disk_space(root: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0_u64;
    let mut total = 0_u64;
    let mut total_free = 0_u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
    if ok != 0 { (free, total) } else { (0, 0) }
}

#[cfg(not(windows))]
pub fn disk_space(_root: &Path) -> (u64, u64) {
    (0, 0)
}

#[cfg(windows)]
fn with_com<T>(action: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    let init = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let result = action();
    if init >= 0 {
        unsafe { CoUninitialize() };
    }
    result
}

/// Текущий объём корзины системного тома: (байт, элементов).
#[cfg(windows)]
pub fn recycle_bin_usage(system_drive: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};

    let wide: Vec<u16> = system_drive
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    with_com(|| {
        let mut info = SHQUERYRBINFO {
            cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
            i64Size: 0,
            i64NumItems: 0,
        };
        let hr = unsafe { SHQueryRecycleBinW(wide.as_ptr(), &mut info) };
        if hr >= 0 {
            (info.i64Size.max(0) as u64, info.i64NumItems.max(0) as u64)
        } else {
            (0, 0)
        }
    })
}

#[cfg(not(windows))]
pub fn recycle_bin_usage(_system_drive: &Path) -> (u64, u64) {
    (0, 0)
}

/// Очищает корзину системного тома без дополнительных диалогов оболочки
/// (подтверждение уже получено в интерфейсе приложения).
#[cfg(windows)]
pub fn empty_recycle_bin(system_drive: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW,
    };

    let wide: Vec<u16> = system_drive
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    with_com(|| {
        let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
        let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), wide.as_ptr(), flags) };
        hr >= 0
    })
}

#[cfg(not(windows))]
pub fn empty_recycle_bin(_system_drive: &Path) -> bool {
    false
}

/// Проверяет, запущен ли процесс с повышенными правами (UAC).
/// Использует `OpenProcessToken` + `GetTokenInformation(TokenElevation)`.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0_u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// Перезапускает текущий exe с запросом UAC (`ShellExecuteW` с `runas`).
/// При успехе вызывающий код должен закрыть текущее окно.
#[cfg(windows)]
pub fn relaunch_as_admin() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe()
        .map_err(|error| format!("не удалось определить путь к программе: {error}"))?;
    let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let file: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else if result as isize == 5 {
        Err("запрос прав администратора отклонён".to_string())
    } else {
        Err(format!("ShellExecuteW вернул код {}", result as isize))
    }
}

#[cfg(not(windows))]
pub fn relaunch_as_admin() -> Result<(), String> {
    Err("перезапуск с правами администратора поддерживается только в Windows".to_string())
}

// ---------------------------------------------------------------------------
// Сканирование и очистка
// ---------------------------------------------------------------------------

/// Анализ только перечисленных безопасных каталогов и корзины.
pub fn scan_system(locations: &SystemLocations) -> SystemScan {
    scan_system_with_cancel(locations, Arc::new(AtomicBool::new(false)))
}

/// Анализ перечисленных безопасных папок с внешним флагом отмены.
///
/// Тяжёлый предпросмотр «осиротевших» папок в этот вызов не входит: он
/// запускается только явной кнопкой в UI через
/// [`scan_system_with_cancel_and_preview`].
pub fn scan_system_with_cancel(locations: &SystemLocations, cancel: Arc<AtomicBool>) -> SystemScan {
    scan_system_with_cancel_and_preview(locations, cancel, false)
}

/// То же, что `scan_system_with_cancel`, но по явному запросу добавляет
/// предпросмотр крупных неактивных папок в `%LOCALAPPDATA%` / `%APPDATA%`.
pub fn scan_system_with_cancel_and_preview(
    locations: &SystemLocations,
    cancel: Arc<AtomicBool>,
    include_orphan_preview: bool,
) -> SystemScan {
    let now = SystemTime::now();
    let mut scan = SystemScan {
        categories: std::array::from_fn(|_| CategoryScan::default()),
        ..SystemScan::default()
    };
    for category in SystemCategory::ALL {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut result = CategoryScan::default();
        if category == SystemCategory::RecycleBin {
            let (bytes, items) = recycle_bin_usage(&locations.system_drive);
            result.bytes = bytes;
            result.files = items;
        } else {
            for root in locations.folders(category) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if category == SystemCategory::DevCaches
                    && !locations.is_whitelisted_dev_cache_root(&root)
                {
                    continue;
                }
                let (files, errors, _protected) =
                    collect_eligible_with_cancel(&root, category, now, &cancel);
                result.errors = result.errors.saturating_add(errors);
                for (path, bytes) in files {
                    result.files = result.files.saturating_add(1);
                    result.bytes = result.bytes.saturating_add(bytes);
                    push_top(&mut result.top_files, FileEntry { path, bytes });
                }
            }
            if category == SystemCategory::DevCaches {
                scan.dev_build_candidates = collect_dev_build_candidates(locations, &cancel);
            }
        }
        scan.categories[category.index()] = result;
    }
    if include_orphan_preview && !cancel.load(Ordering::Relaxed) {
        scan.orphan_preview =
            collect_orphan_preview(locations, now, &cancel, OrphanPolicy::default());
        scan.orphan_preview_scanned = true;
    }
    let (free, total) = disk_space(&locations.system_drive);
    scan.free_bytes = free;
    scan.total_bytes = total;
    scan
}

/// Удаляет файлы выбранных категорий. Заблокированные файлы молча
/// пропускаются и учитываются в `skipped_locked`, остальные ошибки — в
/// `skipped_other`; процесс никогда не прерывается из-за одного файла.
///
/// Прежние шесть категорий сохраняют безвозвратное удаление. Новая
/// категория `DevCaches` перемещает файлы в корзину Windows; каталоги
/// сборки требуют отдельного выбора через `clean_selected_with_build_dirs`.
pub fn clean_selected(locations: &SystemLocations, selected: &[bool; 7]) -> CleanReport {
    clean_selected_with_build_dirs(locations, selected, &[], Arc::new(AtomicBool::new(false)))
}

/// Очистка выбранных категорий с внешним флагом отмены: уже удалённые файлы
/// остаются учтёнными в отчёте, обход прекращается на ближайшей итерации.
pub fn clean_selected_with_cancel(
    locations: &SystemLocations,
    selected: &[bool; 7],
    cancel: Arc<AtomicBool>,
) -> CleanReport {
    clean_selected_with_build_dirs(locations, selected, &[], cancel)
}

/// Очистка выбранных категорий с явно отмеченными пользователем каталогами
/// сборки. Список `build_dirs` учитывается только вместе с выбранной
/// категорией `DevCaches`; каждый путь повторно проверяется на принадлежность
/// выбранному корню, имя, `Cargo.toml` для `target` и отсутствие reparse.
/// «Осиротевшие» папки сюда не передаются и не могут быть удалены.
pub fn clean_selected_with_build_dirs(
    locations: &SystemLocations,
    selected: &[bool; 7],
    build_dirs: &[PathBuf],
    cancel: Arc<AtomicBool>,
) -> CleanReport {
    let now = SystemTime::now();
    let mut report = CleanReport::default();
    for category in SystemCategory::ALL {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !selected[category.index()] {
            continue;
        }
        let mut per = CategoryClean::default();
        if category == SystemCategory::RecycleBin {
            let (before_bytes, before_items) = recycle_bin_usage(&locations.system_drive);
            let ok = empty_recycle_bin(&locations.system_drive);
            let (after_bytes, after_items) = recycle_bin_usage(&locations.system_drive);
            if before_bytes == 0 && before_items == 0 && !ok {
                per.skipped_locked = per.skipped_locked.saturating_add(after_items);
            } else if ok {
                per.freed_bytes = before_bytes.saturating_sub(after_bytes);
                per.freed_files = before_items.saturating_sub(after_items);
                per.skipped_locked = per.skipped_locked.saturating_add(after_items);
            } else {
                per.skipped_locked = per
                    .skipped_locked
                    .saturating_add(before_items.max(after_items));
            }
        } else {
            for root in locations.folders(category) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if category == SystemCategory::DevCaches
                    && !locations.is_whitelisted_dev_cache_root(&root)
                {
                    continue;
                }
                let (files, _errors, protected) =
                    collect_eligible_with_cancel(&root, category, now, &cancel);
                report.skipped_protected = report.skipped_protected.saturating_add(protected);
                for (path, bytes) in files {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    // Повторная проверка прямо перед удалением: корень и
                    // кандидат не подменены и путь по-прежнему разрешён.
                    if !is_safe_delete_target(&root, &path) {
                        per.skipped_other = per.skipped_other.saturating_add(1);
                        continue;
                    }
                    if category == SystemCategory::DevCaches {
                        recycle_dev_cache_file(&root, &path, bytes, &mut per, &mut report);
                        continue;
                    }
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            per.freed_bytes = per.freed_bytes.saturating_add(bytes);
                            per.freed_files = per.freed_files.saturating_add(1);
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) if is_locked_error(&error) => {
                            per.skipped_locked = per.skipped_locked.saturating_add(1);
                        }
                        Err(_) => {
                            per.skipped_other = per.skipped_other.saturating_add(1);
                        }
                    }
                }
            }
            if category == SystemCategory::DevCaches && !build_dirs.is_empty() {
                clean_dev_build_dirs(locations, build_dirs, &cancel, &mut per, &mut report);
            }
        }
        report.per_category[category.index()] = per;
        report.freed_bytes = report.freed_bytes.saturating_add(per.freed_bytes);
        report.freed_files = report.freed_files.saturating_add(per.freed_files);
        report.skipped_locked = report.skipped_locked.saturating_add(per.skipped_locked);
        report.skipped_other = report.skipped_other.saturating_add(per.skipped_other);
    }
    report
}

fn newest(current: Option<SystemTime>, candidate: Option<SystemTime>) -> Option<SystemTime> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(if b > a { b } else { a }),
        (None, other) | (other, None) => other,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DirSummary {
    bytes: u64,
    files: u64,
    last_activity: Option<SystemTime>,
}

/// Считает размер, число файлов и максимальный mtime файлов внутри каталога.
/// Ссылки и reparse-точки не обходятся. `None` — отмена, ошибка корня или
/// превышение `max_entries` (тогда кандидат не показываем).
fn summarize_dir(dir: &Path, cancel: &AtomicBool, max_entries: Option<u64>) -> Option<DirSummary> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if !meta.is_dir() || is_reparse_meta(&meta) {
        return None;
    }
    let mut summary = DirSummary::default();
    let mut visited = 0_u64;
    let mut walker = WalkDir::new(dir)
        .follow_links(false)
        .min_depth(0)
        .into_iter();
    while let Some(entry) = walker.next() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let file_type = entry.file_type();
        if file_type.is_dir() {
            if is_reparse_entry(&entry) {
                walker.skip_current_dir();
            }
            continue;
        }
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        visited = visited.saturating_add(1);
        if max_entries.is_some_and(|limit| visited > limit) {
            return None;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() || is_reparse_meta(&meta) {
            continue;
        }
        summary.bytes = summary.bytes.saturating_add(meta.len());
        summary.files = summary.files.saturating_add(1);
        summary.last_activity = newest(summary.last_activity, meta.modified().ok());
    }
    Some(summary)
}

/// Известные каталоги приложений/системы в `%LOCALAPPDATA%` / `%APPDATA%`,
/// которые нельзя даже предпросматривать как «осиротевшие».
const KNOWN_APP_DATA_DIRS: &[&str] = &[
    "microsoft",
    "packages",
    "programs",
    "temp",
    "tmp",
    "crashdumps",
    "connecteddevicesplatform",
    "comms",
    "publishers",
    "virtualstore",
    "nvidia",
    "nvidia corporation",
    "amd",
    "intel",
    "google",
    "mozilla",
    "steam",
    "epicgameslauncher",
    "d3dscache",
    "windows",
    "adobe",
    "discord",
    "slack",
    "spotify",
    "dropbox",
    "onedrive",
    "jetbrains",
    "code",
    "cargo",
    "rustup",
    "npm",
    "npm-cache",
    "pip",
    "yarn",
    "node",
    "nodejs",
    "telegram desktop",
    "zoom",
    "skype",
    "whatsapp",
    "opera software",
    "bravesoftware",
    "vivaldi",
    "yandex",
    "postman",
    "docker",
    "notion",
    "figma",
    "unity",
    "unrealengine",
    "epic games",
    "blender foundation",
    "sublime text",
    "github desktop",
    "microsoft corporation",
    "temporary internet files",
    "application data",
    "local settings",
    "my documents",
    "templates",
    "start menu",
    "recent",
    "sendto",
    "netcache",
    "icons",
    "package cache",
    "placeholdertilelogfolder",
    "windowsapps",
];

fn is_orphan_dir_name_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !lower.is_empty() && !lower.starts_with('.') && !KNOWN_APP_DATA_DIRS.contains(&lower.as_str())
}

/// Консервативный признак установленного приложения: исполняемые файлы,
/// установщики/деинсталляторы или DLL в верхнем уровне папки. Ошибка чтения
/// трактуется как «не осиротевшая».
fn has_install_markers(dir: &Path, cancel: &AtomicBool) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    for entry in entries.flatten() {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("unins") || name.contains("uninstall") || name.contains("installer") {
            return true;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .is_some_and(|ext| {
                matches!(ext.as_str(), "exe" | "msi" | "com" | "bat" | "cmd" | "dll")
            })
        {
            return true;
        }
    }
    false
}

/// Только предпросмотр: прямые дочерние папки `%LOCALAPPDATA%`/`%APPDATA%`,
/// достаточно крупные, давно не изменявшиеся и без признаков установленного
/// приложения. Результат никогда не передаётся в очистку.
fn collect_orphan_preview(
    locations: &SystemLocations,
    now: SystemTime,
    cancel: &AtomicBool,
    policy: OrphanPolicy,
) -> Vec<OrphanFolder> {
    let mut found = Vec::new();
    for root in locations.orphan_preview_roots() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !root.is_absolute() || is_protected_root(&root) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&root) else {
            continue;
        };
        if !meta.is_dir() || is_reparse_meta(&meta) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() || is_reparse_meta(&meta) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_orphan_dir_name_candidate(name) {
                continue;
            }
            if has_install_markers(&path, cancel) {
                continue;
            }
            let Some(summary) = summarize_dir(&path, cancel, Some(ORPHAN_SCAN_MAX_ENTRIES)) else {
                continue;
            };
            let Some(verdict) = orphan_verdict(summary.bytes, summary.last_activity, now, policy)
            else {
                continue;
            };
            found.push(OrphanFolder {
                path,
                bytes: summary.bytes,
                files: summary.files,
                last_activity: summary.last_activity,
                age_days: verdict.age_days,
                reason: verdict.reason,
            });
        }
    }
    found.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    found
}

/// Ищет каталоги сборки в выбранных пользователем корнях. Внутрь найденного
/// кандидата не спускаемся; дубликаты (пересекающиеся корни) исключаются.
fn collect_dev_build_candidates(
    locations: &SystemLocations,
    cancel: &AtomicBool,
) -> Vec<DevBuildCandidate> {
    use std::collections::HashSet;

    let mut found = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let roots = dedupe(locations.dev_roots.clone());
    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !is_valid_dev_root(&root) {
            continue;
        }
        let mut walker = WalkDir::new(&root)
            .follow_links(false)
            .min_depth(1)
            .into_iter();
        while let Some(entry) = walker.next() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_dir() {
                continue;
            }
            if is_reparse_entry(&entry) {
                walker.skip_current_dir();
                continue;
            }
            let path = entry.path();
            let Some(kind) = dev_build_kind(&root, path) else {
                continue;
            };
            if !seen.insert(normalized_key(path)) {
                walker.skip_current_dir();
                continue;
            }
            let Some(summary) = summarize_dir(path, cancel, None) else {
                continue;
            };
            found.push(DevBuildCandidate {
                path: path.to_path_buf(),
                root: root.clone(),
                kind,
                bytes: summary.bytes,
                files: summary.files,
                last_activity: summary.last_activity,
                default_selected: false,
            });
            walker.skip_current_dir();
        }
    }
    found.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    found
}

/// Переносит один файл белого списка новой категории в корзину Windows.
fn recycle_dev_cache_file(
    root: &Path,
    path: &Path,
    bytes: u64,
    per: &mut CategoryClean,
    report: &mut CleanReport,
) {
    let Some(name) = path.file_name() else {
        per.skipped_other = per.skipped_other.saturating_add(1);
        return;
    };
    if !name_allowed(SystemCategory::DevCaches, name) || !dev_cache_relative_allowed(root, path) {
        per.skipped_other = per.skipped_other.saturating_add(1);
        return;
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            per.skipped_other = per.skipped_other.saturating_add(1);
            return;
        }
    };
    if !meta.is_file() || is_reparse_meta(&meta) || meta.len() != bytes {
        per.skipped_other = per.skipped_other.saturating_add(1);
        return;
    }
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let info = FileInfo {
        path: path.to_path_buf(),
        size: bytes,
        modified,
    };
    match remove_scanned_file_detailed(&info, RemovalMode::Trash, false) {
        Ok(RemovalOutcome::Trashed { bytes }) => {
            per.freed_bytes = per.freed_bytes.saturating_add(bytes);
            per.freed_files = per.freed_files.saturating_add(1);
            report.trashed_bytes = report.trashed_bytes.saturating_add(bytes);
        }
        Ok(_) => {
            per.skipped_other = per.skipped_other.saturating_add(1);
        }
        Err(failure) if failure.kind == RemovalFailureKind::RecycleBinBlocked => {
            per.skipped_locked = per.skipped_locked.saturating_add(1);
        }
        Err(_) => {
            per.skipped_other = per.skipped_other.saturating_add(1);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BuildCleanStats {
    bytes: u64,
    files: u64,
    protected: u64,
    locked: u64,
    other: u64,
}

/// Рекурсивно переносит файлы каталога сборки в корзину и удаляет только
/// опустевшие каталоги. Заблокированный/защищённый файл остаётся на месте,
/// а его родители не могут стать пустыми и потому не удаляются.
fn recycle_build_dir(root: &Path, dir: &Path, cancel: &AtomicBool) -> BuildCleanStats {
    let mut stats = BuildCleanStats::default();
    let mut directories: Vec<PathBuf> = Vec::new();
    let mut walker = WalkDir::new(dir)
        .follow_links(false)
        .min_depth(0)
        .into_iter();
    while let Some(entry) = walker.next() {
        if cancel.load(Ordering::Relaxed) {
            return stats;
        }
        let Ok(entry) = entry else {
            stats.other = stats.other.saturating_add(1);
            continue;
        };
        let path = entry.path();
        let file_type = entry.file_type();
        if file_type.is_dir() {
            if is_reparse_entry(&entry) {
                walker.skip_current_dir();
                stats.other = stats.other.saturating_add(1);
                continue;
            }
            directories.push(path.to_path_buf());
            continue;
        }
        if file_type.is_symlink() || !file_type.is_file() {
            stats.protected = stats.protected.saturating_add(1);
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            stats.other = stats.other.saturating_add(1);
            continue;
        };
        if !meta.is_file() || is_reparse_meta(&meta) {
            stats.other = stats.other.saturating_add(1);
            continue;
        }
        let relative_ok = path.strip_prefix(dir).is_ok_and(|relative| {
            relative.components().all(|component| match component {
                Component::Normal(name) => !dev_cache_component_sensitive(&name.to_string_lossy()),
                _ => false,
            })
        });
        let name_ok = path
            .file_name()
            .is_some_and(|name| name_allowed(SystemCategory::DevCaches, name));
        if is_browser_protected(path)
            || !relative_ok
            || !name_ok
            || !is_safe_delete_target(root, path)
        {
            stats.protected = stats.protected.saturating_add(1);
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let info = FileInfo {
            path: path.to_path_buf(),
            size: meta.len(),
            modified,
        };
        match remove_scanned_file_detailed(&info, RemovalMode::Trash, false) {
            Ok(RemovalOutcome::Trashed { bytes }) => {
                stats.bytes = stats.bytes.saturating_add(bytes);
                stats.files = stats.files.saturating_add(1);
            }
            Ok(_) => {
                stats.other = stats.other.saturating_add(1);
            }
            Err(failure) if failure.kind == RemovalFailureKind::RecycleBinBlocked => {
                stats.locked = stats.locked.saturating_add(1);
            }
            Err(_) => {
                stats.locked = stats.locked.saturating_add(1);
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return stats;
    }
    // Только пустые каталоги: remove_dir никогда не удалит содержимое.
    for directory in directories.iter().rev() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let _ = fs::remove_dir(directory);
    }
    stats
}

/// Удаляет только явно переданные каталоги сборки внутри выбранных корней.
/// Вызывается лишь при выбранной категории `DevCaches`.
fn clean_dev_build_dirs(
    locations: &SystemLocations,
    build_dirs: &[PathBuf],
    cancel: &AtomicBool,
    per: &mut CategoryClean,
    report: &mut CleanReport,
) {
    use std::collections::HashSet;

    let roots = dedupe(locations.dev_roots.clone());
    let mut seen: HashSet<String> = HashSet::new();
    for requested in build_dirs {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !seen.insert(normalized_key(requested)) {
            continue;
        }
        let root = roots
            .iter()
            .filter(|root| is_valid_dev_root(root) && is_within(root, requested))
            .max_by_key(|root| root.components().count());
        let Some(root) = root else {
            per.skipped_other = per.skipped_other.saturating_add(1);
            continue;
        };
        if is_protected_root(requested)
            || is_browser_protected(requested)
            || has_reparse_ancestor(requested)
            || dev_build_kind(root, requested).is_none()
        {
            per.skipped_other = per.skipped_other.saturating_add(1);
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(requested) else {
            continue;
        };
        if !meta.is_dir() || is_reparse_meta(&meta) {
            per.skipped_other = per.skipped_other.saturating_add(1);
            continue;
        }
        let stats = recycle_build_dir(root, requested, cancel);
        per.freed_bytes = per.freed_bytes.saturating_add(stats.bytes);
        per.freed_files = per.freed_files.saturating_add(stats.files);
        per.skipped_locked = per.skipped_locked.saturating_add(stats.locked);
        per.skipped_other = per.skipped_other.saturating_add(stats.other);
        report.trashed_bytes = report.trashed_bytes.saturating_add(stats.bytes);
        report.skipped_protected = report.skipped_protected.saturating_add(stats.protected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn temp_tree(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos());
        let root =
            std::env::temp_dir().join(format!("vd_dev_{tag}_{}_{}", std::process::id(), stamp));
        fs::create_dir_all(&root).expect("create temp tree");
        root
    }

    fn write_bytes(path: &Path, len: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, vec![0_u8; len]).expect("write temp file");
    }

    fn age_file(path: &Path, when: SystemTime) {
        let handle = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open temp file to age it");
        handle.set_modified(when).expect("set temp file mtime");
    }

    fn dev_test_locations(base: &Path, dev_roots: Vec<PathBuf>) -> SystemLocations {
        SystemLocations {
            system_drive: PathBuf::from("C:\\"),
            temp_dirs: Vec::new(),
            gpu_cache_dirs: Vec::new(),
            thumbnail_dirs: Vec::new(),
            wer_dirs: Vec::new(),
            update_dirs: Vec::new(),
            local_app_data: base.join("local"),
            roaming_app_data: base.join("roaming"),
            program_data: base.join("program_data"),
            dev_roots,
        }
    }

    #[test]
    fn system_drive_defaults_and_normalizes() {
        assert_eq!(system_drive_from(None), PathBuf::from("C:\\"));
        assert_eq!(system_drive_from(Some("")), PathBuf::from("C:\\"));
        assert_eq!(system_drive_from(Some("D:")), PathBuf::from("D:\\"));
        assert_eq!(system_drive_from(Some("d:\\")), PathBuf::from("d:\\"));
        assert_eq!(system_drive_from(Some("не-диск")), PathBuf::from("C:\\"));
    }

    #[test]
    fn protected_system_roots_are_never_delete_targets() {
        for protected in [
            "C:\\",
            "C:\\Windows",
            "C:\\Windows\\System32",
            "C:\\Windows\\SysWOW64",
            "C:\\Program Files",
            "C:\\Program Files (x86)",
            "C:\\ProgramData",
            "C:\\Users",
            "C:\\$Recycle.Bin",
            "C:\\System Volume Information",
        ] {
            assert!(
                is_protected_root(Path::new(protected)),
                "{protected} must be protected"
            );
            assert!(
                !is_safe_delete_target(
                    Path::new(protected),
                    &Path::new(protected).join("file.tmp")
                ),
                "protected root {protected} must not be a cleanup root"
            );
        }
        // Корни безопасных категорий не защищены: иначе очистка невозможна.
        for safe in [
            "C:\\Windows\\Temp",
            "C:\\Windows\\SoftwareDistribution\\Download",
            "C:\\ProgramData\\Microsoft\\Windows\\WER\\ReportQueue",
            "C:\\Users\\User\\AppData\\Local\\Temp",
        ] {
            assert!(
                !is_protected_root(Path::new(safe)),
                "{safe} should be allowed"
            );
        }
    }

    #[test]
    fn delete_target_must_be_strictly_inside_allowed_root() {
        let root = Path::new("C:\\Windows\\Temp");
        assert!(is_safe_delete_target(
            root,
            Path::new("C:\\Windows\\Temp\\old.tmp")
        ));
        assert!(is_safe_delete_target(
            root,
            Path::new("c:\\windows\\temp\\sub\\old.tmp")
        ));
        // Сам корень, соседние папки, выход через .. и системные пути запрещены.
        assert!(!is_safe_delete_target(root, root));
        assert!(!is_safe_delete_target(
            root,
            Path::new("C:\\Windows\\Temp2\\old.tmp")
        ));
        assert!(!is_safe_delete_target(
            root,
            Path::new("C:\\Windows\\System32\\old.tmp")
        ));
        assert!(!is_safe_delete_target(
            root,
            Path::new("C:\\Windows\\Temp\\..\\System32\\old.tmp")
        ));
        assert!(!is_safe_delete_target(
            root,
            Path::new("D:\\Windows\\Temp\\old.tmp")
        ));
        assert!(!is_safe_delete_target(
            Path::new("C:\\"),
            Path::new("C:\\anything.tmp")
        ));
        assert!(!is_safe_delete_target(
            Path::new("C:\\ProgramData"),
            Path::new("C:\\ProgramData\\anything.tmp")
        ));
    }

    #[test]
    fn temp_files_younger_than_24_hours_are_strictly_skipped() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        assert!(temp_age_ok(Some(now - TEMP_MIN_AGE), now));
        assert!(temp_age_ok(
            Some(now - TEMP_MIN_AGE - Duration::from_secs(60)),
            now
        ));
        assert!(!temp_age_ok(
            Some(now - TEMP_MIN_AGE + Duration::from_secs(1)),
            now
        ));
        assert!(!temp_age_ok(Some(now - Duration::from_secs(3600)), now));
        assert!(!temp_age_ok(Some(now + Duration::from_secs(60)), now));
        assert!(!temp_age_ok(None, now));
        assert_eq!(TEMP_MIN_AGE, Duration::from_secs(86_400));
    }

    #[test]
    fn thumbnail_cache_filter_accepts_only_thumbcache_and_iconcache_db() {
        let allowed = |name: &str| name_allowed(SystemCategory::Thumbnails, name.as_ref());
        assert!(allowed("thumbcache_256.db"));
        assert!(allowed("iconcache_48.db"));
        assert!(allowed("THUMBCACHE_1024.DB"));
        assert!(!allowed("thumbcache_256.db.tmp"));
        assert!(!allowed("explorer.exe"));
        assert!(!allowed("iconcache_48.db.bak"));
        assert!(!allowed("other_thumbcache_256.db"));
        // Остальные категории принимают любые имена файлов.
        assert!(name_allowed(SystemCategory::Temp, "anything.tmp".as_ref()));
        assert!(name_allowed(
            SystemCategory::ErrorDumps,
            "crash.dmp".as_ref()
        ));
    }

    #[test]
    fn locked_errors_include_permission_denied_and_sharing_violation() {
        assert!(is_locked_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        assert!(is_locked_error(&io::Error::from_raw_os_error(5)));
        assert!(is_locked_error(&io::Error::from_raw_os_error(32)));
        assert!(is_locked_error(&io::Error::from_raw_os_error(33)));
        assert!(!is_locked_error(&io::Error::from(io::ErrorKind::NotFound)));
    }

    #[test]
    fn detected_locations_cover_all_required_folders() {
        let locations = SystemLocations::detect();
        assert!(locations.system_drive.is_absolute());
        assert_eq!(locations.folders(SystemCategory::Temp).len(), 2);
        assert_eq!(locations.folders(SystemCategory::GpuCache).len(), 5);
        assert_eq!(locations.folders(SystemCategory::Thumbnails).len(), 1);
        assert_eq!(locations.folders(SystemCategory::ErrorDumps).len(), 3);
        assert_eq!(locations.folders(SystemCategory::WindowsUpdate).len(), 1);
        assert_eq!(locations.folders(SystemCategory::RecycleBin).len(), 1);
        let gpu = locations.folders(SystemCategory::GpuCache);
        assert!(
            gpu.iter()
                .any(|p| normalized_key(p).ends_with("nvidia\\dxcache"))
        );
        assert!(
            gpu.iter()
                .any(|p| normalized_key(p).ends_with("nvidia\\glcache"))
        );
        assert!(gpu.iter().any(|p| normalized_key(p).ends_with("nv_cache")));
        assert!(
            gpu.iter()
                .any(|p| normalized_key(p).ends_with("amd\\dxcache"))
        );
        assert!(gpu.iter().any(|p| normalized_key(p).ends_with("d3dscache")));
        let thumb = &locations.folders(SystemCategory::Thumbnails)[0];
        assert!(normalized_key(thumb).ends_with("microsoft\\windows\\explorer"));
        let update = &locations.folders(SystemCategory::WindowsUpdate)[0];
        assert!(normalized_key(update).ends_with("softwaredistribution\\download"));
        // Путь к корню очистки для каждой файловой категории безопасен.
        for category in [
            SystemCategory::Temp,
            SystemCategory::GpuCache,
            SystemCategory::Thumbnails,
            SystemCategory::ErrorDumps,
            SystemCategory::WindowsUpdate,
        ] {
            for folder in locations.folders(category) {
                assert!(
                    !is_protected_root(&folder),
                    "cleanup root {} must not be protected",
                    folder.display()
                );
            }
        }
        let dev = locations.folders(SystemCategory::DevCaches);
        assert!(!dev.is_empty());
        assert!(
            dev.iter().all(|folder| !is_protected_root(folder)
                && locations.is_whitelisted_dev_cache_root(folder))
        );
        assert!(!SystemCategory::DevCaches.default_selected());
    }

    #[test]
    fn browser_data_paths_are_protected_even_inside_safe_roots() {
        let root = Path::new("C:\\Windows\\Temp");
        for path in [
            "C:\\Windows\\Temp\\Google\\Chrome\\User Data\\Default\\Cache\\data_0",
            "C:\\Windows\\Temp\\Microsoft\\Edge\\User Data\\Default\\Code Cache\\js\\index",
            "C:\\Windows\\Temp\\Yandex\\YandexBrowser\\User Data\\Default\\Cache\\cache.dat",
            "C:\\Windows\\Temp\\Mozilla\\Firefox\\Profiles\\default\\cache2\\entries\\A1B2",
            "C:\\Windows\\Temp\\Opera Software\\Opera Stable\\Cache\\data_1",
            "C:\\Windows\\Temp\\BraveSoftware\\Brave-Browser\\User Data\\Default\\Cache\\data_2",
            "C:\\Windows\\Temp\\Vivaldi\\User Data\\Default\\Cache\\data_3",
            "C:\\Windows\\Temp\\Login Data",
            "C:\\Windows\\Temp\\nested\\Cookies",
            "C:\\Windows\\Temp\\nested\\Web Data",
            "C:\\Windows\\Temp\\nested\\Local State",
        ] {
            assert!(
                is_browser_protected(Path::new(path)),
                "{path} must be protected"
            );
            assert!(
                !is_safe_delete_target(root, Path::new(path)),
                "{path} must never be a delete target"
            );
        }
        for path in [
            "C:\\Windows\\Temp\\chrome_update.tmp",
            "C:\\Windows\\Temp\\edge\\data.bin",
            "C:\\Windows\\Temp\\mozilla_backup.txt",
            "C:\\Windows\\Temp\\cookies_old.zip",
        ] {
            assert!(
                !is_browser_protected(Path::new(path)),
                "{path} must stay available"
            );
            assert!(
                is_safe_delete_target(root, Path::new(path)),
                "{path} should be deletable"
            );
        }
    }

    #[test]
    fn scanner_and_cleaner_skip_browser_profiles() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos());
        let root =
            std::env::temp_dir().join(format!("vd_browser_guard_{}_{}", std::process::id(), stamp));
        let protected = [
            root.join("Google")
                .join("Chrome")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_0"),
            root.join("Microsoft")
                .join("Edge")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_1"),
            root.join("Yandex")
                .join("YandexBrowser")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_2"),
            root.join("Mozilla")
                .join("Firefox")
                .join("Profiles")
                .join("default")
                .join("cache2")
                .join("A1"),
            root.join("Opera Software")
                .join("Opera Stable")
                .join("Cache")
                .join("data_3"),
            root.join("BraveSoftware")
                .join("Brave-Browser")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_4"),
            root.join("Vivaldi")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_5"),
            root.join("nested").join("Login Data"),
            root.join("nested").join("Cookies"),
            root.join("nested").join("Web Data"),
            root.join("nested").join("Local State"),
        ];
        for file in &protected {
            fs::create_dir_all(file.parent().expect("parent")).expect("create browser dirs");
            fs::write(file, b"browser profile").expect("write browser file");
        }
        let safe = root.join("old.dmp");
        fs::write(&safe, b"crash dump").expect("write safe file");

        let (files, errors, protected_count) =
            collect_eligible(&root, SystemCategory::ErrorDumps, SystemTime::now());
        assert_eq!(errors, 0);
        assert_eq!(files.len(), 1, "scanner must return only the safe file");
        assert_eq!(files[0].0, safe);
        assert_eq!(protected_count, protected.len() as u64);

        let locations = SystemLocations {
            system_drive: PathBuf::from("C:\\"),
            temp_dirs: Vec::new(),
            gpu_cache_dirs: Vec::new(),
            thumbnail_dirs: Vec::new(),
            wer_dirs: vec![root.clone()],
            update_dirs: Vec::new(),
            local_app_data: root.join("local"),
            roaming_app_data: root.join("roaming"),
            program_data: root.join("program_data"),
            dev_roots: Vec::new(),
        };
        let mut selected = [false; 7];
        selected[SystemCategory::ErrorDumps.index()] = true;
        let report = clean_selected(&locations, &selected);
        assert_eq!(report.freed_files, 1);
        assert_eq!(report.freed_bytes, 10);
        assert_eq!(report.skipped_protected, protected.len() as u64);
        assert!(!safe.exists(), "safe dump must be deleted");
        for file in &protected {
            assert!(
                file.exists(),
                "browser file must survive cleanup: {}",
                file.display()
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dev_category_is_appended_disabled_and_preserves_existing_defaults() {
        assert_eq!(SystemCategory::ALL.len(), 7);
        for (position, category) in SystemCategory::ALL.iter().enumerate() {
            assert_eq!(category.index(), position);
        }
        assert!(!SystemCategory::DevCaches.default_selected());
        for category in [
            SystemCategory::Temp,
            SystemCategory::GpuCache,
            SystemCategory::Thumbnails,
            SystemCategory::ErrorDumps,
            SystemCategory::RecycleBin,
        ] {
            assert!(
                category.default_selected(),
                "прежняя категория {category:?} должна остаться включённой"
            );
        }
        assert!(!SystemCategory::WindowsUpdate.default_selected());
    }

    #[test]
    fn dev_build_names_are_classified_and_target_requires_cargo_toml() {
        let root = temp_tree("kinds");
        let project = root.join("project");
        fs::create_dir_all(project.join("target")).expect("create target");
        assert_eq!(dev_build_kind(&root, &project.join("target")), None);
        write_bytes(&project.join("Cargo.toml"), 1);
        assert_eq!(
            dev_build_kind(&root, &project.join("target")),
            Some(DevBuildKind::CargoTarget)
        );
        for (name, expected) in [
            ("node_modules", DevBuildKind::NodeModules),
            (".gradle", DevBuildKind::Gradle),
            ("__pycache__", DevBuildKind::PythonCache),
            (".venv", DevBuildKind::VirtualEnv),
        ] {
            let path = root.join("work").join(name);
            fs::create_dir_all(&path).expect("create build dir");
            assert_eq!(dev_build_kind(&root, &path), Some(expected), "{name}");
        }
        assert_eq!(
            dev_build_kind(&root, &root.join("project").join("not_a_cache")),
            None
        );
        // Cargo.toml выше выбранного корня не должен делать target кандидатом.
        let outer = root.join("outer");
        write_bytes(&outer.join("Cargo.toml"), 1);
        let selected = outer.join("work");
        fs::create_dir_all(selected.join("target")).expect("create nested target");
        assert_eq!(dev_build_kind(&selected, &selected.join("target")), None);
        write_bytes(&selected.join("Cargo.toml"), 1);
        assert_eq!(
            dev_build_kind(&selected, &selected.join("target")),
            Some(DevBuildKind::CargoTarget)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn protected_drives_profiles_and_network_paths_cannot_be_dev_roots() {
        for protected in [
            "C:\\",
            "C:\\Windows",
            "C:\\Windows\\System32",
            "C:\\Windows\\Temp",
            "C:\\Program Files",
            "C:\\ProgramData",
            "C:\\Users",
            "C:\\Users\\User",
            "C:\\Users\\User\\AppData",
            "C:\\Users\\User\\AppData\\Local",
            "C:\\Users\\User\\AppData\\Roaming",
            "C:\\Users\\User\\AppData\\Local\\Programs",
            "C:\\Users\\User\\AppData\\Local\\Temp\\project",
            "C:\\Program Files\\App",
            "C:\\Program Files (x86)\\App",
            "C:\\ProgramData\\Vendor",
            "C:\\$Recycle.Bin",
            "C:\\$Recycle.Bin\\S-1-5-21",
            "D:\\Windows",
            "\\\\server\\share\\dev",
            "relative\\dev",
        ] {
            assert!(
                is_protected_dev_root(Path::new(protected)),
                "{protected} must not be a dev root"
            );
            assert!(
                !is_valid_dev_root(Path::new(protected)),
                "{protected} must not be accepted"
            );
        }
        for allowed in [
            "C:\\Users\\User\\source\\app",
            "D:\\Projects\\rust",
            "E:\\dev",
        ] {
            assert!(
                !is_protected_dev_root(Path::new(allowed)),
                "{allowed} should be allowed"
            );
        }
        // Существующий защищённый путь отклоняется и при наличии каталога.
        let root = temp_tree("devroot");
        assert!(is_valid_dev_root(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dev_cache_whitelist_is_strict_and_rejects_browser_auth_names() {
        let local = PathBuf::from("C:\\Users\\User\\AppData\\Local");
        let locations = SystemLocations {
            system_drive: PathBuf::from("C:\\"),
            temp_dirs: Vec::new(),
            gpu_cache_dirs: Vec::new(),
            thumbnail_dirs: Vec::new(),
            wer_dirs: Vec::new(),
            update_dirs: Vec::new(),
            local_app_data: local.clone(),
            roaming_app_data: PathBuf::from("C:\\Users\\User\\AppData\\Roaming"),
            program_data: PathBuf::from("C:\\ProgramData"),
            dev_roots: Vec::new(),
        };
        let allowed = locations.dev_cache_dirs();
        assert!(
            allowed
                .iter()
                .any(|path| normalized_key(path).ends_with("amd\\glcache"))
        );
        assert!(
            allowed
                .iter()
                .any(|path| normalized_key(path).ends_with("steam\\htmlcache"))
        );
        assert!(
            allowed
                .iter()
                .any(|path| normalized_key(path).ends_with("saved\\webcache"))
        );
        assert!(
            allowed
                .iter()
                .all(|path| locations.is_whitelisted_dev_cache_root(path))
        );
        // Целые Steam/Epic, node_modules, ProgramData и браузерные профили — нет.
        for bad in [
            local.join("Steam"),
            local.join("Steam").join("userdata"),
            local.join("Steam").join("config"),
            local.join("EpicGamesLauncher"),
            local.join("EpicGamesLauncher").join("Saved"),
            local.join("EpicGamesLauncher").join("Saved").join("Logs"),
            local.join("EpicGamesLauncher").join("Saved").join("Config"),
            local.join("node_modules"),
            local.join("Google").join("Chrome").join("User Data"),
            local.join("Microsoft").join("Edge").join("User Data"),
            PathBuf::from("C:\\ProgramData\\NVIDIA Corporation"),
            PathBuf::from("C:\\ProgramData"),
            PathBuf::from("C:\\Windows\\Temp"),
        ] {
            assert!(
                !locations.is_whitelisted_dev_cache_root(&bad),
                "{} must not be whitelisted",
                bad.display()
            );
        }
        for bad in [
            "Cookies",
            "Login Data",
            "login data",
            "Web Data",
            "Local State",
            "session.dat",
            "sessions.json",
            "auth_token.bin",
            "user_password.txt",
            "app.log",
            "key4.db",
            "logins.json",
            "accounts.db",
            "Profile",
        ] {
            assert!(
                !name_allowed(SystemCategory::DevCaches, OsStr::new(bad)),
                "{bad} must be rejected for DevCaches"
            );
        }
        for good in ["shader.bin", "data_0", "12345", "cache.dat", "old_cache"] {
            assert!(
                name_allowed(SystemCategory::DevCaches, OsStr::new(good)),
                "{good} should remain allowed"
            );
        }
        assert!(is_browser_protected(
            &local
                .join("Google")
                .join("Chrome")
                .join("User Data")
                .join("Default")
                .join("Cache")
                .join("data_0")
        ));
    }

    #[test]
    fn dev_scan_lists_build_candidates_only_inside_selected_roots() {
        let base = temp_tree("roots");
        let selected = base.join("selected");
        let other = base.join("other");
        write_bytes(&selected.join("app").join("Cargo.toml"), 5);
        write_bytes(
            &selected
                .join("app")
                .join("target")
                .join("debug")
                .join("a.bin"),
            20,
        );
        write_bytes(
            &selected
                .join("app")
                .join("node_modules")
                .join("pkg")
                .join("index.js"),
            10,
        );
        write_bytes(&selected.join(".gradle").join("caches").join("a.bin"), 7);
        write_bytes(&selected.join("pkg").join("__pycache__").join("a.pyc"), 3);
        write_bytes(
            &selected.join("venv").join(".venv").join("bin").join("a"),
            4,
        );
        write_bytes(
            &other.join("node_modules").join("big").join("index.js"),
            100,
        );
        let locations = dev_test_locations(&base, vec![selected.clone()]);
        let scan = scan_system_with_cancel(&locations, Arc::new(AtomicBool::new(false)));
        let paths: Vec<&Path> = scan
            .dev_build_candidates
            .iter()
            .map(|candidate| candidate.path.as_path())
            .collect();
        for expected in [
            selected.join("app").join("node_modules"),
            selected.join("app").join("target"),
            selected.join(".gradle"),
            selected.join("pkg").join("__pycache__"),
            selected.join("venv").join(".venv"),
        ] {
            assert!(
                paths.contains(&expected.as_path()),
                "missing candidate {}",
                expected.display()
            );
        }
        assert!(
            paths.iter().all(|path| !path.starts_with(&other)),
            "candidates outside selected roots must not appear"
        );
        assert_eq!(scan.dev_build_candidates.len(), 5);
        assert!(
            scan.dev_build_candidates
                .iter()
                .all(|candidate| !candidate.default_selected)
        );
        let node_modules = scan
            .dev_build_candidates
            .iter()
            .find(|candidate| candidate.kind == DevBuildKind::NodeModules)
            .expect("node_modules candidate");
        assert_eq!(node_modules.files, 1);
        assert_eq!(node_modules.bytes, 10);
        assert!(node_modules.last_activity.is_some());
        assert_eq!(node_modules.root, selected);
        assert!(!scan.orphan_preview_scanned);
        assert!(scan.orphan_preview.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn orphan_preview_thresholds_are_conservative() {
        let now = SystemTime::now();
        let policy = OrphanPolicy {
            min_bytes: 100,
            min_age: Duration::from_secs(180 * 24 * 60 * 60),
        };
        let old = Some(now - Duration::from_secs(200 * 24 * 60 * 60));
        assert!(orphan_verdict(100, old, now, policy).is_none());
        assert!(orphan_verdict(50, old, now, policy).is_none());
        assert!(
            orphan_verdict(
                101,
                Some(now - Duration::from_secs(10 * 24 * 60 * 60)),
                now,
                policy
            )
            .is_none()
        );
        assert!(orphan_verdict(101, None, now, policy).is_none());
        assert!(orphan_verdict(101, Some(now + Duration::from_secs(60)), now, policy).is_none());
        let verdict = orphan_verdict(101, old, now, policy).expect("old large folder");
        assert!(verdict.age_days >= 180);
        assert!(verdict.reason.contains("предпросмотр"));
    }

    #[test]
    fn orphan_preview_skips_installed_or_known_and_is_never_cleaned() {
        let base = temp_tree("orphan");
        let local = base.join("local");
        let roaming = base.join("roaming");
        fs::create_dir_all(&local).expect("create local");
        fs::create_dir_all(&roaming).expect("create roaming");
        let old_time = SystemTime::now() - Duration::from_secs(240 * 24 * 60 * 60);

        let old = local.join("OldVendorData");
        write_bytes(&old.join("blob.bin"), 64);
        age_file(&old.join("blob.bin"), old_time);

        let old_roaming = roaming.join("OldRoamingThing");
        write_bytes(&old_roaming.join("blob.bin"), 64);
        age_file(&old_roaming.join("blob.bin"), old_time);

        let recent = local.join("RecentVendorData");
        write_bytes(&recent.join("blob.bin"), 64);

        let known = local.join("Microsoft");
        write_bytes(&known.join("old.bin"), 64);
        age_file(&known.join("old.bin"), old_time);

        let installed = local.join("InstalledVendor");
        write_bytes(&installed.join("app.exe"), 8);
        age_file(&installed.join("app.exe"), old_time);
        write_bytes(&installed.join("data.bin"), 64);
        age_file(&installed.join("data.bin"), old_time);

        let locations = dev_test_locations(&base, Vec::new());
        let policy = OrphanPolicy {
            min_bytes: 10,
            min_age: Duration::from_secs(180 * 24 * 60 * 60),
        };
        let preview = collect_orphan_preview(
            &locations,
            SystemTime::now(),
            &AtomicBool::new(false),
            policy,
        );
        let names: Vec<String> = preview
            .iter()
            .map(|orphan| {
                orphan
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default()
            })
            .collect();
        assert!(names.iter().any(|name| name == "OldVendorData"));
        assert!(names.iter().any(|name| name == "OldRoamingThing"));
        for skipped in ["RecentVendorData", "Microsoft", "InstalledVendor"] {
            assert!(
                !names.iter().any(|name| name == skipped),
                "{skipped} must not be marked as orphaned"
            );
        }

        // Штатный скан без явного флага не запускает тяжёлый предпросмотр.
        let scan = scan_system_with_cancel(&locations, Arc::new(AtomicBool::new(false)));
        assert!(!scan.orphan_preview_scanned);
        assert!(scan.orphan_preview.is_empty());

        // Даже выбранная категория DevCaches не удаляет папки предпросмотра.
        let mut selected = [false; 7];
        selected[SystemCategory::DevCaches.index()] = true;
        let report = clean_selected(&locations, &selected);
        assert_eq!(report.freed_files, 0);
        assert!(old.join("blob.bin").exists());
        assert!(old_roaming.join("blob.bin").exists());
        assert!(installed.join("data.bin").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dev_build_dirs_require_category_and_explicit_valid_choice() {
        let base = temp_tree("build_clean");
        let root = base.join("root");
        write_bytes(&root.join("dev").join("node_modules").join("a.js"), 10);
        let outside = base.join("outside");
        write_bytes(&outside.join("node_modules").join("b.js"), 10);
        fs::create_dir_all(base.join("local")).expect("create local");
        let locations = dev_test_locations(&base, vec![root.clone()]);
        let node_modules = root.join("dev").join("node_modules");

        let mut selected = [false; 7];
        selected[SystemCategory::DevCaches.index()] = true;

        // По умолчанию (без поштучной отметки) каталог сборки не трогается.
        let _ = clean_selected(&locations, &selected);
        assert!(node_modules.join("a.js").exists());

        // Отметка без выбранной категории игнорируется.
        let none = [false; 7];
        let _ = clean_selected_with_build_dirs(
            &locations,
            &none,
            std::slice::from_ref(&node_modules),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(node_modules.join("a.js").exists());

        // Путь вне выбранного корня не принимается даже при выбранной категории.
        let report = clean_selected_with_build_dirs(
            &locations,
            &selected,
            &[outside.join("node_modules")],
            Arc::new(AtomicBool::new(false)),
        );
        assert!(outside.join("node_modules").join("b.js").exists());
        assert!(report.skipped_other >= 1);
        assert!(node_modules.join("a.js").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
