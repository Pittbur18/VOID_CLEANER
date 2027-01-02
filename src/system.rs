//! Безопасная очистка системного диска: строго перечисленные категории,
//! автоопределение системного тома и профиля пользователя, фильтрация
//! кандидатов на удаление и устойчивое к блокировкам удаление файлов.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::removal::{
    RemovalFailureKind, RemovalMode, RemovalOutcome, remove_scanned_file_detailed,
};
use crate::scan::FileInfo;

const FILE_ATTRIBUTE_READONLY_FLAG: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN_FLAG: u32 = 0x2;

/// Атрибуты элемента, отображаемые бейджами во всех подвкладках очистки.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryAttributes {
    pub hidden: bool,
    pub readonly: bool,
}

/// Читает `HIDDEN`/`READONLY`, не переходя по символической ссылке.
pub fn entry_attributes(path: &Path) -> EntryAttributes {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        fs::symlink_metadata(path).map_or_else(
            |_| EntryAttributes::default(),
            |meta| {
                let attributes = meta.file_attributes();
                EntryAttributes {
                    hidden: attributes & FILE_ATTRIBUTE_HIDDEN_FLAG != 0,
                    readonly: attributes & FILE_ATTRIBUTE_READONLY_FLAG != 0,
                }
            },
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        EntryAttributes::default()
    }
}

type AttributeCache = HashMap<PathBuf, EntryAttributes>;

fn attribute_cache() -> &'static Mutex<AttributeCache> {
    static CACHE: OnceLock<Mutex<AttributeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Запоминает атрибуты элемента во время фонового сканирования, чтобы
/// отрисовка GUI не выполняла файловый ввод-вывод.
pub fn remember_entry_attributes(path: &Path) {
    let attributes = entry_attributes(path);
    let mut cache = attribute_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= 50_000 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), attributes);
}

/// Атрибуты из кэша сканирования; без записи — оба флага выключены.
pub fn cached_entry_attributes(path: &Path) -> EntryAttributes {
    attribute_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        .copied()
        .unwrap_or_default()
}

/// Рекурсивно снимает `FILE_ATTRIBUTE_READONLY` (и с папок, и с файлов)
/// через Win32 `SetFileAttributesW` перед переносом/удалением.
pub fn clear_readonly_tree(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let _ = crate::removal::clear_readonly_for_removal(path);
    if meta.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly_tree(&entry.path());
            }
        }
        // Каталог мог стать Read-Only при обходе дочерних элементов.
        let _ = crate::removal::clear_readonly_for_removal(path);
    }
}

/// Файлы TEMP моложе 24 часов не трогаем: их могут держать активные
/// процессы, браузеры, установщики и драйверы.
pub const TEMP_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Кэш иконок и Prefetch моложе 30 дней не трогаем: файлы могут быть
/// активны, а свежий Prefetch нужен Windows для ускорения запуска.
pub const ICON_PREFETCH_MIN_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Сколько самых крупных файлов категории показывать в раскрытом списке.
pub const TOP_FILES_LIMIT: usize = 15;
/// Порог «крупной» папки для предпросмотра осиротевших данных (1 ГиБ).
pub const ORPHAN_MIN_BYTES: u64 = 1024 * 1024 * 1024;
/// Папка считается неактивной, если внутри нет файлов моложе 180 дней.
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// Предохранитель для предпросмотра: слишком большие деревья не обходим
/// целиком и не помечаем как осиротевшие.
const ORPHAN_SCAN_MAX_ENTRIES: u64 = 150_000;
/// Каталог карантина внутри `%LOCALAPPDATA%\VOID_CLEANER`. Папки приложений
/// никогда не удаляются безвозвратно: они переносятся сюда и могут быть
/// возвращены. Путь на том же томе, что `%LOCALAPPDATA%`/`%APPDATA%`, поэтому
/// перенос остаётся мгновенным atomic `rename` и не требует прав администратора.
pub const APPDATA_QUARANTINE_DIR: &str = "_VOID_APPDATA_QUARANTINE";
/// Владелец карантина внутри `%LOCALAPPDATA%`; входит в белый список сканера
/// AppData, чтобы сам карантин никогда не считался осиротевшей папкой.
pub const APPDATA_QUARANTINE_PARENT_DIR: &str = "VOID_CLEANER";
/// Минимальный возраст неактивной папки по умолчанию для «ПРИЗРАКОВ APPDATA».
pub const APPDATA_DEFAULT_MIN_AGE_DAYS: u64 = 30;
/// Подсказка для переключателя отключения гибернации.
pub const HIBERNATION_TOOLTIP: &str = "Освобождает 6–13 ГБ на системном диске путём отключения режима гибернации (powercfg /h off). Обычный спящий режим продолжит работать. Требует запуска от имени Администратора.";
/// Подсказка для переключателя очистки Component Store через DISM.
pub const COMPONENT_CLEANUP_TOOLTIP: &str = "Безопасно удаляет устаревшие версии системных компонентов после обновлений Windows (Dism.exe /Online /Cleanup-Image /StartComponentCleanup). Может занять 1–3 минуты; требует прав Администратора.";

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
    /// Архивы и очереди отчётов об ошибках Windows (WER).
    WerReports,
    /// Кэш службы оптимизации доставки Windows.
    DeliveryOptimization,
    /// Архивные логи и CAB-файлы установки Windows.
    OldWindowsLogs,
    /// Временные кэши установщиков и обновляторов программ.
    InstallerCaches,
    /// Распакованные установщики драйверов NVIDIA и AMD.
    GpuInstallers,
    /// Только веб- и загрузочные кэши игровых лаунчеров Steam и Epic Games.
    LauncherCache,
    /// Только медиа- и GPU-кэши Telegram Desktop и Discord.
    MessengerCache,
    /// Устаревший кэш иконок Проводника и старый Prefetch Windows.
    IconPrefetch,
    /// Отключение гибернации Windows с удалением `hiberfil.sys` через
    /// `powercfg.exe /h off`. Команда выполняется только по явной отметке.
    Hibernation,
    /// Очистка устаревших компонентов Windows (`WinSxS`) через
    /// `Dism.exe /Online /Cleanup-Image /StartComponentCleanup`.
    ComponentStore,
}

impl SystemCategory {
    /// Количество категорий. Массивы состояния GUI и отчётов имеют этот
    /// размер; индексы прежних категорий не меняются.
    pub const COUNT: usize = 17;

    pub const ALL: [Self; Self::COUNT] = [
        Self::Temp,
        Self::GpuCache,
        Self::Thumbnails,
        Self::ErrorDumps,
        Self::WindowsUpdate,
        Self::RecycleBin,
        Self::DevCaches,
        Self::WerReports,
        Self::DeliveryOptimization,
        Self::OldWindowsLogs,
        Self::InstallerCaches,
        Self::GpuInstallers,
        Self::LauncherCache,
        Self::MessengerCache,
        Self::IconPrefetch,
        Self::Hibernation,
        Self::ComponentStore,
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
            Self::WerReports => 7,
            Self::DeliveryOptimization => 8,
            Self::OldWindowsLogs => 9,
            Self::InstallerCaches => 10,
            Self::GpuInstallers => 11,
            Self::LauncherCache => 12,
            Self::MessengerCache => 13,
            Self::IconPrefetch => 14,
            Self::Hibernation => 15,
            Self::ComponentStore => 16,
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
            Self::WerReports => "ОТЧЁТЫ ОБ ОШИБКАХ (WER)",
            Self::DeliveryOptimization => "КЭШ ОПТИМИЗАЦИИ ДОСТАВКИ",
            Self::OldWindowsLogs => "СТАРЫЕ ЛОГИ WINDOWS",
            Self::InstallerCaches => "КЭШ УСТАНОВЩИКОВ ПРОГРАММ",
            Self::GpuInstallers => "УСТАНОВЩИКИ ДРАЙВЕРОВ GPU",
            Self::LauncherCache => "КЭШ ИГРОВЫХ ЛАУНЧЕРОВ",
            Self::MessengerCache => "КЭШ МЕССЕНДЖЕРОВ",
            Self::IconPrefetch => "КЭШ ИКОНОК И СТАРЫЙ PREFETCH",
            Self::Hibernation => "Отключить гибернацию Windows (удалить hiberfil.sys)",
            Self::ComponentStore => "Очистка устаревших компонентов Windows (DISM)",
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
            Self::WerReports => "Отчёты WER",
            Self::DeliveryOptimization => "Кэш доставки",
            Self::OldWindowsLogs => "Логи Windows",
            Self::InstallerCaches => "Кэш установщиков",
            Self::GpuInstallers => "Установщики драйверов GPU",
            Self::LauncherCache => "Кэш игровых лаунчеров",
            Self::MessengerCache => "Кэш мессенджеров",
            Self::IconPrefetch => "Кэш иконок и старый Prefetch",
            Self::Hibernation => "Отключить гибернацию Windows (удалить hiberfil.sys)",
            Self::ComponentStore => "Очистка устаревших компонентов Windows (DISM)",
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
            Self::WerReports => {
                "Безопасно: архивы и очередь уже отправленных отчётов об ошибках. Удаляются только файлы внутри ReportArchive и ReportQueue; активные и заблокированные пропускаются."
            }
            Self::DeliveryOptimization => {
                "Безопасно: временный кэш оптимизации доставки. Служба заново загрузит нужные фрагменты; без прав администратора категория просто пропускается."
            }
            Self::OldWindowsLogs => {
                "Безопасно: только архивные файлы .log и .cab в CBS и Panther. Активные журналы, занятые системой, не затрагиваются."
            }
            Self::InstallerCaches => {
                "Безопасно: SquirrelTemp и только временные журналы/трассировки в Package Cache. Зарегистрированные MSI-пакеты, CAB-полезная нагрузка и установленные программы не удаляются."
            }
            Self::GpuInstallers => {
                "Безопасно: только установочные файлы и известные каталоги распаковки драйверов NVIDIA и AMD в C:\\NVIDIA и C:\\AMD. Посторонние файлы и данные пользователя не затрагиваются."
            }
            Self::LauncherCache => {
                "Безопасно: только веб- и загрузочные кэши Steam (appcache\\httpcache, depotcache) и Epic Games (Saved\\webcache*). Игры, steamapps, сохранения и настройки не затрагиваются."
            }
            Self::MessengerCache => {
                "Осторожно: только медиа- и GPU-кэши Telegram Desktop и Discord. Ключи сессий, базы tdata и токены входа не затрагиваются."
            }
            Self::IconPrefetch => {
                "Безопасно: только iconcache_*.db и старый Prefetch (*.pf) старше 30 дней. Проводник и Windows пересоздадут нужные файлы; свежие и занятые файлы пропускаются."
            }
            Self::Hibernation => HIBERNATION_TOOLTIP,
            Self::ComponentStore => COMPONENT_CLEANUP_TOOLTIP,
        }
    }

    /// Текст всплывающей подсказки `[?]` для системных команд.
    pub fn tooltip(self) -> Option<&'static str> {
        match self {
            Self::Hibernation => Some(HIBERNATION_TOOLTIP),
            Self::ComponentStore => Some(COMPONENT_CLEANUP_TOOLTIP),
            _ => None,
        }
    }

    /// Галочка по умолчанию: кэш обновлений, тяжёлые кэши разработки, кэш
    /// мессенджеров, установщики GPU и обе системные команды выключены,
    /// остальные категории включены.
    pub fn default_selected(self) -> bool {
        !matches!(
            self,
            Self::WindowsUpdate
                | Self::DevCaches
                | Self::MessengerCache
                | Self::GpuInstallers
                | Self::Hibernation
                | Self::ComponentStore
        )
    }

    /// Применяется ли к категории пользовательский фильтр возраста.
    /// Корзина очищается целиком оболочкой Windows, её возраст не известен.
    pub fn supports_age_filter(self) -> bool {
        !matches!(
            self,
            Self::RecycleBin | Self::Hibernation | Self::ComponentStore
        )
    }

    /// Категория требует предупреждающего бейджа «ОСТОРОЖНО».
    pub fn cautious(self) -> bool {
        matches!(
            self,
            Self::DevCaches | Self::MessengerCache | Self::Hibernation | Self::ComponentStore
        )
    }
}

/// Пользовательский фильтр возраста файлов для волатильных кэшей и TEMP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AgeFilter {
    /// Без дополнительного ограничения (базовые пороги категорий остаются).
    #[default]
    All,
    Days3,
    Days7,
    Days30,
}

impl AgeFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Days3, Self::Days7, Self::Days30];

    pub fn days(self) -> u64 {
        match self {
            Self::All => 0,
            Self::Days3 => 3,
            Self::Days7 => 7,
            Self::Days30 => 30,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "Все файлы",
            Self::Days3 => "> 3 дней",
            Self::Days7 => "> 7 дней",
            Self::Days30 => "> 30 дней",
        }
    }

    /// Восстанавливает фильтр из сохранённого числа дней.
    pub fn from_days(days: u8) -> Self {
        match days {
            0 => Self::All,
            1..=3 => Self::Days3,
            4..=7 => Self::Days7,
            _ => Self::Days30,
        }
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
    /// Архивы и очереди отчётов WER в профиле пользователя и ProgramData.
    pub wer_report_dirs: Vec<PathBuf>,
    /// Кэш службы оптимизации доставки Windows.
    pub delivery_optimization_dirs: Vec<PathBuf>,
    /// Каталоги архивных журналов установки Windows.
    pub old_windows_log_dirs: Vec<PathBuf>,
    /// Временные каталоги установщиков (SquirrelTemp, Package Cache).
    pub installer_cache_dirs: Vec<PathBuf>,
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
        let local_wer = local.join("Microsoft").join("Windows").join("WER");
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
            // Архивы и очередь WER принадлежат отдельной категории
            // `WerReports`; в `ErrorDumps` оставляем только дампы сбоев,
            // чтобы один и тот же файл не считался дважды.
            wer_dirs: dedupe(vec![local.join("CrashDumps")]),
            update_dirs: vec![windows.join("SoftwareDistribution").join("Download")],
            wer_report_dirs: dedupe(vec![
                local_wer.join("ReportArchive"),
                local_wer.join("ReportQueue"),
                wer.join("ReportArchive"),
                wer.join("ReportQueue"),
            ]),
            delivery_optimization_dirs: vec![
                windows
                    .join("ServiceProfiles")
                    .join("NetworkService")
                    .join("AppData")
                    .join("Local")
                    .join("Microsoft")
                    .join("Windows")
                    .join("DeliveryOptimization")
                    .join("Cache"),
            ],
            old_windows_log_dirs: vec![windows.join("Logs").join("CBS"), windows.join("Panther")],
            installer_cache_dirs: dedupe(vec![
                local.join("SquirrelTemp"),
                local.join("Package Cache"),
            ]),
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
            SystemCategory::WerReports => self.wer_report_dirs.clone(),
            SystemCategory::DeliveryOptimization => self.delivery_optimization_dirs.clone(),
            SystemCategory::OldWindowsLogs => self.old_windows_log_dirs.clone(),
            SystemCategory::InstallerCaches => self.installer_cache_dirs.clone(),
            SystemCategory::GpuInstallers => filter_existing(vec![
                self.system_drive.join("NVIDIA"),
                self.system_drive.join("AMD"),
            ]),
            SystemCategory::LauncherCache => self.launcher_cache_dirs(),
            SystemCategory::MessengerCache => self.messenger_cache_dirs(),
            SystemCategory::IconPrefetch => filter_existing(vec![
                self.local_app_data
                    .join("Microsoft")
                    .join("Windows")
                    .join("Explorer"),
                self.system_drive.join("Windows").join("Prefetch"),
            ]),
            // Системные команды не обходят файловые каталоги: гибернация
            // считается по одному `hiberfil.sys`, а Component Store очищает
            // сам DISM. Белый список путей для них не требуется.
            SystemCategory::Hibernation | SystemCategory::ComponentStore => Vec::new(),
        }
    }

    /// Только веб-/загрузочные кэши Steam и Epic Games. Игры и сохранения
    /// находятся вне этих корней и никогда не обходятся.
    pub fn launcher_cache_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if self.local_app_data.is_absolute() {
            let local = &self.local_app_data;
            dirs.push(local.join("Steam").join("appcache").join("httpcache"));
            dirs.push(local.join("Steam").join("depotcache"));
            let saved = local.join("EpicGamesLauncher").join("Saved");
            dirs.push(saved.join("webcache"));
            // Все версии CEF-кэша Epic: `webcache` и `webcache*` в `Saved`.
            if let Ok(entries) = fs::read_dir(&saved) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if name.starts_with("webcache") {
                        dirs.push(entry.path());
                    }
                }
            }
        }
        filter_existing(dedupe(dirs))
    }

    /// Только кэши Telegram Desktop и Discord. Корни `tdata` и профили
    /// целиком сюда не входят: ключи сессий и токены недостижимы для очистки.
    pub fn messenger_cache_dirs(&self) -> Vec<PathBuf> {
        if !self.roaming_app_data.is_absolute() {
            return Vec::new();
        }
        let roaming = &self.roaming_app_data;
        let telegram = roaming
            .join("Telegram Desktop")
            .join("tdata")
            .join("user_data");
        let discord = roaming.join("discord");
        filter_existing(dedupe(vec![
            telegram.join("cache"),
            telegram.join("media_cache"),
            discord.join("Cache"),
            discord.join("Code Cache"),
            discord.join("GPUCache"),
        ]))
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

/// Оставляет только реально существующие каталоги (без перехода по ссылкам
/// и без создания путей). Нужен для необязательных корней новых категорий.
fn filter_existing(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
        .collect()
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
    /// Корень, внутри которого найдена папка: `%LOCALAPPDATA%` или `%APPDATA%`.
    pub scope: AppDataScope,
    pub bytes: u64,
    pub files: u64,
    pub last_activity: Option<SystemTime>,
    pub age_days: u64,
    pub reason: String,
}

/// Корень данных приложения: локальный или роуминг-профиль.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppDataScope {
    Local,
    Roaming,
}

impl AppDataScope {
    /// Подпись и имя подкаталога внутри карантина.
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Roaming => "Roaming",
        }
    }
}

/// Настройки сканирования «ПРИЗРАКОВ APPDATA».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppDataScanOptions {
    pub include_local: bool,
    pub include_roaming: bool,
    pub min_age_days: u64,
}

impl Default for AppDataScanOptions {
    fn default() -> Self {
        Self {
            include_local: true,
            include_roaming: true,
            min_age_days: APPDATA_DEFAULT_MIN_AGE_DAYS,
        }
    }
}

/// Результат безопасного сканирования верхнеуровневых папок AppData.
#[derive(Debug, Clone, Default)]
pub struct AppDataScan {
    pub folders: Vec<OrphanFolder>,
    pub scanned_dirs: usize,
    pub skipped_protected: usize,
    pub skipped_installed: usize,
    pub errors: usize,
    pub cancelled: bool,
}

impl AppDataScan {
    pub fn total_bytes(&self) -> u64 {
        self.folders
            .iter()
            .map(|folder| folder.bytes)
            .fold(0_u64, u64::saturating_add)
    }
}

/// Запрос на перенос одной папки в карантин с ожидаемым снимком состояния.
#[derive(Debug, Clone)]
pub struct AppDataQuarantineRequest {
    pub path: PathBuf,
    pub bytes: u64,
    pub files: u64,
    pub last_activity: Option<SystemTime>,
}

impl From<&OrphanFolder> for AppDataQuarantineRequest {
    fn from(folder: &OrphanFolder) -> Self {
        Self {
            path: folder.path.clone(),
            bytes: folder.bytes,
            files: folder.files,
            last_activity: folder.last_activity,
        }
    }
}

/// Запись манифеста отката для одной перенесённой папки.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppDataQuarantineEntry {
    pub original_path: String,
    pub quarantine_path: String,
    pub scope: AppDataScope,
    pub folder_name: String,
    pub bytes: u64,
    pub files: u64,
}

/// Содержимое `_VOID_APPDATA_QUARANTINE\last_quarantine.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppDataQuarantineManifest {
    pub version: u32,
    pub created_utc: String,
    pub batch: String,
    pub entries: Vec<AppDataQuarantineEntry>,
}

/// Итог переноса выбранных папок в карантин.
#[derive(Debug, Clone, Default)]
pub struct AppDataQuarantineReport {
    pub moved: usize,
    pub bytes: u64,
    pub files: u64,
    pub skipped: usize,
    pub errors: Vec<String>,
    pub moved_paths: Vec<PathBuf>,
    pub batch: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub cancelled: bool,
}

/// Итог 1-click отката последнего карантина.
#[derive(Debug, Clone, Default)]
pub struct AppDataUndoReport {
    pub restored: usize,
    pub restored_bytes: u64,
    pub skipped: usize,
    pub remaining: usize,
    pub errors: Vec<String>,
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
    pub categories: [CategoryScan; SystemCategory::COUNT],
    pub free_bytes: u64,
    pub total_bytes: u64,
    /// Размер `C:\Windows.old`, если каталог присутствует. Только для
    /// информационного баннера: приложение никогда не удаляет его само.
    pub windows_old_bytes: u64,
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

    pub fn selected_bytes(&self, selected: &[bool]) -> u64 {
        SystemCategory::ALL
            .iter()
            .filter(|category| selected.get(category.index()).copied().unwrap_or(false))
            .map(|category| self.category(*category).bytes)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn selected_files(&self, selected: &[bool]) -> u64 {
        SystemCategory::ALL
            .iter()
            .filter(|category| selected.get(category.index()).copied().unwrap_or(false))
            .map(|category| self.category(*category).files)
            .fold(0_u64, u64::saturating_add)
    }
}

/// Настройки фонового анализа системы.
#[derive(Debug, Clone, Default)]
pub struct SystemScanOptions {
    /// Пользовательский фильтр возраста для волатильных кэшей и TEMP.
    pub age_filter: AgeFilter,
    /// Пути, исключённые пользователем (файлы или каталоги).
    pub exclusions: Vec<PathBuf>,
    /// По явному запросу добавляет предпросмотр «осиротевших» папок.
    pub include_orphan_preview: bool,
    /// Дополнительно посчитать размер `C:\Windows.old` для баннера.
    pub detect_windows_old: bool,
}

/// Настройки очистки: возраст, исключения и явно выбранные каталоги сборки.
#[derive(Debug, Clone, Default)]
pub struct CleanOptions {
    pub age_filter: AgeFilter,
    /// Постоянные пользовательские исключения.
    pub exclusions: Vec<PathBuf>,
    /// Временно снятые пользователем элементы (файлы/каталоги).
    pub excluded_items: Vec<PathBuf>,
    /// Явно отмеченные каталоги сборки для категории `DevCaches`.
    pub build_dirs: Vec<PathBuf>,
    /// Создать точку восстановления перед удалением (нужны права админа).
    pub create_restore_point: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CategoryClean {
    pub freed_bytes: u64,
    pub freed_files: u64,
    pub skipped_locked: u64,
    pub skipped_other: u64,
}

/// Результат выполнения системной команды (гибернация или DISM).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SystemCommandOutcome {
    /// Команда не запрашивалась пользователем.
    #[default]
    NotRequested,
    /// Команда успешно завершилась.
    Succeeded,
    /// Для выполнения нужны права администратора.
    AdminRequired,
    /// Команда не запустилась или завершилась с ошибкой.
    Failed,
}

impl SystemCommandOutcome {
    pub fn admin_required(self) -> bool {
        self == Self::AdminRequired
    }

    pub fn failed(self) -> bool {
        self == Self::Failed
    }

    pub fn succeeded(self) -> bool {
        self == Self::Succeeded
    }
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
    pub per_category: [CategoryClean; SystemCategory::COUNT],
    /// Точка восстановления была запрошена и успешно создана.
    pub restore_point_created: bool,
    /// Точка восстановления была запрошена, но не создана; очистка отменена.
    pub restore_point_failed: bool,
    /// Результат `powercfg.exe /h off`, если категория была выбрана.
    pub hibernation: SystemCommandOutcome,
    /// Результат `Dism.exe /Online /Cleanup-Image /StartComponentCleanup`,
    /// если категория была выбрана.
    pub component_cleanup: SystemCommandOutcome,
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

/// `candidate` совпадает с `root` или находится строго внутри него.
fn is_same_or_within(root: &Path, candidate: &Path) -> bool {
    normalized_key(root) == normalized_key(candidate) || is_within(root, candidate)
}

/// Пользовательское исключение: путь совпадает с исключённым файлом/папкой
/// или находится внутри исключённой папки. Регистр и разделители не важны.
pub fn is_excluded_path(exclusions: &[PathBuf], path: &Path) -> bool {
    exclusions.iter().any(|excluded| {
        excluded.is_absolute()
            && (normalized_key(excluded) == normalized_key(path) || is_within(excluded, path))
    })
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

/// Минимальный возраст файлов категории с учётом пользовательского фильтра.
/// Базовые пороги TEMP (24 ч) и иконок/Prefetch (30 дней) не уменьшаются.
pub fn required_age(category: SystemCategory, filter: AgeFilter) -> Duration {
    if !category.supports_age_filter() {
        return Duration::ZERO;
    }
    let selected = Duration::from_secs(filter.days().saturating_mul(24 * 60 * 60));
    match category {
        SystemCategory::Temp => selected.max(TEMP_MIN_AGE),
        SystemCategory::IconPrefetch => selected.max(ICON_PREFETCH_MIN_AGE),
        _ => selected,
    }
}

/// Проверка возраста с учётом порога категории. Для порога 0 ограничений
/// нет; для ненулевого порога неизвестный mtime считается небезопасным.
pub fn file_age_ok(modified: Option<SystemTime>, now: SystemTime, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    modified.is_some_and(|modified| {
        now.duration_since(modified)
            .map(|age| age >= min_age)
            .unwrap_or(false)
    })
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
        SystemCategory::OldWindowsLogs => Path::new(file_name)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("log") || extension.eq_ignore_ascii_case("cab")
            }),
        SystemCategory::IconPrefetch => {
            let name = file_name.to_string_lossy().to_ascii_lowercase();
            (name.starts_with("iconcache_") && name.ends_with(".db"))
                || (name.ends_with(".pf") && name.len() > 3)
        }
        _ => true,
    }
}

/// В категории `IconPrefetch` Проводник даёт только `iconcache_*.db`, а
/// `Prefetch` — только `*.pf`. Имя проверяется вместе с конкретным корнем.
pub fn icon_prefetch_name_allowed(root: &Path, file_name: &std::ffi::OsStr) -> bool {
    let Some(root_name) = root.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = file_name.to_string_lossy().to_ascii_lowercase();
    if root_name.eq_ignore_ascii_case("Prefetch") {
        lower.ends_with(".pf") && lower.len() > 3
    } else if root_name.eq_ignore_ascii_case("Explorer") {
        lower.starts_with("iconcache_") && lower.ends_with(".db")
    } else {
        false
    }
}

/// В `Package Cache` удаляются только временные журналы и трассировки.
/// Зарегистрированные MSI/CAB-файлы и остальные данные установщика не
/// затрагиваются. `SquirrelTemp` — выделенный временный каталог, в нём можно
/// очищать все файлы.
pub fn installer_cache_name_allowed(root: &Path, file_name: &std::ffi::OsStr) -> bool {
    let is_package_cache = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("Package Cache"));
    if !is_package_cache {
        return true;
    }
    Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "log" | "tmp" | "etl" | "dmp"
            )
        })
}

/// Известные каталоги, в которые NVIDIA/AMD распаковывают установщики
/// драйверов. Файлы вне этих каталогов допустимы только как явные
/// установочные артефакты.
const GPU_INSTALLER_DIRS: &[&str] = &[
    "displaydriver",
    "nvi2",
    "physx",
    "gfexperience",
    "packages",
    "bin64",
    "config",
];

/// Установочные артефакты GPU-драйверов: `setup.exe` и типовые расширения.
pub fn gpu_installer_artifact_name(file_name: &std::ffi::OsStr) -> bool {
    let name = file_name.to_string_lossy();
    if name.eq_ignore_ascii_case("setup.exe") {
        return true;
    }
    Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "msi" | "cab" | "inf" | "cat" | "sys"
            )
        })
}

/// Строгий белый список для `C:\NVIDIA` и `C:\AMD`: произвольные файлы
/// пользователя (например, `NVIDIA\notes.txt`) не должны попадать в очистку.
pub fn gpu_installer_relative_allowed(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut components = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        components.push(name.to_string_lossy().to_ascii_lowercase());
    }
    let Some((file_name, directories)) = components.split_last() else {
        return false;
    };
    gpu_installer_artifact_name(std::ffi::OsStr::new(file_name))
        || directories
            .iter()
            .any(|directory| GPU_INSTALLER_DIRS.contains(&directory.as_str()))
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
    collect_eligible_with_options(
        root,
        category,
        now,
        AgeFilter::All,
        &[],
        &[],
        &AtomicBool::new(false),
    )
}

/// Набор фильтров обхода: возраст, постоянные исключения и временно
/// снятые пользователем элементы.
#[derive(Debug, Clone, Copy)]
struct EligibleFilter<'a> {
    age: AgeFilter,
    exclusions: &'a [PathBuf],
    excluded_items: &'a [PathBuf],
}

#[allow(clippy::too_many_arguments)]
fn collect_eligible_with_options(
    root: &Path,
    category: SystemCategory,
    now: SystemTime,
    age_filter: AgeFilter,
    exclusions: &[PathBuf],
    excluded_items: &[PathBuf],
    cancel: &AtomicBool,
) -> (Vec<(PathBuf, u64)>, u64, u64) {
    let filter = EligibleFilter {
        age: age_filter,
        exclusions,
        excluded_items,
    };
    let mut files = Vec::new();
    let mut errors = 0_u64;
    let mut protected = 0_u64;
    if is_excluded_path(filter.exclusions, root) || is_excluded_path(filter.excluded_items, root) {
        return (files, errors, protected);
    }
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
        .filter_entry(|entry| {
            entry.depth() == 0
                || (!is_reparse_entry(entry)
                    && !is_excluded_path(filter.exclusions, entry.path())
                    && !is_excluded_path(filter.excluded_items, entry.path()))
        });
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
        if category == SystemCategory::InstallerCaches && !installer_cache_name_allowed(root, name)
        {
            continue;
        }
        if category == SystemCategory::GpuInstallers && !gpu_installer_relative_allowed(root, path)
        {
            continue;
        }
        if category == SystemCategory::DevCaches && !dev_cache_relative_allowed(root, path) {
            continue;
        }
        if category == SystemCategory::IconPrefetch && !icon_prefetch_name_allowed(root, name) {
            continue;
        }
        if !is_safe_delete_target(root, path) {
            continue;
        }
        let min_age = required_age(category, filter.age);
        if !file_age_ok(meta.modified().ok(), now, min_age) {
            continue;
        }
        remember_entry_attributes(path);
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
    scan_system_with_options(
        locations,
        cancel,
        &SystemScanOptions {
            include_orphan_preview,
            ..SystemScanOptions::default()
        },
    )
}

/// Анализ с пользовательским фильтром возраста, исключениями и
/// необязательным детектором `C:\Windows.old`.
pub fn scan_system_with_options(
    locations: &SystemLocations,
    cancel: Arc<AtomicBool>,
    options: &SystemScanOptions,
) -> SystemScan {
    let now = SystemTime::now();
    let mut scan = SystemScan {
        categories: std::array::from_fn(|_| CategoryScan::default()),
        ..SystemScan::default()
    };
    // WER-архивы исторически попадали и в `ErrorDumps`, и в `WerReports`.
    // Для этих двух категорий ведём общий набор путей: `.wer` из
    // ReportArchive/ReportQueue считается строго один раз и достаётся
    // более конкретной категории `WerReports`. Остальные категории
    // сохраняют прежний подсчёт.
    let mut wer_visited_paths: HashSet<String> = HashSet::new();
    let wer_report_roots = dedupe(locations.wer_report_dirs.clone());
    for category in SystemCategory::ALL {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut result = CategoryScan::default();
        if category == SystemCategory::Hibernation {
            let (bytes, files) = hiberfil_usage(&locations.system_drive);
            result.bytes = bytes;
            result.files = files;
        } else if category == SystemCategory::RecycleBin {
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
                let (files, errors, _protected) = collect_eligible_with_options(
                    &root,
                    category,
                    now,
                    options.age_filter,
                    &options.exclusions,
                    &[],
                    &cancel,
                );
                result.errors = result.errors.saturating_add(errors);
                for (path, bytes) in files {
                    if category == SystemCategory::ErrorDumps
                        && wer_report_roots
                            .iter()
                            .any(|report_root| is_same_or_within(report_root, &path))
                    {
                        continue;
                    }
                    if matches!(
                        category,
                        SystemCategory::ErrorDumps | SystemCategory::WerReports
                    ) && !wer_visited_paths.insert(normalized_key(&path))
                    {
                        continue;
                    }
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
    if options.detect_windows_old && !cancel.load(Ordering::Relaxed) {
        scan.windows_old_bytes = windows_old_size(&locations.system_drive, &cancel);
    }
    if options.include_orphan_preview && !cancel.load(Ordering::Relaxed) {
        scan.orphan_preview =
            collect_orphan_preview(locations, now, &cancel, OrphanPolicy::default());
        scan.orphan_preview_scanned = true;
    }
    let (free, total) = disk_space(&locations.system_drive);
    scan.free_bytes = free;
    scan.total_bytes = total;
    scan
}

/// Размер `hiberfil.sys` в корне системного диска. Ноль, если файла нет
/// (гибернация уже отключена), он недоступен или не является файлом.
pub fn hiberfil_usage(system_drive: &Path) -> (u64, u64) {
    let path = system_drive.join("hiberfil.sys");
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => (meta.len(), 1),
        _ => (0, 0),
    }
}

/// Размер `C:\Windows.old` (без перехода по ссылкам). Вызывается только из
/// фонового анализа: сам обход может быть длительным. Ноль — каталога нет,
/// он недоступен или это reparse-точка.
pub fn windows_old_size(system_drive: &Path, cancel: &AtomicBool) -> u64 {
    let root = system_drive.join("Windows.old");
    let Ok(meta) = fs::symlink_metadata(&root) else {
        return 0;
    };
    if !meta.is_dir() || is_reparse_meta(&meta) {
        return 0;
    }
    summarize_dir(&root, cancel, None).map_or(0, |summary| summary.bytes)
}

const RESTORE_POINT_SCRIPT: &str =
    "Checkpoint-Computer -Description 'VOID_CLEANER' -RestorePointType 'MODIFY_SETTINGS'";

/// Запускает системную команду без консольного окна. Без прав администратора
/// команда не запускается: возвращается явный признак нехватки прав.
#[cfg(windows)]
fn run_hidden_system_command(program: &str, args: &[&str]) -> SystemCommandOutcome {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if !is_elevated() {
        return SystemCommandOutcome::AdminRequired;
    }
    match std::process::Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
    {
        Ok(status) if status.success() => SystemCommandOutcome::Succeeded,
        Ok(_) if !is_elevated() => SystemCommandOutcome::AdminRequired,
        Ok(_) => SystemCommandOutcome::Failed,
        Err(_) if !is_elevated() => SystemCommandOutcome::AdminRequired,
        Err(_) => SystemCommandOutcome::Failed,
    }
}

#[cfg(not(windows))]
fn run_hidden_system_command(_program: &str, _args: &[&str]) -> SystemCommandOutcome {
    SystemCommandOutcome::Failed
}

/// Создаёт точку восстановления Windows. Требует прав администратора.
#[cfg(windows)]
pub fn create_restore_point() -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", RESTORE_POINT_SCRIPT])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|error| format!("не удалось запустить PowerShell: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Checkpoint-Computer завершился с кодом {}",
            status.code().unwrap_or(-1)
        ))
    }
}

#[cfg(not(windows))]
pub fn create_restore_point() -> Result<(), String> {
    Err("точка восстановления поддерживается только в Windows".to_string())
}

/// Запускает штатную очистку диска Windows (`cleanmgr.exe`) для ручной
/// очистки `Windows.old`. Приложение само этот каталог не удаляет.
pub fn launch_disk_cleanup() -> Result<(), String> {
    std::process::Command::new("cleanmgr.exe")
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("не удалось запустить cleanmgr.exe: {error}"))
}

/// Открывает Проводник с выделенным файлом или каталогом.
pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    let argument = format!("/select,{}", path.display());
    std::process::Command::new("explorer.exe")
        .arg(argument)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("не удалось открыть Проводник: {error}"))
}

/// Удаляет файлы выбранных категорий. Заблокированные файлы молча
/// пропускаются и учитываются в `skipped_locked`, остальные ошибки — в
/// `skipped_other`; процесс никогда не прерывается из-за одного файла.
///
/// Прежние шесть категорий сохраняют безвозвратное удаление. Новая
/// категория `DevCaches` перемещает файлы в корзину Windows; каталоги
/// сборки требуют отдельного выбора через `clean_selected_with_build_dirs`.
pub fn clean_selected(locations: &SystemLocations, selected: &[bool]) -> CleanReport {
    clean_selected_with_build_dirs(locations, selected, &[], Arc::new(AtomicBool::new(false)))
}

/// Очистка выбранных категорий с внешним флагом отмены: уже удалённые файлы
/// остаются учтёнными в отчёте, обход прекращается на ближайшей итерации.
pub fn clean_selected_with_cancel(
    locations: &SystemLocations,
    selected: &[bool],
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
    selected: &[bool],
    build_dirs: &[PathBuf],
    cancel: Arc<AtomicBool>,
) -> CleanReport {
    clean_selected_with_options(
        locations,
        selected,
        &CleanOptions {
            build_dirs: build_dirs.to_vec(),
            ..CleanOptions::default()
        },
        cancel,
    )
}

/// Очистка с полными настройками: фильтр возраста, постоянные и временные
/// исключения, явные каталоги сборки и точка восстановления.
pub fn clean_selected_with_options(
    locations: &SystemLocations,
    selected: &[bool],
    options: &CleanOptions,
    cancel: Arc<AtomicBool>,
) -> CleanReport {
    clean_selected_with_options_and_progress(locations, selected, options, cancel, &|_| {})
}

/// То же, что [`clean_selected_with_options`], но с обратным вызовом для
/// текстовых статусов фоновой очистки (например, этапов работы DISM).
pub fn clean_selected_with_options_and_progress(
    locations: &SystemLocations,
    selected: &[bool],
    options: &CleanOptions,
    cancel: Arc<AtomicBool>,
    progress: &dyn Fn(&str),
) -> CleanReport {
    let now = SystemTime::now();
    let mut report = CleanReport::default();
    if options.create_restore_point {
        if create_restore_point().is_ok() {
            report.restore_point_created = true;
        } else {
            // Без запрошенной точки восстановления не удаляем ничего.
            report.restore_point_failed = true;
            return report;
        }
    }
    for category in SystemCategory::ALL {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !selected.get(category.index()).copied().unwrap_or(false) {
            continue;
        }
        let mut per = CategoryClean::default();
        if category == SystemCategory::Hibernation {
            progress("Отключение гибернации Windows (powercfg /h off)…");
            if !is_elevated() {
                report.hibernation = SystemCommandOutcome::AdminRequired;
            } else {
                let (before_bytes, _) = hiberfil_usage(&locations.system_drive);
                let outcome = run_hidden_system_command("powercfg.exe", &["/h", "off"]);
                report.hibernation = outcome;
                if outcome == SystemCommandOutcome::Succeeded {
                    let (after_bytes, _) = hiberfil_usage(&locations.system_drive);
                    per.freed_bytes = before_bytes.saturating_sub(after_bytes);
                    per.freed_files = u64::from(before_bytes > 0 && after_bytes == 0);
                }
            }
        } else if category == SystemCategory::ComponentStore {
            progress("Очистка устаревших компонентов Windows (DISM)… Это может занять 1–3 минуты.");
            if !is_elevated() {
                report.component_cleanup = SystemCommandOutcome::AdminRequired;
            } else {
                let (before_free, _) = disk_space(&locations.system_drive);
                let outcome = run_hidden_system_command(
                    "Dism.exe",
                    &["/Online", "/Cleanup-Image", "/StartComponentCleanup"],
                );
                report.component_cleanup = outcome;
                if outcome == SystemCommandOutcome::Succeeded {
                    let (after_free, _) = disk_space(&locations.system_drive);
                    per.freed_bytes = after_free.saturating_sub(before_free);
                }
            }
        } else if category == SystemCategory::RecycleBin {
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
            progress(&format!("Очистка: {}…", category.short_title()));
            for root in locations.folders(category) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if category == SystemCategory::DevCaches
                    && !locations.is_whitelisted_dev_cache_root(&root)
                {
                    continue;
                }
                let (files, _errors, protected) = collect_eligible_with_options(
                    &root,
                    category,
                    now,
                    options.age_filter,
                    &options.exclusions,
                    &options.excluded_items,
                    &cancel,
                );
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
                    let _ = crate::removal::clear_readonly_for_removal(&path);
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
            if category == SystemCategory::DevCaches && !options.build_dirs.is_empty() {
                clean_dev_build_dirs(
                    locations,
                    &options.build_dirs,
                    &cancel,
                    &mut per,
                    &mut report,
                );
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
    "gog.com",
    "battle.net",
    "gog galaxy",
    "battlenet",
    "epicgameslauncher",
    "epic games",
    "_void_appdata_quarantine",
    "video_dupes",
    "video dupes",
    "void_cleaner",
    "media_dupes",
];

fn is_orphan_dir_name_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // Скрытые папки (в атрибуте или с ведущей точкой) включаются по
    // умолчанию; исключаются только явно защищённые имена приложений.
    !lower.is_empty() && !KNOWN_APP_DATA_DIRS.contains(&lower.as_str())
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

/// Нормализованное имя программы/вендора: только буквы и цифры в нижнем регистре.
fn normalized_soft_name(name: &str) -> String {
    name.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

/// Папка AppData совпадает с установленной программой, её вендором или
/// подстрокой зарегистрированного имени. Любое сомнение — защищаем папку.
fn installed_name_conflicts(folder_name: &str, installed: &[String]) -> bool {
    let folder = normalized_soft_name(folder_name);
    if folder.len() < 3 {
        return true;
    }
    installed.iter().any(|token| {
        token.len() >= 3
            && (token == &folder
                || token.contains(folder.as_str())
                || (folder.len() >= 4 && folder.contains(token.as_str())))
    })
}

/// Имена установленных программ из `Program Files*` и ключей Uninstall
/// реестра Windows. Ошибка чтения реестра не мешает сканированию.
#[cfg(windows)]
fn installed_program_names() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const UNINSTALL_KEYS: [&str; 3] = [
        r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
    ];

    let mut raw: Vec<String> = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        let Some(root) = env_path(variable) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            raw.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    for key in UNINSTALL_KEYS {
        let Ok(output) = Command::new("reg.exe")
            .args(["query", key, "/s", "/v", "DisplayName"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("HKEY_") {
                if let Some(last) = trimmed.rsplit('\\').next() {
                    raw.push(last.to_string());
                }
            } else if let Some((_, value)) = trimmed.split_once("REG_SZ") {
                let value = value.trim();
                if !value.is_empty() {
                    raw.push(value.to_string());
                }
            }
        }
    }
    let mut names: Vec<String> = raw
        .iter()
        .map(|name| normalized_soft_name(name))
        .filter(|name| name.len() >= 3)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(not(windows))]
fn installed_program_names() -> Vec<String> {
    Vec::new()
}

#[derive(Debug, Clone, Default)]
struct OrphanCandidates {
    folders: Vec<OrphanFolder>,
    scanned_dirs: usize,
    skipped_protected: usize,
    skipped_installed: usize,
    errors: usize,
    cancelled: bool,
}

/// Общий детектор прямых дочерних папок `%LOCALAPPDATA%`/`%APPDATA%`:
/// статический белый список, сверка с установленными программами, маркеры
/// установки, точный размер и возраст последней активности.
#[allow(clippy::too_many_arguments)]
fn collect_orphan_candidates(
    locations: &SystemLocations,
    scopes: &[AppDataScope],
    now: SystemTime,
    cancel: &AtomicBool,
    policy: OrphanPolicy,
    max_entries: Option<u64>,
    installed: &[String],
    preview: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> OrphanCandidates {
    let mut result = OrphanCandidates::default();
    let mut roots: Vec<(PathBuf, AppDataScope)> = Vec::new();
    for scope in scopes {
        let root = match scope {
            AppDataScope::Local => &locations.local_app_data,
            AppDataScope::Roaming => &locations.roaming_app_data,
        };
        if roots
            .iter()
            .any(|(existing, _)| normalized_key(existing) == normalized_key(root))
        {
            continue;
        }
        roots.push((root.clone(), *scope));
    }

    let mut queued: Vec<(PathBuf, AppDataScope, Option<SystemTime>)> = Vec::new();
    for (root, scope) in &roots {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        if !root.is_absolute() || is_protected_root(root) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(root) else {
            result.errors = result.errors.saturating_add(1);
            continue;
        };
        if !meta.is_dir() || is_reparse_meta(&meta) {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            result.errors = result.errors.saturating_add(1);
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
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
                result.skipped_protected = result.skipped_protected.saturating_add(1);
                continue;
            }
            if !installed.is_empty() && installed_name_conflicts(name, installed) {
                result.skipped_installed = result.skipped_installed.saturating_add(1);
                continue;
            }
            remember_entry_attributes(&path);
            queued.push((path, *scope, meta.modified().ok()));
        }
    }

    result.scanned_dirs = queued.len();
    let total = queued.len();
    progress(0, total);
    for (index, (path, scope, folder_mtime)) in queued.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        if has_install_markers(&path, cancel) {
            result.skipped_installed = result.skipped_installed.saturating_add(1);
            progress(index + 1, total);
            continue;
        }
        let Some(summary) = summarize_dir(&path, cancel, max_entries) else {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            result.errors = result.errors.saturating_add(1);
            progress(index + 1, total);
            continue;
        };
        let last_activity = summary.last_activity.or(folder_mtime);
        let Some(verdict) = orphan_verdict(summary.bytes, last_activity, now, policy) else {
            progress(index + 1, total);
            continue;
        };
        let reason = if preview {
            verdict.reason
        } else {
            format!(
                "Нет признаков установленного приложения; файлы не менялись {} дн. Кандидат в карантин (без удаления).",
                verdict.age_days
            )
        };
        result.folders.push(OrphanFolder {
            path,
            scope,
            bytes: summary.bytes,
            files: summary.files,
            last_activity,
            age_days: verdict.age_days,
            reason,
        });
        progress(index + 1, total);
    }
    result
        .folders
        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    result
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
    collect_orphan_candidates(
        locations,
        &[AppDataScope::Local, AppDataScope::Roaming],
        now,
        cancel,
        policy,
        Some(ORPHAN_SCAN_MAX_ENTRIES),
        &[],
        true,
        &mut |_, _| {},
    )
    .folders
}

/// Полное безопасное сканирование «ПРИЗРАКОВ APPDATA». Ничего не удаляет:
/// результат используется только для явного переноса в карантин.
pub fn scan_appdata_orphans(
    locations: &SystemLocations,
    options: &AppDataScanOptions,
    cancel: Arc<AtomicBool>,
    progress: &mut dyn FnMut(usize, usize),
) -> AppDataScan {
    let mut scopes = Vec::new();
    if options.include_local {
        scopes.push(AppDataScope::Local);
    }
    if options.include_roaming {
        scopes.push(AppDataScope::Roaming);
    }
    let policy = OrphanPolicy {
        min_bytes: 0,
        min_age: Duration::from_secs(options.min_age_days.max(1).saturating_mul(24 * 60 * 60)),
    };
    let installed = installed_program_names();
    let candidates = collect_orphan_candidates(
        locations,
        &scopes,
        SystemTime::now(),
        &cancel,
        policy,
        None,
        &installed,
        false,
        progress,
    );
    AppDataScan {
        folders: candidates.folders,
        scanned_dirs: candidates.scanned_dirs,
        skipped_protected: candidates.skipped_protected,
        skipped_installed: candidates.skipped_installed,
        errors: candidates.errors,
        cancelled: candidates.cancelled,
    }
}

/// Корень карантина: `%LOCALAPPDATA%\VOID_CLEANER\_VOID_APPDATA_QUARANTINE`.
pub fn appdata_quarantine_root(locations: &SystemLocations) -> PathBuf {
    locations
        .local_app_data
        .join(APPDATA_QUARANTINE_PARENT_DIR)
        .join(APPDATA_QUARANTINE_DIR)
}

/// Старый корень карантина в корне системного диска: только для чтения
/// манифеста и совместимого Undo/открытия уже существующих записей.
pub fn legacy_appdata_quarantine_root(locations: &SystemLocations) -> PathBuf {
    locations.system_drive.join(APPDATA_QUARANTINE_DIR)
}

/// Каталог, который нужно открыть кнопкой «ОТКРЫТЬ ПАПКУ КАРАНТИНА»: текущий,
/// а если его ещё нет — существующий старый корень.
pub fn appdata_quarantine_open_root(locations: &SystemLocations) -> PathBuf {
    let current = appdata_quarantine_root(locations);
    if current.is_dir() {
        return current;
    }
    let legacy = legacy_appdata_quarantine_root(locations);
    if legacy.is_dir() { legacy } else { current }
}

fn appdata_manifest_path(locations: &SystemLocations) -> PathBuf {
    appdata_quarantine_root(locations).join("last_quarantine.json")
}

fn appdata_quarantine_roots(locations: &SystemLocations) -> [PathBuf; 2] {
    [
        appdata_quarantine_root(locations),
        legacy_appdata_quarantine_root(locations),
    ]
}

/// Корень карантина (текущий или устаревший), которому принадлежит путь.
fn quarantine_root_containing(locations: &SystemLocations, path: &Path) -> Option<PathBuf> {
    appdata_quarantine_roots(locations)
        .into_iter()
        .find(|root| is_within(root, path))
}

/// Читает манифесты обоих поколений карантина: текущего и старого корня `C:\`.
fn read_appdata_manifests(
    locations: &SystemLocations,
) -> Vec<(PathBuf, AppDataQuarantineManifest)> {
    let mut manifests = Vec::new();
    for root in appdata_quarantine_roots(locations) {
        let path = root.join("last_quarantine.json");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<AppDataQuarantineManifest>(&text) else {
            continue;
        };
        if manifests.iter().any(|(existing, _)| existing == &path) {
            continue;
        }
        manifests.push((path, manifest));
    }
    manifests
}

fn read_appdata_manifest(
    locations: &SystemLocations,
) -> Option<(PathBuf, AppDataQuarantineManifest)> {
    read_appdata_manifests(locations).into_iter().next()
}

/// `path` — прямой дочерний каталог `%LOCALAPPDATA%` или `%APPDATA%`.
fn appdata_scope_for(locations: &SystemLocations, path: &Path) -> Option<AppDataScope> {
    let parent = path.parent()?;
    let key = normalized_key(parent);
    if key == normalized_key(&locations.local_app_data) {
        Some(AppDataScope::Local)
    } else if key == normalized_key(&locations.roaming_app_data) {
        Some(AppDataScope::Roaming)
    } else {
        None
    }
}

fn appdata_root_for(locations: &SystemLocations, scope: AppDataScope) -> &Path {
    match scope {
        AppDataScope::Local => &locations.local_app_data,
        AppDataScope::Roaming => &locations.roaming_app_data,
    }
}

/// Дата и время в UTC в формате имени пакета и ISO-подобной метки манифеста.
fn utc_stamp(now: SystemTime) -> (String, String) {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    (
        format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}"),
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"),
    )
}

/// Преобразование числа дней от 1970-01-01 в гражданскую дату (UTC).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

fn create_unique_batch_dir(root: &Path, base: &str) -> io::Result<(PathBuf, String)> {
    fs::create_dir_all(root)?;
    let mut suffix = 1_u32;
    loop {
        let name = if suffix == 1 {
            base.to_string()
        } else {
            format!("{base}_{suffix}")
        };
        let dir = root.join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((dir, name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                suffix = suffix.saturating_add(1);
            }
            Err(error) => return Err(error),
        }
    }
}

fn write_appdata_manifest(path: &Path, manifest: &AppDataQuarantineManifest) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(manifest).map_err(io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, json)?;
    if fs::rename(&temp, path).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(path);
    fs::rename(&temp, path)
}

/// Рекурсивное копирование без перехода по ссылкам (только для переноса
/// между томами, когда `rename` возвращает ошибку смены тома).
fn copy_dir_tree(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reparse-точка внутри переносимой папки",
            ));
        }
        if file_type.is_dir() {
            copy_dir_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Переносит каталог: обычный `rename`, а при смене тома — безопасное
/// копирование с последующим удалением исходника. Блокировки и ошибки
/// возвращаются вызывающей стороне и никогда не приводят к потере данных.
fn move_directory(source: &Path, destination: &Path) -> io::Result<()> {
    // Карантин и откат не должны упираться в Read-Only у папки или вложений.
    clear_readonly_tree(source);
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(17 | 18)) => {
            if let Err(error) = copy_dir_tree(source, destination) {
                let _ = fs::remove_dir_all(destination);
                return Err(error);
            }
            fs::remove_dir_all(source)
        }
        Err(error) => Err(error),
    }
}

fn prune_empty_dirs(start: &Path, stop: &Path) {
    let mut current = Some(start);
    while let Some(dir) = current {
        if !is_within(stop, dir) || fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

fn validate_appdata_quarantine_source(
    locations: &SystemLocations,
    path: &Path,
    installed: &[String],
    cancel: &AtomicBool,
) -> Result<AppDataScope, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("операция отменена".to_string());
    }
    let scope = appdata_scope_for(locations, path)
        .ok_or_else(|| "папка не является прямым потомком %LOCALAPPDATA%/%APPDATA%".to_string())?;
    if !path.is_absolute() {
        return Err("путь не абсолютный".to_string());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "недопустимое имя папки".to_string())?;
    if !is_orphan_dir_name_candidate(name) {
        return Err("папка входит в защищённый белый список".to_string());
    }
    if installed_name_conflicts(name, installed) {
        return Err("имя совпадает с установленной программой".to_string());
    }
    let meta = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !meta.is_dir() || is_reparse_meta(&meta) {
        return Err("папка отсутствует или является reparse-точкой".to_string());
    }
    if has_install_markers(path, cancel) {
        return Err("в папке есть признаки установленного приложения".to_string());
    }
    Ok(scope)
}

/// Переносит явно выбранные папки в карантин
/// `%LOCALAPPDATA%\VOID_CLEANER\_VOID_APPDATA_QUARANTINE\<YYYYMMDD_HHMMSS>\<Local|Roaming>\<Имя>`.
/// Перед каждым переносом повторно проверяются путь, белый список, маркеры
/// установки и неизменность снимка (размер, число файлов, mtime). После
/// каждого успешного переноса обновляется JSON-манифест отката. Папки
/// никогда не удаляются безвозвратно; заблокированные пропускаются.
pub fn quarantine_appdata_folders(
    locations: &SystemLocations,
    requests: &[AppDataQuarantineRequest],
    cancel: Arc<AtomicBool>,
) -> AppDataQuarantineReport {
    quarantine_appdata_folders_with_progress(locations, requests, cancel, &mut |_, _, _, _| {})
}

/// То же, что [`quarantine_appdata_folders`], но с обратным вызовом прогресса:
/// `(начато переносов, уже перенесено, всего выбрано, имя текущей папки)`.
pub fn quarantine_appdata_folders_with_progress(
    locations: &SystemLocations,
    requests: &[AppDataQuarantineRequest],
    cancel: Arc<AtomicBool>,
    progress: &mut dyn FnMut(usize, usize, usize, &str),
) -> AppDataQuarantineReport {
    let mut report = AppDataQuarantineReport::default();
    let quarantine_root = appdata_quarantine_root(locations);
    let manifest_path = appdata_manifest_path(locations);
    let installed = installed_program_names();
    let (stamp, created_utc) = utc_stamp(SystemTime::now());
    let mut batch_name = String::new();
    let mut batch_dir: Option<PathBuf> = None;
    let mut entries: Vec<AppDataQuarantineEntry> = Vec::new();
    let total = requests.len();

    for (index, request) in requests.iter().enumerate() {
        let current_name = request
            .path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        progress(index, report.moved, total, &current_name);
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let path = &request.path;
        let scope = match validate_appdata_quarantine_source(locations, path, &installed, &cancel) {
            Ok(scope) => scope,
            Err(message) => {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!("{}: {message}", path.display()));
                continue;
            }
        };
        let Ok(meta) = fs::symlink_metadata(path) else {
            report.skipped = report.skipped.saturating_add(1);
            report.errors.push(format!(
                "{}: папка исчезла после сканирования",
                path.display()
            ));
            continue;
        };
        let Some(summary) = summarize_dir(path, &cancel, None) else {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            report.skipped = report.skipped.saturating_add(1);
            report
                .errors
                .push(format!("{}: не удалось пересчитать папку", path.display()));
            continue;
        };
        let last_activity = summary.last_activity.or(meta.modified().ok());
        if summary.bytes != request.bytes
            || summary.files != request.files
            || last_activity != request.last_activity
        {
            report.skipped = report.skipped.saturating_add(1);
            report.errors.push(format!(
                "{}: содержимое изменилось после сканирования — пропущено",
                path.display()
            ));
            continue;
        }
        if batch_dir.is_none() {
            match create_unique_batch_dir(&quarantine_root, &stamp) {
                Ok((dir, name)) => {
                    batch_dir = Some(dir);
                    batch_name = name;
                }
                Err(error) => {
                    report.skipped = report.skipped.saturating_add(1);
                    report.errors.push(format!(
                        "не удалось создать карантин {}: {error}",
                        quarantine_root.display()
                    ));
                    break;
                }
            }
        }
        let Some(directory) = batch_dir.as_ref() else {
            continue;
        };
        let Some(folder_name) = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
        else {
            report.skipped = report.skipped.saturating_add(1);
            report
                .errors
                .push(format!("{}: недопустимое имя папки", path.display()));
            continue;
        };
        let destination = directory.join(scope.label()).join(&folder_name);
        if let Some(parent) = destination.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!(
                    "{}: не удалось создать каталог карантина: {error}",
                    path.display()
                ));
                continue;
            }
        }
        if destination.exists() {
            report.skipped = report.skipped.saturating_add(1);
            report.errors.push(format!(
                "{}: папка с таким именем уже есть в карантине",
                path.display()
            ));
            continue;
        }
        match move_directory(path, &destination) {
            Ok(()) => {
                entries.push(AppDataQuarantineEntry {
                    original_path: path.to_string_lossy().to_string(),
                    quarantine_path: destination.to_string_lossy().to_string(),
                    scope,
                    folder_name,
                    bytes: request.bytes,
                    files: request.files,
                });
                let manifest = AppDataQuarantineManifest {
                    version: 1,
                    created_utc: created_utc.clone(),
                    batch: batch_name.clone(),
                    entries: entries.clone(),
                };
                if let Err(error) = write_appdata_manifest(&manifest_path, &manifest) {
                    entries.pop();
                    let _ = move_directory(&destination, path);
                    report.skipped = report.skipped.saturating_add(1);
                    report.errors.push(format!(
                        "{}: перенос отменён — не удалось записать манифест отката: {error}",
                        path.display()
                    ));
                    continue;
                }
                report.moved = report.moved.saturating_add(1);
                report.bytes = report.bytes.saturating_add(request.bytes);
                report.files = report.files.saturating_add(request.files);
                report.moved_paths.push(path.clone());
            }
            Err(error) => {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!(
                    "{}: не удалось перенести ({error})",
                    path.display()
                ));
            }
        }
    }

    if report.moved > 0 {
        report.batch = Some(batch_name);
        report.manifest_path = Some(manifest_path);
    } else if let Some(directory) = batch_dir {
        let _ = fs::remove_dir_all(&directory);
    }
    progress(total, report.moved, total, "");
    report
}

/// Есть ли в последнем манифесте папки, которые можно вернуть на место.
pub fn appdata_quarantine_available(locations: &SystemLocations) -> bool {
    let Some((_, manifest)) = read_appdata_manifest(locations) else {
        return false;
    };
    manifest.entries.iter().any(|entry| {
        let quarantine_path = PathBuf::from(&entry.quarantine_path);
        let original_path = PathBuf::from(&entry.original_path);
        quarantine_root_containing(locations, &quarantine_path).is_some()
            && fs::symlink_metadata(&quarantine_path)
                .is_ok_and(|meta| meta.is_dir() && !is_reparse_meta(&meta))
            && !original_path.exists()
    })
}

/// 1-click Undo: возвращает последний пакет из карантина на исходные места
/// `%LOCALAPPDATA%`/`%APPDATA%`, не перезаписывая существующие папки. Пустые
/// подкаталоги карантина удаляются, оставшиеся записи сохраняются в манифесте.
pub fn undo_last_appdata_quarantine(locations: &SystemLocations) -> AppDataUndoReport {
    let mut report = AppDataUndoReport::default();
    let Some((manifest_path, mut manifest)) = read_appdata_manifest(locations) else {
        report
            .errors
            .push("манифест последнего карантина не найден".to_string());
        return report;
    };
    let mut remaining: Vec<AppDataQuarantineEntry> = Vec::new();
    for entry in manifest.entries.clone() {
        let root = appdata_root_for(locations, entry.scope);
        let original = PathBuf::from(&entry.original_path);
        let quarantine_path = PathBuf::from(&entry.quarantine_path);
        let original_parent_ok = original
            .parent()
            .is_some_and(|parent| normalized_key(parent) == normalized_key(root));
        let original_name_ok = original
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == entry.folder_name);
        let quarantine_root = quarantine_root_containing(locations, &quarantine_path);
        let quarantine_ok = quarantine_root.is_some_and(|root| {
            fs::symlink_metadata(&quarantine_path)
                .is_ok_and(|meta| meta.is_dir() && !is_reparse_meta(&meta))
                && is_within(&root, &quarantine_path)
        });
        if !original_parent_ok || !original_name_ok || !quarantine_ok {
            report.skipped = report.skipped.saturating_add(1);
            report.errors.push(format!(
                "{}: запись манифеста некорректна или папка карантина отсутствует",
                original.display()
            ));
            remaining.push(entry);
            continue;
        }
        if original.exists() {
            report.skipped = report.skipped.saturating_add(1);
            report.errors.push(format!(
                "{}: исходная папка уже существует — восстановление пропущено",
                original.display()
            ));
            remaining.push(entry);
            continue;
        }
        if let Some(parent) = original.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!(
                    "{}: не удалось создать исходный каталог: {error}",
                    original.display()
                ));
                remaining.push(entry);
                continue;
            }
        }
        match move_directory(&quarantine_path, &original) {
            Ok(()) => {
                report.restored = report.restored.saturating_add(1);
                report.restored_bytes = report.restored_bytes.saturating_add(entry.bytes);
                if let (Some(parent), Some(root)) = (
                    quarantine_path.parent(),
                    quarantine_root_containing(locations, &quarantine_path),
                ) {
                    prune_empty_dirs(parent, &root);
                }
            }
            Err(error) => {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!(
                    "{}: не удалось восстановить ({error})",
                    original.display()
                ));
                remaining.push(entry);
            }
        }
    }
    report.remaining = remaining.len();
    if remaining.is_empty() {
        let _ = fs::remove_file(&manifest_path);
        if let Some(root) = manifest_path.parent() {
            let _ = fs::remove_dir(root);
            if root
                .file_name()
                .is_some_and(|name| name.to_string_lossy() == APPDATA_QUARANTINE_PARENT_DIR)
            {
                if let Some(parent) = root.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
    } else {
        manifest.entries = remaining;
        let _ = write_appdata_manifest(&manifest_path, &manifest);
    }
    report
}

/// Сводка фактически присутствующих записей карантина (текущего и старого).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppDataQuarantineStats {
    pub folders: usize,
    pub bytes: u64,
}

/// Возвращает корень карантина, если запись указывает на существующую
/// неповреждённую папку карантина.
fn appdata_quarantine_entry_root(
    locations: &SystemLocations,
    quarantine_path: &Path,
) -> Option<PathBuf> {
    let root = quarantine_root_containing(locations, quarantine_path)?;
    fs::symlink_metadata(quarantine_path)
        .ok()
        .filter(|meta| meta.is_dir() && !is_reparse_meta(meta))
        .map(|_| root)
}

/// Количество папок и суммарный объём в карантине для кнопки очистки.
pub fn appdata_quarantine_stats(locations: &SystemLocations) -> AppDataQuarantineStats {
    let mut stats = AppDataQuarantineStats::default();
    for (_, manifest) in read_appdata_manifests(locations) {
        for entry in manifest.entries {
            if appdata_quarantine_entry_root(locations, Path::new(&entry.quarantine_path)).is_some()
            {
                stats.folders = stats.folders.saturating_add(1);
                stats.bytes = stats.bytes.saturating_add(entry.bytes);
            }
        }
    }
    stats
}

/// Итог безопасной отправки содержимого карантина в корзину Windows.
#[derive(Debug, Clone, Default)]
pub struct AppDataQuarantineCleanReport {
    pub trashed: usize,
    pub bytes: u64,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Отправляет папки из манифестов карантина в корзину Windows (`FOF_ALLOWUNDO`),
/// никогда не удаляя их безвозвратно. Записи об успешно удалённых папках
/// убираются из манифеста, чтобы Undo не ссылался на несуществующие пути.
pub fn clean_appdata_quarantine(locations: &SystemLocations) -> AppDataQuarantineCleanReport {
    let mut report = AppDataQuarantineCleanReport::default();
    for (manifest_path, mut manifest) in read_appdata_manifests(locations) {
        let mut remaining: Vec<AppDataQuarantineEntry> = Vec::new();
        for entry in manifest.entries.clone() {
            let quarantine_path = PathBuf::from(&entry.quarantine_path);
            let Some(root) = appdata_quarantine_entry_root(locations, &quarantine_path) else {
                report.skipped = report.skipped.saturating_add(1);
                report.errors.push(format!(
                    "{}: папка карантина отсутствует или недоступна",
                    quarantine_path.display()
                ));
                remaining.push(entry);
                continue;
            };
            match recycle_quarantine_folder(&quarantine_path) {
                Ok(()) => {
                    report.trashed = report.trashed.saturating_add(1);
                    report.bytes = report.bytes.saturating_add(entry.bytes);
                    if let Some(parent) = quarantine_path.parent() {
                        prune_empty_dirs(parent, &root);
                    }
                }
                Err(error) => {
                    report.skipped = report.skipped.saturating_add(1);
                    report.errors.push(format!(
                        "{}: не удалось отправить в корзину: {error}",
                        quarantine_path.display()
                    ));
                    remaining.push(entry);
                }
            }
        }
        if remaining.is_empty() {
            let _ = fs::remove_file(&manifest_path);
            if let Some(root) = manifest_path.parent() {
                let _ = fs::remove_dir(root);
                if root
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy() == APPDATA_QUARANTINE_PARENT_DIR)
                {
                    if let Some(parent) = root.parent() {
                        let _ = fs::remove_dir(parent);
                    }
                }
            }
        } else {
            manifest.entries = remaining;
            let _ = write_appdata_manifest(&manifest_path, &manifest);
        }
    }
    report
}

/// Убирает расширенный префикс `\\?\`/`\\?\UNC\`, непригодный для оболочки.
fn strip_windows_extended_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn recycle_quarantine_folder(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };

    // FOF_ALLOWUNDO не снимает Read-Only: очищаем дерево заранее.
    clear_readonly_tree(path);
    let clean = strip_windows_extended_prefix(path);
    let mut wide: Vec<u16> = clean.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err("путь содержит недопустимый нулевой символ".to_string());
    }
    // Список путей для SHFileOperationW завершается двумя нулями.
    wide.push(0);
    wide.push(0);
    let mut operation: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    operation.wFunc = FO_DELETE;
    operation.pFrom = wide.as_ptr();
    operation.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    // SAFETY: структура инициализирована, список путей нуль-терминирован и
    // живёт до завершения вызова; SHFileOperationW не удаляет безвозвратно
    // благодаря FOF_ALLOWUNDO.
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result == 0 {
        Ok(())
    } else {
        Err(format!("SHFileOperationW вернул код {result}"))
    }
}

#[cfg(not(windows))]
fn recycle_quarantine_folder(_path: &Path) -> Result<(), String> {
    Err("корзина Windows доступна только на Windows".to_string())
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
            remember_entry_attributes(path);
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
    let _ = crate::removal::clear_readonly_for_removal(path);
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
        let _ = crate::removal::clear_readonly_for_removal(path);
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
        let _ = crate::removal::clear_readonly_for_removal(directory);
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

    /// База для тестовых деревьев. На GitHub Actions Windows `%TEMP%` —
    /// это `...\AppData\Local\Temp`, то есть защищённый `AppData`-корень.
    /// В таком случае используем подпапку `target` рабочего дерева: она
    /// находится вне профиля пользователя и не попадает под dev-root guard.
    fn test_base() -> PathBuf {
        let system_temp = std::env::temp_dir();
        if is_protected_dev_root(&system_temp) {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("vd_test_tmp")
        } else {
            system_temp
        }
    }

    fn temp_tree(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos());
        let root = test_base().join(format!("vd_dev_{tag}_{}_{}", std::process::id(), stamp));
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
            wer_report_dirs: Vec::new(),
            delivery_optimization_dirs: Vec::new(),
            old_windows_log_dirs: Vec::new(),
            installer_cache_dirs: Vec::new(),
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
        // WER-архивы и очередь принадлежат только категории `WerReports`,
        // поэтому в `ErrorDumps` остаётся лишь каталог CrashDumps.
        assert_eq!(locations.folders(SystemCategory::ErrorDumps).len(), 1);
        let error_dumps = locations.folders(SystemCategory::ErrorDumps);
        let wer_reports = locations.folders(SystemCategory::WerReports);
        assert!(
            error_dumps
                .iter()
                .all(|path| !wer_reports.iter().any(|wer| is_same_or_within(wer, path))),
            "каталоги WER не должны дублироваться в ErrorDumps"
        );
        assert_eq!(locations.folders(SystemCategory::WindowsUpdate).len(), 1);
        assert_eq!(locations.folders(SystemCategory::RecycleBin).len(), 1);
        assert_eq!(wer_reports.len(), 4);
        assert!(wer_reports.iter().any(|p| {
            normalized_key(p).ends_with("localappdata\\microsoft\\windows\\wer\\reportarchive")
                || normalized_key(p).ends_with("microsoft\\windows\\wer\\reportarchive")
        }));
        assert!(
            wer_reports
                .iter()
                .any(|p| normalized_key(p).ends_with("wer\\reportqueue"))
        );
        let delivery = locations.folders(SystemCategory::DeliveryOptimization);
        assert_eq!(delivery.len(), 1);
        assert!(normalized_key(&delivery[0]).ends_with("deliveryoptimization\\cache"));
        let old_logs = locations.folders(SystemCategory::OldWindowsLogs);
        assert_eq!(old_logs.len(), 2);
        assert!(
            old_logs
                .iter()
                .any(|p| normalized_key(p).ends_with("logs\\cbs"))
        );
        assert!(
            old_logs
                .iter()
                .any(|p| normalized_key(p).ends_with("panther"))
        );
        let installers = locations.folders(SystemCategory::InstallerCaches);
        assert_eq!(installers.len(), 2);
        assert!(
            installers
                .iter()
                .any(|p| normalized_key(p).ends_with("squirreltemp"))
        );
        assert!(
            installers
                .iter()
                .any(|p| normalized_key(p).ends_with("package cache"))
        );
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
            SystemCategory::WerReports,
            SystemCategory::DeliveryOptimization,
            SystemCategory::OldWindowsLogs,
            SystemCategory::InstallerCaches,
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
            wer_report_dirs: Vec::new(),
            delivery_optimization_dirs: Vec::new(),
            old_windows_log_dirs: Vec::new(),
            installer_cache_dirs: Vec::new(),
            local_app_data: root.join("local"),
            roaming_app_data: root.join("roaming"),
            program_data: root.join("program_data"),
            dev_roots: Vec::new(),
        };
        let mut selected = [false; 11];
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
        assert_eq!(SystemCategory::ALL.len(), SystemCategory::COUNT);
        assert_eq!(SystemCategory::COUNT, 17);
        for (position, category) in SystemCategory::ALL.iter().enumerate() {
            assert_eq!(category.index(), position);
        }
        assert!(!SystemCategory::DevCaches.default_selected());
        assert!(!SystemCategory::GpuInstallers.default_selected());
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
        assert!(!SystemCategory::Hibernation.default_selected());
        assert!(!SystemCategory::ComponentStore.default_selected());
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
            wer_report_dirs: Vec::new(),
            delivery_optimization_dirs: Vec::new(),
            old_windows_log_dirs: Vec::new(),
            installer_cache_dirs: Vec::new(),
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
        let mut selected = [false; 11];
        selected[SystemCategory::DevCaches.index()] = true;
        let report = clean_selected(&locations, &selected);
        assert_eq!(report.freed_files, 0);
        assert!(old.join("blob.bin").exists());
        assert!(old_roaming.join("blob.bin").exists());
        assert!(installed.join("data.bin").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn appdata_scan_is_conservative_and_reports_scope() {
        let base = temp_tree("appdata_scan");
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

        let locations = dev_test_locations(&base, Vec::new());
        let options = AppDataScanOptions {
            include_local: true,
            include_roaming: true,
            min_age_days: 30,
        };
        let scan = scan_appdata_orphans(
            &locations,
            &options,
            Arc::new(AtomicBool::new(false)),
            &mut |_, _| {},
        );
        let names: Vec<String> = scan
            .folders
            .iter()
            .map(|folder| {
                folder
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
        let found_local = scan
            .folders
            .iter()
            .find(|folder| folder.path == old)
            .expect("local orphan");
        assert_eq!(found_local.scope, AppDataScope::Local);
        assert!(found_local.age_days >= 30);
        let found_roaming = scan
            .folders
            .iter()
            .find(|folder| folder.path == old_roaming)
            .expect("roaming orphan");
        assert_eq!(found_roaming.scope, AppDataScope::Roaming);
        assert!(scan.skipped_protected >= 1);
        assert!(scan.skipped_installed >= 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn appdata_quarantine_and_undo_roundtrip() {
        let base = temp_tree("appdata_quarantine");
        let local = base.join("local");
        fs::create_dir_all(&local).expect("create local");
        let old_time = SystemTime::now() - Duration::from_secs(240 * 24 * 60 * 60);
        let folder = local.join("OldVendorData");
        write_bytes(&folder.join("nested").join("blob.bin"), 64);
        age_file(&folder.join("nested").join("blob.bin"), old_time);

        let mut locations = dev_test_locations(&base, Vec::new());
        locations.system_drive = base.join("sys");
        let scan = scan_appdata_orphans(
            &locations,
            &AppDataScanOptions::default(),
            Arc::new(AtomicBool::new(false)),
            &mut |_, _| {},
        );
        let orphan = scan
            .folders
            .iter()
            .find(|candidate| candidate.path == folder)
            .expect("orphan candidate");
        let request = AppDataQuarantineRequest::from(orphan);
        let report = quarantine_appdata_folders(
            &locations,
            std::slice::from_ref(&request),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(report.moved, 1);
        assert!(!folder.exists());
        let quarantine_root = appdata_quarantine_root(&locations);
        let manifest_path = quarantine_root.join("last_quarantine.json");
        assert!(manifest_path.is_file());
        assert!(report.manifest_path.is_some());
        assert!(appdata_quarantine_available(&locations));
        let manifest: AppDataQuarantineManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let entry = manifest.entries.first().expect("manifest entry");
        let moved_path = PathBuf::from(&entry.quarantine_path);
        assert!(moved_path.is_dir());
        assert!(is_within(&quarantine_root, &moved_path));
        assert!(entry.quarantine_path.contains("Local"));

        let undo = undo_last_appdata_quarantine(&locations);
        assert_eq!(undo.restored, 1);
        assert_eq!(undo.remaining, 0);
        assert!(folder.join("nested").join("blob.bin").is_file());
        assert!(!moved_path.exists());
        assert!(!manifest_path.exists());
        assert!(!quarantine_root.exists());
        assert!(!appdata_quarantine_available(&locations));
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

        let mut selected = [false; 11];
        selected[SystemCategory::DevCaches.index()] = true;

        // По умолчанию (без поштучной отметки) каталог сборки не трогается.
        let _ = clean_selected(&locations, &selected);
        assert!(node_modules.join("a.js").exists());

        // Отметка без выбранной категории игнорируется.
        let none = [false; 11];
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

    #[test]
    fn new_safe_categories_are_enabled_and_marked_safe() {
        for category in [
            SystemCategory::WerReports,
            SystemCategory::DeliveryOptimization,
            SystemCategory::OldWindowsLogs,
            SystemCategory::InstallerCaches,
        ] {
            assert!(category.default_selected(), "{category:?}");
            assert!(category.safety().starts_with("Безопасно"), "{category:?}");
            assert_eq!(
                category.index(),
                SystemCategory::ALL
                    .iter()
                    .position(|item| *item == category)
                    .expect("category must be in ALL")
            );
        }
        // Прежняя небезопасная категория, кэш обновлений и установщики GPU
        // остаются выключены по умолчанию.
        assert!(!SystemCategory::DevCaches.default_selected());
        assert!(!SystemCategory::WindowsUpdate.default_selected());
        assert!(!SystemCategory::GpuInstallers.default_selected());
    }

    #[test]
    fn old_logs_and_installer_filters_are_strict() {
        let allowed = |name: &str| name_allowed(SystemCategory::OldWindowsLogs, name.as_ref());
        assert!(allowed("CBS.log"));
        assert!(allowed("archive.cab"));
        assert!(allowed("setup.LOG"));
        assert!(!allowed("active.log.tmp"));
        assert!(!allowed("notes.txt"));
        assert!(!allowed("CBS.log.old"));

        let gpu_root = Path::new("C:\\NVIDIA");
        assert!(!gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("notes.txt")
        ));
        assert!(!gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("UserBackup").join("notes.txt")
        ));
        assert!(gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("DisplayDriver").join("setup.exe")
        ));
        assert!(gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("DisplayDriver").join("readme.dat")
        ));
        assert!(gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("NVI2").join("payload.bin")
        ));
        assert!(gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("driver.msi")
        ));
        assert!(gpu_installer_relative_allowed(
            gpu_root,
            &gpu_root.join("UserBackup").join("driver.cab")
        ));

        let package_cache = Path::new("C:\\Users\\User\\AppData\\Local\\Package Cache");
        assert!(installer_cache_name_allowed(
            package_cache,
            OsStr::new("install.log")
        ));
        assert!(installer_cache_name_allowed(
            package_cache,
            OsStr::new("temp.tmp")
        ));
        assert!(installer_cache_name_allowed(
            package_cache,
            OsStr::new("trace.etl")
        ));
        assert!(!installer_cache_name_allowed(
            package_cache,
            OsStr::new("registered.msi")
        ));
        assert!(!installer_cache_name_allowed(
            package_cache,
            OsStr::new("payload.cab")
        ));
        let squirrel = Path::new("C:\\Users\\User\\AppData\\Local\\SquirrelTemp");
        assert!(installer_cache_name_allowed(
            squirrel,
            OsStr::new("app.nupkg")
        ));
        assert!(installer_cache_name_allowed(
            squirrel,
            OsStr::new("Update.exe")
        ));
    }

    #[test]
    fn new_safe_categories_scan_and_clean_only_whitelisted_files() {
        let base = temp_tree("new_safe");
        let mut locations = dev_test_locations(&base, Vec::new());
        let wer_root = base.join("wer");
        let old_logs = base.join("cbs");
        let panther = base.join("panther");
        let delivery = base.join("delivery_cache");
        let squirrel = base.join("SquirrelTemp");
        let package_cache = base.join("Package Cache");
        locations.wer_report_dirs = vec![wer_root.clone()];
        locations.delivery_optimization_dirs = vec![delivery.clone()];
        locations.old_windows_log_dirs = vec![old_logs.clone(), panther.clone()];
        locations.installer_cache_dirs = vec![squirrel.clone(), package_cache.clone()];

        let wer_report = wer_root.join("ReportArchive").join("report.wer");
        let browser_cache = wer_root
            .join("Google")
            .join("Chrome")
            .join("User Data")
            .join("Default")
            .join("Cache")
            .join("data_0");
        let old_log = old_logs.join("CBS.log");
        let old_cab = panther.join("setup.cab");
        let other_file = panther.join("notes.txt");
        let delivery_file = delivery.join("chunk.bin");
        let squirrel_file = squirrel.join("app.nupkg");
        let package_log = package_cache.join("install.log");
        let package_msi = package_cache.join("registered.msi");
        let package_cab = package_cache.join("payload.cab");

        for path in [
            &wer_report,
            &browser_cache,
            &old_log,
            &old_cab,
            &other_file,
            &delivery_file,
            &squirrel_file,
            &package_log,
            &package_msi,
            &package_cab,
        ] {
            write_bytes(path, 16);
        }

        let scan = scan_system_with_cancel(&locations, Arc::new(AtomicBool::new(false)));
        assert_eq!(scan.category(SystemCategory::WerReports).files, 1);
        assert_eq!(scan.category(SystemCategory::DeliveryOptimization).files, 1);
        assert_eq!(scan.category(SystemCategory::OldWindowsLogs).files, 2);
        assert_eq!(scan.category(SystemCategory::InstallerCaches).files, 2);

        let mut selected = [false; 11];
        for category in [
            SystemCategory::WerReports,
            SystemCategory::DeliveryOptimization,
            SystemCategory::OldWindowsLogs,
            SystemCategory::InstallerCaches,
        ] {
            selected[category.index()] = true;
        }
        let report = clean_selected(&locations, &selected);
        assert_eq!(report.freed_files, 6);
        assert_eq!(report.skipped_protected, 1);
        for removed in [
            &wer_report,
            &old_log,
            &old_cab,
            &delivery_file,
            &squirrel_file,
            &package_log,
        ] {
            assert!(
                !removed.exists(),
                "должен быть удалён {}",
                removed.display()
            );
        }
        for kept in [&browser_cache, &other_file, &package_msi, &package_cab] {
            assert!(kept.exists(), "должен остаться {}", kept.display());
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wer_report_is_counted_once_when_categories_overlap() {
        let base = temp_tree("wer_dedup");
        let wer_root = base.join("wer");
        let report = wer_root.join("ReportArchive").join("report.wer");
        write_bytes(&report, 1024);
        let mut locations = dev_test_locations(&base, Vec::new());
        locations.system_drive = base.join("sys");
        locations.wer_dirs = vec![wer_root.clone()];
        locations.wer_report_dirs = vec![wer_root];

        let scan = scan_system_with_cancel(&locations, Arc::new(AtomicBool::new(false)));
        assert_eq!(scan.category(SystemCategory::ErrorDumps).files, 0);
        assert_eq!(scan.category(SystemCategory::WerReports).files, 1);
        assert_eq!(scan.category(SystemCategory::WerReports).bytes, 1024);
        assert_eq!(scan.total_files(), 1);
        assert_eq!(scan.total_bytes(), 1024);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn new_cache_categories_scan_only_their_whitelisted_roots() {
        let base = temp_tree("new_cache_categories");
        let mut locations = dev_test_locations(&base, Vec::new());
        let system = base.join("sys");
        locations.system_drive = system.clone();
        locations.temp_dirs = Vec::new();

        let nvidia = system
            .join("NVIDIA")
            .join("DisplayDriver")
            .join("setup.exe");
        let amd = system.join("AMD").join("setup.exe");
        let nvidia_notes = system.join("NVIDIA").join("notes.txt");
        let amd_notes = system.join("AMD").join("notes.txt");
        let steam_http = locations
            .local_app_data
            .join("Steam")
            .join("appcache")
            .join("httpcache")
            .join("data_0");
        let steam_depot = locations
            .local_app_data
            .join("Steam")
            .join("depotcache")
            .join("depot.bin");
        let steam_game = locations
            .local_app_data
            .join("Steam")
            .join("steamapps")
            .join("common")
            .join("game.pak");
        let steam_save = locations
            .local_app_data
            .join("Steam")
            .join("userdata")
            .join("123")
            .join("save.dat");
        let epic = locations
            .local_app_data
            .join("EpicGamesLauncher")
            .join("Saved")
            .join("webcache")
            .join("cache.bin");
        let epic_versioned = locations
            .local_app_data
            .join("EpicGamesLauncher")
            .join("Saved")
            .join("webcache_456")
            .join("cache2.bin");

        let telegram = locations
            .roaming_app_data
            .join("Telegram Desktop")
            .join("tdata")
            .join("user_data");
        let telegram_cache = telegram.join("cache").join("media_0");
        let telegram_media = telegram.join("media_cache").join("media_1");
        let telegram_keys = locations
            .roaming_app_data
            .join("Telegram Desktop")
            .join("tdata")
            .join("key_datas")
            .join("key");
        let discord = locations.roaming_app_data.join("discord");
        let discord_cache = discord.join("Cache").join("Cache_Data").join("data_0");
        let discord_code = discord.join("Code Cache").join("js").join("index");
        let discord_gpu = discord.join("GPUCache").join("data_1");
        let discord_login = discord.join("Local Storage").join("leveldb").join("token");

        let explorer = locations
            .local_app_data
            .join("Microsoft")
            .join("Windows")
            .join("Explorer");
        let icon_old = explorer.join("iconcache_48.db");
        let icon_new = explorer.join("iconcache_256.db");
        let prefetch = system.join("Windows").join("Prefetch");
        let prefetch_old = prefetch.join("ntoskrnl.pf");
        let prefetch_new = prefetch.join("fresh.pf");

        let now = SystemTime::now();
        let old = now - Duration::from_secs(40 * 24 * 60 * 60);
        let recent = now - Duration::from_secs(24 * 60 * 60);
        for (path, age) in [
            (&nvidia, None),
            (&amd, None),
            (&nvidia_notes, None),
            (&amd_notes, None),
            (&steam_http, None),
            (&steam_depot, None),
            (&steam_game, None),
            (&steam_save, None),
            (&epic, None),
            (&epic_versioned, None),
            (&telegram_cache, None),
            (&telegram_media, None),
            (&telegram_keys, None),
            (&discord_cache, None),
            (&discord_code, None),
            (&discord_gpu, None),
            (&discord_login, None),
            (&icon_old, Some(old)),
            (&icon_new, Some(recent)),
            (&prefetch_old, Some(old)),
            (&prefetch_new, Some(recent)),
        ] {
            write_bytes(path, 16);
            if let Some(when) = age {
                age_file(path, when);
            }
        }

        let scan = scan_system_with_options(
            &locations,
            Arc::new(AtomicBool::new(false)),
            &SystemScanOptions {
                detect_windows_old: true,
                ..SystemScanOptions::default()
            },
        );
        assert_eq!(scan.category(SystemCategory::GpuInstallers).files, 2);
        assert_eq!(scan.category(SystemCategory::LauncherCache).files, 4);
        assert_eq!(scan.category(SystemCategory::MessengerCache).files, 5);
        assert_eq!(scan.category(SystemCategory::IconPrefetch).files, 2);

        // Ни игры Steam, ни ключи Telegram, ни Local Storage Discord не
        // попадают в списки очистки.
        for folder in locations.folders(SystemCategory::LauncherCache) {
            assert!(
                !normalized_key(&folder).contains("steamapps")
                    && !normalized_key(&folder).contains("userdata")
            );
        }
        for folder in locations.folders(SystemCategory::MessengerCache) {
            let key = normalized_key(&folder);
            assert!(!key.ends_with("\\tdata"));
            assert!(!key.contains("local storage"));
        }
        assert!(
            !locations
                .folders(SystemCategory::LauncherCache)
                .contains(&locations.local_app_data.join("Steam"))
        );

        let mut selected = [false; SystemCategory::COUNT];
        for category in [
            SystemCategory::GpuInstallers,
            SystemCategory::LauncherCache,
            SystemCategory::MessengerCache,
            SystemCategory::IconPrefetch,
        ] {
            selected[category.index()] = true;
        }
        let report = clean_selected(&locations, &selected);
        assert_eq!(report.freed_files, 13);
        for removed in [
            &nvidia,
            &amd,
            &steam_http,
            &steam_depot,
            &epic,
            &epic_versioned,
            &telegram_cache,
            &telegram_media,
            &discord_cache,
            &discord_code,
            &discord_gpu,
            &icon_old,
            &prefetch_old,
        ] {
            assert!(
                !removed.exists(),
                "должен быть удалён {}",
                removed.display()
            );
        }
        for kept in [
            &nvidia_notes,
            &amd_notes,
            &steam_game,
            &steam_save,
            &telegram_keys,
            &discord_login,
            &icon_new,
            &prefetch_new,
        ] {
            assert!(kept.exists(), "должен остаться {}", kept.display());
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn age_filter_and_user_exclusions_limit_temp_cleanup() {
        let base = temp_tree("age_exclusions");
        let mut locations = dev_test_locations(&base, Vec::new());
        let temp = base.join("temp");
        locations.temp_dirs = vec![temp.clone()];
        let old = temp.join("old.tmp");
        let excluded = temp.join("excluded.tmp");
        let unchecked = temp.join("unchecked.tmp");
        let fresh = temp.join("fresh.tmp");
        for path in [&old, &excluded, &unchecked, &fresh] {
            write_bytes(path, 10);
        }
        age_file(
            &old,
            SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60),
        );
        age_file(
            &excluded,
            SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60),
        );
        age_file(
            &unchecked,
            SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60),
        );
        age_file(&fresh, SystemTime::now() - Duration::from_secs(2 * 60 * 60));

        // Без пользовательского фильтра TEMP всё равно пропускает свежий файл.
        let scan = scan_system_with_options(
            &locations,
            Arc::new(AtomicBool::new(false)),
            &SystemScanOptions::default(),
        );
        assert_eq!(scan.category(SystemCategory::Temp).files, 3);

        // С фильтром > 3 дней, постоянным исключением и снятым элементом
        // остаётся только один старый файл.
        let options = CleanOptions {
            age_filter: AgeFilter::Days3,
            exclusions: vec![excluded.clone()],
            excluded_items: vec![unchecked.clone()],
            ..CleanOptions::default()
        };
        let scan = scan_system_with_options(
            &locations,
            Arc::new(AtomicBool::new(false)),
            &SystemScanOptions {
                age_filter: options.age_filter,
                exclusions: options.exclusions.clone(),
                ..SystemScanOptions::default()
            },
        );
        assert_eq!(scan.category(SystemCategory::Temp).files, 2);

        assert_eq!(
            required_age(SystemCategory::Temp, AgeFilter::All),
            TEMP_MIN_AGE
        );
        assert!(
            required_age(SystemCategory::Temp, AgeFilter::Days7) >= Duration::from_secs(7 * 86_400)
        );
        assert!(
            required_age(SystemCategory::IconPrefetch, AgeFilter::All) >= ICON_PREFETCH_MIN_AGE
        );
        assert_eq!(
            required_age(SystemCategory::RecycleBin, AgeFilter::Days30),
            Duration::ZERO
        );
        assert_eq!(AgeFilter::from_days(7), AgeFilter::Days7);
        assert_eq!(AgeFilter::from_days(30).days(), 30);

        let mut clean_options = options;
        clean_options.excluded_items.push(unchecked.clone());
        let mut selected = [false; SystemCategory::COUNT];
        selected[SystemCategory::Temp.index()] = true;
        let report = clean_selected_with_options(
            &locations,
            &selected,
            &clean_options,
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(report.freed_files, 1);
        assert!(!old.exists());
        for kept in [&excluded, &unchecked, &fresh] {
            assert!(kept.exists(), "должен остаться {}", kept.display());
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_old_size_is_detected_but_never_cleaned() {
        let base = temp_tree("windows_old");
        let system = base.join("sys");
        let old_dir = system.join("Windows.old");
        write_bytes(&old_dir.join("Windows").join("old.bin"), 30);
        write_bytes(&old_dir.join("Users").join("profile.dat"), 12);
        let size = windows_old_size(&system, &AtomicBool::new(false));
        assert_eq!(size, 42);

        let mut locations = dev_test_locations(&base, Vec::new());
        locations.system_drive = system.clone();
        let scan = scan_system_with_options(
            &locations,
            Arc::new(AtomicBool::new(false)),
            &SystemScanOptions {
                detect_windows_old: true,
                ..SystemScanOptions::default()
            },
        );
        assert_eq!(scan.windows_old_bytes, 42);

        let mut selected = [true; SystemCategory::COUNT];
        selected[SystemCategory::RecycleBin.index()] = false;
        selected[SystemCategory::Hibernation.index()] = false;
        selected[SystemCategory::ComponentStore.index()] = false;
        let _ = clean_selected(&locations, &selected);
        assert!(old_dir.join("Windows").join("old.bin").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hibernation_detection_uses_hiberfil_size_and_system_toggles_are_off() {
        let base = temp_tree("hiberfil");
        let system = base.join("sys");
        fs::create_dir_all(&system).expect("create system drive");
        assert_eq!(hiberfil_usage(&system), (0, 0));
        write_bytes(&system.join("hiberfil.sys"), 4096);
        assert_eq!(hiberfil_usage(&system), (4096, 1));

        assert!(!SystemCategory::Hibernation.default_selected());
        assert!(!SystemCategory::ComponentStore.default_selected());
        assert_eq!(
            SystemCategory::Hibernation.tooltip(),
            Some(HIBERNATION_TOOLTIP)
        );
        assert_eq!(
            SystemCategory::ComponentStore.tooltip(),
            Some(COMPONENT_CLEANUP_TOOLTIP)
        );
        assert!(SystemCategory::ALL.contains(&SystemCategory::Hibernation));
        assert!(SystemCategory::ALL.contains(&SystemCategory::ComponentStore));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn set_windows_attributes(path: &Path, attributes: u32) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: строка завершается NUL и живёт на время вызова.
        let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes) };
        assert_ne!(ok, 0);
    }

    #[test]
    fn hidden_dot_appdata_names_are_not_skipped_but_whitelist_is_preserved() {
        assert!(is_orphan_dir_name_candidate(".hidden-cache"));
        assert!(is_orphan_dir_name_candidate("SomeVendor"));
        assert!(!is_orphan_dir_name_candidate("Microsoft"));
        assert!(!is_orphan_dir_name_candidate("temp"));
        assert!(!is_orphan_dir_name_candidate(""));
    }

    #[cfg(windows)]
    #[test]
    fn readonly_is_cleared_recursively_but_hidden_attribute_is_preserved() {
        const HIDDEN: u32 = 0x2;
        const READONLY: u32 = 0x1;
        const NORMAL: u32 = 0x80;
        let base = temp_tree("attr_tree");
        let directory = base.join("folder");
        let file = directory.join("secret.txt");
        write_bytes(&file, 8);
        set_windows_attributes(&directory, HIDDEN | READONLY);
        set_windows_attributes(&file, HIDDEN | READONLY);

        assert_eq!(
            entry_attributes(&directory),
            EntryAttributes {
                hidden: true,
                readonly: true
            }
        );
        assert_eq!(
            entry_attributes(&file),
            EntryAttributes {
                hidden: true,
                readonly: true
            }
        );

        clear_readonly_tree(&directory);
        assert_eq!(
            entry_attributes(&directory),
            EntryAttributes {
                hidden: true,
                readonly: false
            }
        );
        assert_eq!(
            entry_attributes(&file),
            EntryAttributes {
                hidden: true,
                readonly: false
            }
        );

        set_windows_attributes(&directory, NORMAL);
        set_windows_attributes(&file, NORMAL);
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn temp_scan_and_cleanup_include_readonly_and_hidden_files() {
        const HIDDEN: u32 = 0x2;
        const READONLY: u32 = 0x1;
        let base = temp_tree("attr_scan");
        let mut locations = dev_test_locations(&base, Vec::new());
        let temp = base.join("temp");
        locations.temp_dirs = vec![temp.clone()];
        let hidden = temp.join("hidden-cache.tmp");
        let readonly = temp.join("readonly-cache.tmp");
        write_bytes(&hidden, 12);
        write_bytes(&readonly, 14);
        let old = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
        age_file(&hidden, old);
        age_file(&readonly, old);
        set_windows_attributes(&hidden, HIDDEN);
        set_windows_attributes(&readonly, READONLY);

        let scan = scan_system_with_options(
            &locations,
            Arc::new(AtomicBool::new(false)),
            &SystemScanOptions::default(),
        );
        assert_eq!(scan.category(SystemCategory::Temp).files, 2);
        assert!(cached_entry_attributes(&hidden).hidden);
        assert!(cached_entry_attributes(&readonly).readonly);

        let mut selected = [false; SystemCategory::COUNT];
        selected[SystemCategory::Temp.index()] = true;
        let report = clean_selected_with_build_dirs(
            &locations,
            &selected,
            &[],
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            report.per_category[SystemCategory::Temp.index()].freed_files,
            2
        );
        assert!(!hidden.exists());
        assert!(!readonly.exists());
        let _ = fs::remove_dir_all(&base);
    }
}
