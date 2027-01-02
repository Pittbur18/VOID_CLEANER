//! Автосохраняемая конфигурация GUI: выбранные цели, исключения и фильтры.

use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::organizer_targets::OrganizerConfig;
use crate::smart_organizer::SmartOrganizerConfig;

const CACHE_DIRNAME: &str = ".video_dupes_cache";
const APP_DIRNAME: &str = "video_dupes";
/// Резервный каталог в `%APPDATA%` для случая, когда запись `config.json`
/// рядом с `.exe` (или в выбранном основном каталоге) запрещена системой.
const FALLBACK_APP_DIRNAME: &str = "VOID_CLEANER";
const CONFIG_FILENAME: &str = "config.json";

/// Интенсивность декоративных анимаций интерфейса.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnimationMode {
    /// Переходы, эффекты и ambient-фон ожидания.
    #[default]
    Full,
    /// Только спокойный фон ожидания, без декоративных переходов.
    BackgroundOnly,
    /// Без анимаций: интерфейс обновляется только по действиям и прогрессу.
    Off,
}

/// Режим декоративной подсветки внешней рамки окна.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowBorderMode {
    /// Плавная тёмно-багровая пульсация (по умолчанию).
    #[default]
    Pulse,
    /// Бегающий по периметру светящийся сегмент.
    Orbit,
    /// Два противоположных бегающих сегмента.
    DualOrbit,
    /// Тактические угловые скобки.
    Corners,
    /// Спокойное ожидание и яркий пульс при активной фоновой работе.
    ScannerEcho,
    /// Статичная тонкая линия без анимации.
    Off,
}

impl WindowBorderMode {
    /// Все режимы в порядке отображения в селекторе.
    pub const ALL: [Self; 6] = [
        Self::Pulse,
        Self::Orbit,
        Self::DualOrbit,
        Self::Corners,
        Self::ScannerEcho,
        Self::Off,
    ];

    /// Название режима для интерфейса.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pulse => "Пульсация",
            Self::Orbit => "Бегающая полоска",
            Self::DualOrbit => "Двойной импульс",
            Self::Corners => "Тактические углы",
            Self::ScannerEcho => "Эхо сканера",
            Self::Off => "Выкл",
        }
    }
}

/// Режим поиска дубликатов.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// Побайтовое совпадение: размер + частичный и полный BLAKE3.
    #[default]
    Exact,
    /// Визуально похожие видео: длительность, ffprobe-метаданные и dHash кадров.
    Similar,
}

impl SearchMode {
    pub fn as_cache_key(self) -> &'static str {
        match self {
            Self::Exact => "exact-blake3",
            Self::Similar => "similar-dhash-v1",
        }
    }
}

/// Независимые настройки вкладки «ФОТО» или «МУЗЫКА». Видеовкладка хранит
/// исторические поля верхнего уровня, чтобы старые `config.json` продолжали
/// читаться без миграции.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabConfig {
    /// Выбранные диски и отдельные папки.
    pub folders: Vec<PathBuf>,
    /// Каталоги, которые не обходятся.
    pub exclusions: Vec<PathBuf>,
    /// Минимальный размер файла в КБ (фактически КиБ).
    pub min_size_kb: f64,
    /// Пусто — все поддерживаемые расширения вкладки.
    pub extensions: Vec<String>,
    /// Точные (BLAKE3) или похожие файлы.
    pub mode: SearchMode,
    /// dHash-порог для фото (0–32 бит).
    pub similarity_threshold: u32,
    /// Допуск разницы длительности для музыки, секунд.
    pub duration_tolerance_sec: f64,
    /// Искать скрытые файлы и папки (кроме корзины и системных каталогов).
    #[serde(default = "default_include_hidden")]
    pub include_hidden: bool,
}

impl TabConfig {
    pub fn photo_defaults() -> Self {
        Self {
            folders: default_folders(),
            exclusions: default_exclusions(),
            min_size_kb: 10.0,
            extensions: Vec::new(),
            mode: SearchMode::Exact,
            similarity_threshold: 8,
            duration_tolerance_sec: 2.0,
            include_hidden: true,
        }
    }

    pub fn music_defaults() -> Self {
        Self {
            min_size_kb: 100.0,
            ..Self::photo_defaults()
        }
    }

    /// «Документы и архивы»: точные дубликаты от 1 КБ.
    pub fn documents_defaults() -> Self {
        Self {
            min_size_kb: 1.0,
            ..Self::photo_defaults()
        }
    }
}

impl Default for TabConfig {
    fn default() -> Self {
        Self::photo_defaults()
    }
}

fn default_photo_config() -> TabConfig {
    TabConfig::photo_defaults()
}

fn default_music_config() -> TabConfig {
    TabConfig::music_defaults()
}

fn default_documents_config() -> TabConfig {
    TabConfig::documents_defaults()
}

fn default_sound_enabled() -> bool {
    false
}

fn default_sound_tab_slash() -> bool {
    false
}

fn default_true() -> bool {
    true
}

fn default_sound_volume() -> f32 {
    crate::sound::DEFAULT_SOUND_VOLUME
}

/// Фоновая музыка включена по умолчанию при первом запуске.
fn default_bg_music_enabled() -> bool {
    true
}

/// Начальная громкость фоновой музыки — 100% (полная амплитуда WAV).
fn default_bg_music_volume() -> u8 {
    100
}

/// Старые и повреждённые `config.json` могли хранить громкость как `null`,
/// строку или число вне диапазона. Такие значения не должны ломать загрузку
/// всего конфига: отсутствие/нечисловое значение даёт новый дефолт 100%,
/// а явное число ограничивается диапазоном `0..=100`.
fn deserialize_bg_music_volume<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .map_or(default_bg_music_volume(), |volume| volume.min(100) as u8),
        _ => default_bg_music_volume(),
    })
}

/// Скрытые и read-only пользовательские файлы включаются по умолчанию.
fn default_include_hidden() -> bool {
    true
}

/// Настройки системных инструментов «Анализ места» и «Уборка хвостов».
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub space_root: Option<PathBuf>,
    /// Порог тяжёлого файла в МБ (фактически МиБ).
    pub space_threshold_mb: f64,
    pub tails_root: Option<PathBuf>,
    /// Чекбоксы категорий: пустые папки, 0 байт, временные хвосты, битые ярлыки.
    pub tails_enabled: [bool; 4],
}

/// Сохраняемые настройки вкладки «ОЧИСТКА МУСОРА»: фильтр возраста файлов
/// и пользовательские исключения. Оба поля имеют `#[serde(default)]`, чтобы
/// старые `config.json` читались без миграции.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SystemCleanupConfig {
    /// Минимальный возраст файлов в днях: 0, 3, 7 или 30.
    pub min_age_days: u8,
    /// Файлы и каталоги, которые нельзя сканировать и удалять.
    pub exclusions: Vec<PathBuf>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            space_root: None,
            space_threshold_mb: 100.0,
            tails_root: None,
            tails_enabled: [true; 4],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Выбранные диски и отдельные папки для сканирования.
    pub folders: Vec<PathBuf>,
    /// Папки, которые пропускаются уже на этапе обхода.
    pub exclusions: Vec<PathBuf>,
    /// Минимальный размер видео в МБ (фактически МиБ).
    pub min_size_mb: f64,
    /// Непустой список — проверять только эти расширения.
    pub extensions: Vec<String>,
    pub mode: SearchMode,
    /// Максимальное среднее расстояние Хэмминга (бит) между кадрами.
    pub similarity_threshold: u32,
    /// Допустимая разница длительности, секунд.
    pub duration_tolerance: f64,
    pub notifications_enabled: bool,
    /// Звуковые сигналы событий: завершение сканирования, очистка, сортировка.
    #[serde(default = "default_sound_enabled")]
    pub sound_enabled: bool,
    /// Звук рассечения при переключении вкладок.
    #[serde(default = "default_sound_tab_slash")]
    pub sound_tab_slash: bool,
    /// Громкость синтезированных эффектов в диапазоне `0.0..=1.0`.
    #[serde(default = "default_sound_volume")]
    pub sound_volume: f32,
    /// Фоновая музыка: встроенный зацикленный WAV-трек.
    #[serde(default = "default_bg_music_enabled")]
    pub bg_music_enabled: bool,
    /// Громкость фоновой музыки в процентах, `0..=100`.
    #[serde(
        default = "default_bg_music_volume",
        deserialize_with = "deserialize_bg_music_volume"
    )]
    pub bg_music_volume: u8,
    /// Искать скрытые файлы и папки (кроме корзины и системных каталогов).
    #[serde(default = "default_include_hidden")]
    pub include_hidden: bool,
    /// Быстрый щадящий режим поиска дубликатов: точный размер + краевой
    /// BLAKE3-отпечаток (64 КБ + 64 КБ), без полного чтения и dHash-анализа.
    /// `false` — глубокий точный поиск. Старые `config.json` получают `false`.
    #[serde(default)]
    pub fast_scan_mode: bool,
    /// Пользователь уже подтвердил предупреждение о сканировании скрытых и
    /// защищённых от записи файлов. `false` у старых `config.json` включает
    /// однократный показ предупреждения перед первым сканированием.
    #[serde(default)]
    pub hidden_files_notice_acknowledged: bool,
    /// Настройки вкладки «ФОТО» (отдельные цели, фильтры, режим и кэш в GUI).
    #[serde(default = "default_photo_config")]
    pub photo: TabConfig,
    /// Настройки вкладки «МУЗЫКА».
    #[serde(default = "default_music_config")]
    pub music: TabConfig,
    /// Настройки вкладки «ДОКУМЕНТЫ И АРХИВЫ»: независимые цели, фильтры и порог.
    #[serde(default = "default_documents_config")]
    pub documents: TabConfig,
    /// `config.json` и кэш сканирования лежат рядом с exe, а не в `%LOCALAPPDATA%`.
    /// При загрузке значение сверяется с наличием `portable.flag`.
    pub portable: bool,
    /// Декоративные анимации интерфейса.
    pub animations: AnimationMode,
    /// Режим подсветки внешней рамки окна. Старые `config.json` получают
    /// «Пульсация».
    #[serde(default)]
    pub window_border_mode: WindowBorderMode,
    /// Короткое затухающее дрожание рабочей области при смене вкладки.
    #[serde(default = "default_true")]
    pub screen_shake_enabled: bool,
    /// Настройки вкладки «СОРТИРОВКА → ПО ПАПКАМ»: целевые папки, синонимы и источники.
    pub organizer: OrganizerConfig,
    /// Независимые настройки вкладки «СОРТИРОВКА → РАЗБОР СВАЛКИ».
    #[serde(default)]
    pub smart_organizer: SmartOrganizerConfig,
    /// Настройки «Анализа места» и «Уборки хвостов».
    pub tools: ToolsConfig,
    /// Настройки вкладки «ОЧИСТКА МУСОРА»: возраст и исключения.
    #[serde(default)]
    pub system_cleanup: SystemCleanupConfig,
    /// Масштаб интерфейса в процентах: `0` — «Авто (умный)», а явные
    /// значения `90`, `100`, `110`, `120` задают точный ручной масштаб.
    #[serde(default)]
    pub ui_scale_percent: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            folders: default_folders(),
            exclusions: default_exclusions(),
            min_size_mb: 5.0,
            extensions: Vec::new(),
            mode: SearchMode::Exact,
            similarity_threshold: 10,
            duration_tolerance: 1.5,
            notifications_enabled: true,
            sound_enabled: false,
            sound_tab_slash: false,
            sound_volume: crate::sound::DEFAULT_SOUND_VOLUME,
            bg_music_enabled: default_bg_music_enabled(),
            bg_music_volume: default_bg_music_volume(),
            include_hidden: true,
            fast_scan_mode: false,
            hidden_files_notice_acknowledged: false,
            photo: TabConfig::photo_defaults(),
            music: TabConfig::music_defaults(),
            documents: TabConfig::documents_defaults(),
            portable: false,
            animations: AnimationMode::Full,
            window_border_mode: WindowBorderMode::Pulse,
            screen_shake_enabled: true,
            organizer: OrganizerConfig::default(),
            smart_organizer: SmartOrganizerConfig::default(),
            tools: ToolsConfig::default(),
            system_cleanup: SystemCleanupConfig::default(),
            ui_scale_percent: 0,
        }
    }
}

pub(crate) fn default_folders() -> Vec<PathBuf> {
    Vec::new()
}

fn default_exclusions() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    [
        r"C:\Windows",
        r"C:\$WINDOWS.~BT",
        r"C:\$Windows.~WS",
        r"C:\Windows.old",
        r"C:\Program Files",
        r"C:\Program Files (x86)",
        r"C:\ProgramData",
        r"C:\System Volume Information",
        r"C:\$RECYCLE.BIN",
        r"C:\Recovery",
        r"C:\Boot",
        r"C:\PerfLogs",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

fn exe_dir() -> Option<PathBuf> {
    env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

fn system_data_dir() -> Option<PathBuf> {
    env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join(APP_DIRNAME))
}

/// Каталог резервного конфига в `%APPDATA%\VOID_CLEANER`.
fn fallback_config_dir() -> Option<PathBuf> {
    env::var_os("APPDATA").map(|appdata| PathBuf::from(appdata).join(FALLBACK_APP_DIRNAME))
}

fn fallback_config_path() -> Option<PathBuf> {
    fallback_config_dir().map(|dir| dir.join(CONFIG_FILENAME))
}

/// Активный путь, запомненный на сессию после успешного fallback.
fn active_config_slot() -> &'static Mutex<Option<PathBuf>> {
    static ACTIVE_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    ACTIVE_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn remembered_config_path() -> Option<PathBuf> {
    active_config_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn remember_config_path(path: &Path) {
    *active_config_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path.to_path_buf());
}

fn forget_remembered_config_path() {
    *active_config_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn same_config_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    } else {
        left == right
    }
}

fn portable_flag_path() -> Option<PathBuf> {
    exe_dir().map(|dir| dir.join("portable.flag"))
}

/// Включён ли портативный режим (маркер `portable.flag` рядом с exe).
pub fn portable_mode() -> bool {
    portable_flag_path().is_some_and(|path| path.exists())
}

fn set_portable_flag(enabled: bool) -> Result<(), String> {
    let path = portable_flag_path()
        .ok_or_else(|| "не удалось определить каталог программы".to_string())?;
    if enabled {
        fs::write(&path, b"portable\r\n")
            .map_err(|error| format!("не удалось включить портативный режим: {error}"))
    } else if path.exists() {
        fs::remove_file(&path)
            .map_err(|error| format!("не удалось выключить портативный режим: {error}"))
    } else {
        Ok(())
    }
}

/// Путь к `config.json` для выбранного режима хранения.
pub fn config_path_for(portable: bool) -> PathBuf {
    if portable {
        if let Some(dir) = exe_dir() {
            return dir.join(CONFIG_FILENAME);
        }
    } else if let Some(dir) = system_data_dir() {
        return dir.join(CONFIG_FILENAME);
    }
    exe_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(CONFIG_FILENAME)
}

/// Активный путь `config.json`: путь выбранного режима либо запомненный на
/// сессию резервный `%APPDATA%\VOID_CLEANER\config.json`.
pub fn resolve_config_path() -> PathBuf {
    remembered_config_path().unwrap_or_else(|| config_path_for(portable_mode()))
}

/// Активный путь `config.json`: `%LOCALAPPDATA%\video_dupes\config.json`,
/// `config.json` рядом с exe в портативном режиме или резервный путь в
/// `%APPDATA%\VOID_CLEANER`, если запись по основному пути была запрещена.
pub fn config_path() -> PathBuf {
    resolve_config_path()
}

/// Каталог кэша сканирования для выбранного режима хранения.
pub fn cache_dir_for(portable: bool) -> Option<PathBuf> {
    if portable {
        exe_dir().map(|dir| dir.join(CACHE_DIRNAME))
    } else {
        system_data_dir().map(|dir| dir.join(CACHE_DIRNAME))
    }
}

/// Активный каталог кэша сканирования (по текущему режиму хранения).
pub fn cache_dir() -> PathBuf {
    cache_dir_for(portable_mode())
        .or_else(|| exe_dir().map(|dir| dir.join(CACHE_DIRNAME)))
        .unwrap_or_else(|| PathBuf::from(CACHE_DIRNAME))
}

/// Все возможные каталоги кэша: портативный и системный. Нужны для подсчёта
/// общего объёма и полной очистки; одинаковые пути не дублируются.
pub fn all_cache_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for candidate in [cache_dir_for(true), cache_dir_for(false)]
        .into_iter()
        .flatten()
    {
        let key = candidate.to_string_lossy().to_lowercase();
        if !dirs
            .iter()
            .any(|existing| existing.to_string_lossy().to_lowercase() == key)
        {
            dirs.push(candidate);
        }
    }
    dirs
}

/// Суммарный объём файлов кэша на диске.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheUsage {
    pub files: usize,
    pub bytes: u64,
}

fn directory_usage(path: &Path, usage: &mut CacheUsage) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            directory_usage(&entry.path(), usage);
        } else if file_type.is_file() {
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            usage.files += 1;
            usage.bytes = usage.bytes.saturating_add(size);
        }
    }
}

/// Общий размер всех файлов кэша в обоих режимах хранения.
pub fn cache_usage() -> CacheUsage {
    let mut usage = CacheUsage::default();
    for dir in all_cache_dirs() {
        directory_usage(&dir, &mut usage);
    }
    usage
}

/// Удаляет весь кэш сканирования в обоих режимах хранения, не затрагивая
/// `config.json`, пользовательские файлы и корзину.
pub fn clear_all_caches() -> Result<(), String> {
    // Сначала сбрасываем универсальный кэш в памяти (он может держать
    // накопленные записи), затем удаляем каталоги целиком.
    crate::session::clear_media_cache();
    let mut errors = Vec::new();
    for dir in all_cache_dirs() {
        if !dir.exists() {
            continue;
        }
        if let Err(error) = fs::remove_dir_all(&dir) {
            errors.push(format!("{}: {error}", dir.display()));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("не удалось очистить кэш: {}", errors.join("; ")))
    }
}

/// Переключает режим хранения и сразу сохраняет настройки уже в новом месте.
/// При ошибке маркер возвращается к прежнему состоянию.
pub fn switch_portable(portable: bool, config: &mut AppConfig) -> Result<(), String> {
    let previous = portable_mode();
    let previous_active = remembered_config_path();
    config.portable = portable;
    set_portable_flag(portable)?;
    // Явная смена режима должна заново попробовать выбранный путь, а не
    // оставаться на резервном из прошлой неудачной попытки.
    forget_remembered_config_path();
    if let Err(error) = save(config) {
        let _ = set_portable_flag(previous);
        config.portable = previous;
        if let Some(path) = previous_active {
            remember_config_path(&path);
        }
        return Err(error);
    }
    Ok(())
}

pub fn load() -> AppConfig {
    let primary = config_path_for(portable_mode());
    let fallback = fallback_config_path();
    let selected = fallback
        .as_deref()
        .and_then(|fallback| select_loaded_config(&primary, fallback));
    let (source, mut config) = match selected {
        Some((source, config)) => (source, config),
        None => (primary.clone(), AppConfig::default()),
    };
    if let Some(fallback) = fallback.as_deref() {
        if same_config_path(&source, fallback) {
            remember_config_path(&source);
        } else if remembered_config_path()
            .is_some_and(|remembered| same_config_path(&remembered, fallback))
        {
            forget_remembered_config_path();
        }
    }
    config.portable = portable_mode();
    config.sound_volume = crate::sound::clamp_volume(config.sound_volume);
    normalize_bg_music_settings(&mut config);
    config
}

/// Легаси-конфиги могли хранить `bg_music_volume = 0` при включённой музыке:
/// явного мьюта в них нет (`bg_music_enabled = false`), поэтому такой ноль
/// считается потерянной громкостью и заменяется на полные 100%.
fn normalize_bg_music_settings(config: &mut AppConfig) {
    config.bg_music_volume = config.bg_music_volume.min(100);
    if config.bg_music_enabled && config.bg_music_volume == 0 {
        config.bg_music_volume = default_bg_music_volume();
    }
}

fn read_app_config(path: &Path) -> Option<AppConfig> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_app_config(&text))
}

fn config_modified(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn config_is_readonly(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().readonly())
}

/// Выбирает актуальный из двух валидных конфигов. Резервный путь в
/// `%APPDATA%` важнее, если основной файл только для чтения (значит, запись в
/// него уже отклонялась системой) или если резервная копия новее основной.
fn select_loaded_config(primary: &Path, fallback: &Path) -> Option<(PathBuf, AppConfig)> {
    match (read_app_config(primary), read_app_config(fallback)) {
        (None, None) => None,
        (Some(config), None) => Some((primary.to_path_buf(), config)),
        (None, Some(config)) => Some((fallback.to_path_buf(), config)),
        (Some(primary_config), Some(fallback_config)) => {
            let fallback_is_newer = match (config_modified(fallback), config_modified(primary)) {
                (Some(fallback_time), Some(primary_time)) => fallback_time > primary_time,
                (Some(_), None) => true,
                _ => false,
            };
            if config_is_readonly(primary) || fallback_is_newer {
                Some((fallback.to_path_buf(), fallback_config))
            } else {
                Some((primary.to_path_buf(), primary_config))
            }
        }
    }
}

/// Читает `AppConfig`, а при необходимости переносит «умные» поля из
/// повреждённого смешанного блока `organizer` в независимый `smart_organizer`.
/// Целевые папки, синонимы и остальные старые настройки при этом сохраняются.
fn parse_app_config(text: &str) -> Option<AppConfig> {
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(config) = serde_json::from_str(text) {
        return Some(config);
    }
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    let organizer = value.get_mut("organizer")?.as_object_mut()?;
    let smart_mode = organizer.get("mode")?.as_str()?.to_string();
    if !matches!(smart_mode.as_str(), "semantic_categories" | "extensions") {
        return None;
    }
    let mut migrated_smart = serde_json::Map::new();
    for key in [
        "sources",
        "include_video",
        "include_photo",
        "include_music",
        "depth",
        "min_files_threshold",
        "cooldown_minutes",
        "auto_sort_enabled",
    ] {
        if let Some(value) = organizer.get(key) {
            migrated_smart.insert(key.to_string(), value.clone());
        }
    }
    migrated_smart.insert("mode".to_string(), serde_json::Value::String(smart_mode));
    // Старый OrganizerConfig не знает «умных» вариантов mode.
    organizer.insert(
        "mode".to_string(),
        serde_json::Value::String("keywords".to_string()),
    );
    if value.get("smart_organizer").is_none() {
        value["smart_organizer"] = serde_json::Value::Object(migrated_smart);
    }
    serde_json::from_value(value).ok()
}

static CONFIG_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
/// Сколько раз повторять `fs::rename`, прежде чем перейти к прямой перезаписи.
const RENAME_RETRIES: usize = 2;
/// Пауза перед каждой повторной попыткой переименования.
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(15);

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let mut permissions = metadata.permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

#[cfg(not(windows))]
fn clear_readonly(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = metadata.permissions();
    let mode = permissions.mode() | 0o200;
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
}

fn clear_readonly_if_needed(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.permissions().readonly() => clear_readonly(path, &metadata),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Прямая перезапись целевого файла (используется, если переименование
/// временного файла не прошло, например из-за антивируса на Windows).
fn write_config_direct(path: &Path, json: &str) -> io::Result<()> {
    clear_readonly_if_needed(path)?;
    fs::write(path, json.as_bytes())
}

/// Заменяет целевой файл временным: первая попытка `rename`, затем две
/// повторные с паузой 15 мс. Если переименовать так и не удалось, файл
/// перезаписывается напрямую, а временный `.tmp` удаляется.
fn replace_config_file<R>(
    path: &Path,
    temp_path: &Path,
    json: &str,
    mut rename: R,
) -> io::Result<()>
where
    R: FnMut(&Path, &Path) -> io::Result<()>,
{
    let mut rename_error = match rename(temp_path, path) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    for _ in 0..RENAME_RETRIES {
        thread::sleep(RENAME_RETRY_DELAY);
        match rename(temp_path, path) {
            Ok(()) => return Ok(()),
            Err(error) => rename_error = error,
        }
    }
    let direct_result = write_config_direct(path, json);
    let _ = fs::remove_file(temp_path);
    match direct_result {
        Ok(()) => Ok(()),
        // Сохраняем PermissionDenied от rename, чтобы вызывающий код мог
        // переключиться на резервный путь, даже если прямая запись упала
        // с другой ошибкой.
        Err(direct_error)
            if rename_error.kind() == ErrorKind::PermissionDenied
                && direct_error.kind() != ErrorKind::PermissionDenied =>
        {
            Err(rename_error)
        }
        Err(direct_error) => Err(direct_error),
    }
}

/// Атомарно пишет `config.json`: снимает `readonly`, пишет во временный файл
/// в том же каталоге и заменяет им основной файл. На Windows антивирус может
/// заблокировать `fs::rename` (os error 5); тогда используется прямая
/// перезапись после повторов.
fn write_config_atomic(path: &Path, json: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    clear_readonly_if_needed(path)?;
    let counter = CONFIG_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = path.with_file_name(format!(
        ".{CONFIG_FILENAME}.{}.{}.tmp",
        std::process::id(),
        counter
    ));
    let result = (|| -> io::Result<()> {
        fs::write(&temp_path, json.as_bytes())?;
        replace_config_file(path, &temp_path, json, |from, to| fs::rename(from, to))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Сохраняет JSON по основному пути, а при `PermissionDenied` (os error 5)
/// один раз пробует резервный путь. Любая другая ошибка не маскируется.
fn save_with_writer<W>(
    json: &str,
    primary: &Path,
    fallback: Option<&Path>,
    mut write: W,
) -> Result<PathBuf, String>
where
    W: FnMut(&Path, &str) -> io::Result<()>,
{
    match write(primary, json) {
        Ok(()) => Ok(primary.to_path_buf()),
        Err(primary_error) if primary_error.kind() == ErrorKind::PermissionDenied => {
            if let Some(fallback) = fallback.filter(|fallback| !same_config_path(primary, fallback))
            {
                return match write(fallback, json) {
                    Ok(()) => Ok(fallback.to_path_buf()),
                    Err(fallback_error) => Err(format!(
                        "не удалось сохранить настройки: {primary_error}; резервный путь {}: {fallback_error}",
                        fallback.display()
                    )),
                };
            }
            Err(format!("не удалось сохранить настройки: {primary_error}"))
        }
        Err(error) => Err(format!("не удалось сохранить настройки: {error}")),
    }
}

fn save_config_to(
    config: &AppConfig,
    primary: &Path,
    fallback: Option<&Path>,
) -> Result<PathBuf, String> {
    let json = serde_json::to_string_pretty(config)
        .map_err(|error| format!("не удалось сериализовать настройки: {error}"))?;
    save_with_writer(&json, primary, fallback, write_config_atomic)
}

pub fn save(config: &AppConfig) -> Result<(), String> {
    let primary = resolve_config_path();
    let fallback = fallback_config_path();
    let saved_path = save_config_to(config, &primary, fallback.as_deref())?;
    if !same_config_path(&saved_path, &primary) {
        remember_config_path(&saved_path);
    }
    Ok(())
}

/// Логические диски C:–Z:, доступные в данный момент.
pub fn detect_drives() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return vec![PathBuf::from("/")];
    }
    (b'C'..=b'Z')
        .map(|letter| PathBuf::from(format!("{}:\\", letter as char)))
        .filter(|path| path.exists())
        .collect()
}

pub fn is_drive_root(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    let text = text.trim_end_matches(['\\', '/']);
    text.len() == 2 && text.ends_with(':')
}

pub fn path_display(path: &Path) -> String {
    path.display().to_string()
}

/// Интеграция с контекстным меню Проводника Windows.
///
/// Все разделы создаются под `HKEY_CURRENT_USER`, поэтому права администратора
/// не требуются. Используются только системные функции `advapi32.dll`, без
/// дополнительных зависимостей.
#[cfg(windows)]
mod explorer_context_menu {
    use std::env;
    use std::ffi::c_void;
    use std::ptr;

    type Hkey = *mut c_void;

    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    const MENU_TITLE: &str = "Проверить в VOID_CLEANER";
    /// `(раздел реестра, подстановка пути)` для папки и для фона папки.
    const MENU_KEYS: [(&str, &str); 2] = [
        (r"Software\Classes\Directory\shell\VOID_CLEANER", "%1"),
        (
            r"Software\Classes\Directory\Background\shell\VOID_CLEANER",
            "%V",
        ),
    ];

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            desired: u32,
            security_attributes: *const c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_size: u32,
        ) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, sub_key: *const u16) -> i32;
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            desired: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_size: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn hkcu() -> Hkey {
        0x8000_0001usize as Hkey
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn set_string_value(key: Hkey, name: Option<&str>, value: &str) -> i32 {
        let name_wide = name.map(wide);
        let data = wide(value);
        let name_ptr = name_wide.as_ref().map_or(ptr::null(), |text| text.as_ptr());
        // SAFETY: `key` — корректный открытый HKEY, строки живут до конца
        // вызова и завершаются нулём, размер передан в байтах.
        unsafe {
            RegSetValueExW(
                key,
                name_ptr,
                0,
                REG_SZ,
                data.as_ptr().cast::<u8>(),
                (data.len() * std::mem::size_of::<u16>()) as u32,
            )
        }
    }

    fn default_string_value(key: Hkey) -> Option<String> {
        let mut value_type = 0u32;
        let mut size = 0u32;
        // SAFETY: запрашиваем только размер и тип значения (data = null).
        let status = unsafe {
            RegQueryValueExW(
                key,
                ptr::null(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_SZ || size == 0 {
            return None;
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        let mut read_size = size;
        // SAFETY: буфер достаточен для `size` байт, размер передаётся обратно.
        let status = unsafe {
            RegQueryValueExW(
                key,
                ptr::null(),
                ptr::null_mut(),
                &mut value_type,
                buffer.as_mut_ptr().cast::<u8>(),
                &mut read_size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let length = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..length]))
    }

    /// Удаляет оба пользовательских пункта меню; возвращает первую ошибку.
    fn delete_all() -> Result<(), i32> {
        let mut first_error: Option<i32> = None;
        for (key_path, _) in MENU_KEYS {
            let path = wide(key_path);
            // SAFETY: указатель на нуль-терминированную строку валиден на время вызова.
            let status = unsafe { RegDeleteTreeW(hkcu(), path.as_ptr()) };
            if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND && first_error.is_none() {
                first_error = Some(status);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) fn is_enabled() -> bool {
        let Ok(executable) = env::current_exe() else {
            return false;
        };
        let executable = executable.display().to_string();
        for (key_path, placeholder) in MENU_KEYS {
            let command_path = format!("{key_path}\\command");
            let expected = format!("\"{executable}\" \"{placeholder}\"");
            let path = wide(&command_path);
            let mut key: Hkey = ptr::null_mut();
            // SAFETY: путь валиден, `key` получает открытый дескриптор при успехе.
            let status = unsafe { RegOpenKeyExW(hkcu(), path.as_ptr(), 0, KEY_READ, &mut key) };
            if status != ERROR_SUCCESS {
                return false;
            }
            let current = default_string_value(key);
            // SAFETY: `key` был успешно открыт выше.
            unsafe {
                RegCloseKey(key);
            }
            if current.as_deref() != Some(expected.as_str()) {
                return false;
            }
        }
        true
    }

    pub(super) fn set_enabled(enabled: bool) -> Result<(), String> {
        if !enabled {
            return delete_all()
                .map_err(|status| format!("не удалось удалить пункт меню (код {status})"));
        }
        let executable = env::current_exe()
            .map(|path| path.display().to_string())
            .map_err(|error| format!("не удалось определить путь к программе: {error}"))?;
        let icon = format!("\"{executable}\",0");
        for (key_path, placeholder) in MENU_KEYS {
            let command_path = format!("{key_path}\\command");
            let command = format!("\"{executable}\" \"{placeholder}\"");
            let key_wide = wide(key_path);
            let command_wide = wide(&command_path);
            let mut key: Hkey = ptr::null_mut();
            let mut command_key: Hkey = ptr::null_mut();
            // SAFETY: передаём валидную строку и получаем открытый ключ.
            let status = unsafe {
                RegCreateKeyExW(
                    hkcu(),
                    key_wide.as_ptr(),
                    0,
                    ptr::null_mut(),
                    0,
                    KEY_WRITE,
                    ptr::null(),
                    &mut key,
                    ptr::null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                return Err(format!(
                    "не удалось открыть раздел реестра {key_path} (код {status})"
                ));
            }
            let mut status = set_string_value(key, None, MENU_TITLE);
            if status == ERROR_SUCCESS {
                status = set_string_value(key, Some("Icon"), &icon);
            }
            if status == ERROR_SUCCESS {
                // SAFETY: раздел команды создаётся внутри уже открытого ключа.
                status = unsafe {
                    RegCreateKeyExW(
                        hkcu(),
                        command_wide.as_ptr(),
                        0,
                        ptr::null_mut(),
                        0,
                        KEY_WRITE,
                        ptr::null(),
                        &mut command_key,
                        ptr::null_mut(),
                    )
                };
            }
            if status == ERROR_SUCCESS {
                status = set_string_value(command_key, None, &command);
            }
            // SAFETY: закрываем только реально открытые ключи.
            unsafe {
                if !command_key.is_null() {
                    RegCloseKey(command_key);
                }
                if !key.is_null() {
                    RegCloseKey(key);
                }
            }
            if status != ERROR_SUCCESS {
                // Откатываем частично созданные пункты, чтобы состояние было
                // согласованным (либо оба пункта, либо ни одного).
                let _ = delete_all();
                return Err(format!(
                    "не удалось записать пункт меню {key_path} (код {status})"
                ));
            }
        }
        Ok(())
    }
}

/// Включён ли пункт «Проверить в VOID_CLEANER» в контекстном меню Проводника.
/// Состояние читается из реестра при каждом вызове, а не из конфигурации.
#[cfg(windows)]
pub fn is_explorer_context_menu_enabled() -> bool {
    explorer_context_menu::is_enabled()
}

/// Включён ли пункт контекстного меню Проводника (вне Windows всегда `false`).
#[cfg(not(windows))]
pub fn is_explorer_context_menu_enabled() -> bool {
    false
}

/// Добавляет или удаляет пользовательские ключи контекстного меню Проводника.
#[cfg(windows)]
pub fn set_explorer_context_menu_enabled(enabled: bool) -> Result<(), String> {
    explorer_context_menu::set_enabled(enabled)
}

/// Вне Windows интеграция с Проводником недоступна.
#[cfg(not(windows))]
pub fn set_explorer_context_menu_enabled(_enabled: bool) -> Result<(), String> {
    Err("интеграция с контекстным меню Проводника доступна только в Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_video_config_gets_independent_media_defaults() {
        let legacy = r#"{
            "folders": ["C:\\Video"],
            "exclusions": [],
            "min_size_mb": 2.5,
            "extensions": ["mp4"],
            "mode": "similar",
            "similarity_threshold": 12,
            "duration_tolerance": 1.2,
            "notifications_enabled": false,
            "sound_enabled": false
        }"#;
        let loaded: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(loaded.folders, vec![PathBuf::from(r"C:\Video")]);
        assert_eq!(loaded.min_size_mb, 2.5);
        assert_eq!(loaded.photo.min_size_kb, 10.0);
        assert_eq!(loaded.music.min_size_kb, 100.0);
        assert_eq!(loaded.documents.min_size_kb, 1.0);
        assert_eq!(loaded.photo.mode, SearchMode::Exact);
        assert_eq!(loaded.music.mode, SearchMode::Exact);
        assert_eq!(loaded.photo.similarity_threshold, 8);
        assert_eq!(loaded.music.duration_tolerance_sec, 2.0);
        assert_eq!(loaded.animations, AnimationMode::Full);
        assert!(!loaded.portable);
    }

    #[test]
    fn new_configs_use_smaller_default_size_thresholds() {
        let config = AppConfig::default();
        assert_eq!(config.min_size_mb, 5.0);
        assert_eq!(config.photo.min_size_kb, 10.0);
        assert_eq!(config.music.min_size_kb, 100.0);
        assert_eq!(config.documents.min_size_kb, 1.0);

        // Конфигурация без порогов (как у старых версий) получает новые
        // дефолты, а явно сохранённые значения не перезаписываются.
        let minimal: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal.min_size_mb, 5.0);
        assert_eq!(minimal.documents.min_size_kb, 1.0);
    }

    #[test]
    fn fresh_configs_include_hidden_files_in_every_section() {
        let config = AppConfig::default();
        assert!(config.include_hidden, "видео и общие разделы");
        assert!(config.photo.include_hidden, "фото");
        assert!(config.music.include_hidden, "музыка");
        assert!(config.documents.include_hidden, "документы");
        assert!(!config.hidden_files_notice_acknowledged);

        let minimal: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(minimal.include_hidden);
        assert!(minimal.photo.include_hidden);
        assert!(minimal.music.include_hidden);
        assert!(minimal.documents.include_hidden);
        assert!(!minimal.hidden_files_notice_acknowledged);

        // Явно выключенный пользователем фильтр и уже данное согласие
        // сохраняются при повторной загрузке.
        let explicit: AppConfig = serde_json::from_str(
            r#"{
                "include_hidden": false,
                "hidden_files_notice_acknowledged": true,
                "photo": {"include_hidden": false},
                "music": {"include_hidden": false},
                "documents": {"include_hidden": false}
            }"#,
        )
        .unwrap();
        assert!(!explicit.include_hidden);
        assert!(!explicit.photo.include_hidden);
        assert!(!explicit.music.include_hidden);
        assert!(!explicit.documents.include_hidden);
        assert!(explicit.hidden_files_notice_acknowledged);
    }

    #[test]
    fn existing_explicit_size_thresholds_are_preserved() {
        let legacy = r#"{
            "min_size_mb": 50.0,
            "photo": {"min_size_kb": 10.0},
            "music": {"min_size_kb": 100.0},
            "documents": {"min_size_kb": 10.0}
        }"#;
        let loaded: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(loaded.min_size_mb, 50.0);
        assert_eq!(loaded.photo.min_size_kb, 10.0);
        assert_eq!(loaded.music.min_size_kb, 100.0);
        assert_eq!(loaded.documents.min_size_kb, 10.0);
    }

    #[test]
    fn interface_preferences_roundtrip() {
        let config = AppConfig {
            animations: AnimationMode::BackgroundOnly,
            portable: true,
            ..AppConfig::default()
        };
        let restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.animations, AnimationMode::BackgroundOnly);
        assert!(restored.portable);
        assert!(restored.screen_shake_enabled);
    }

    #[test]
    fn window_border_mode_defaults_to_pulse_and_roundtrips() {
        assert_eq!(
            AppConfig::default().window_border_mode,
            WindowBorderMode::Pulse
        );

        // Старый config.json без поля получает режим по умолчанию.
        let legacy: AppConfig = serde_json::from_str(r#"{"animations":"full"}"#).unwrap();
        assert_eq!(legacy.window_border_mode, WindowBorderMode::Pulse);

        for (mode, key) in [
            (WindowBorderMode::Pulse, "pulse"),
            (WindowBorderMode::Orbit, "orbit"),
            (WindowBorderMode::DualOrbit, "dual_orbit"),
            (WindowBorderMode::Corners, "corners"),
            (WindowBorderMode::ScannerEcho, "scanner_echo"),
            (WindowBorderMode::Off, "off"),
        ] {
            let config = AppConfig {
                window_border_mode: mode,
                ..AppConfig::default()
            };
            let saved = serde_json::to_string(&config).unwrap();
            assert!(
                saved.contains(&format!("\"window_border_mode\":\"{key}\"")),
                "режим {mode:?} должен сохраняться как {key}"
            );
            let restored: AppConfig = serde_json::from_str(&saved).unwrap();
            assert_eq!(restored.window_border_mode, mode);
        }
    }

    #[test]
    fn ui_scale_defaults_to_smart_auto_and_roundtrips() {
        assert_eq!(AppConfig::default().ui_scale_percent, 0);

        // Старые config.json без поля получают «Авто (умный)».
        let legacy: AppConfig = serde_json::from_str(r#"{"animations":"full"}"#).unwrap();
        assert_eq!(legacy.ui_scale_percent, 0);

        // Явно выбранный ручной масштаб сохраняется без изменений.
        let manual = AppConfig {
            ui_scale_percent: 110,
            ..AppConfig::default()
        };
        let restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&manual).unwrap()).unwrap();
        assert_eq!(restored.ui_scale_percent, 110);
    }

    #[test]
    fn screen_shake_toggle_roundtrips_and_old_configs_default_on() {
        let config = AppConfig {
            screen_shake_enabled: false,
            ..AppConfig::default()
        };
        let restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(!restored.screen_shake_enabled);

        let legacy: AppConfig = serde_json::from_str(r#"{"animations":"full"}"#).unwrap();
        assert!(legacy.screen_shake_enabled);
    }

    #[test]
    fn legacy_onboarding_flag_is_ignored_and_not_persisted() {
        // Старый config.json с устаревшим флагом читается без ошибок, но
        // подсказки больше не зависят от него и состояние не сохраняется.
        let legacy: AppConfig =
            serde_json::from_str(r#"{"portable": true, "onboarding_completed": true}"#).unwrap();
        assert!(legacy.portable);

        let saved = serde_json::to_string(&legacy).unwrap();
        assert!(!saved.contains("onboarding_completed"));
        let restored: AppConfig = serde_json::from_str(&saved).unwrap();
        assert!(restored.portable);
    }

    #[test]
    fn sound_preferences_default_off_and_roundtrip() {
        let defaults = AppConfig::default();
        assert!(!defaults.sound_enabled);
        assert!(!defaults.sound_tab_slash);
        assert!((defaults.sound_volume - 0.5).abs() < f32::EPSILON);

        // Старые конфиги без звуковых полей тоже получают новые дефолты.
        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(!legacy.sound_enabled);
        assert!(!legacy.sound_tab_slash);
        assert!((legacy.sound_volume - 0.5).abs() < f32::EPSILON);

        // Явно включённые пользователем флаги сохраняются.
        let enabled = AppConfig {
            sound_enabled: true,
            sound_tab_slash: true,
            sound_volume: 0.75,
            ..AppConfig::default()
        };
        let restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&enabled).unwrap()).unwrap();
        assert!(restored.sound_enabled);
        assert!(restored.sound_tab_slash);
        assert!((restored.sound_volume - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn background_music_defaults_to_on_100_percent_and_roundtrips() {
        let defaults = AppConfig::default();
        assert!(defaults.bg_music_enabled);
        assert_eq!(defaults.bg_music_volume, 100);

        // Старые config.json без полей фоновой музыки получают новые дефолты.
        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.bg_music_enabled);
        assert_eq!(legacy.bg_music_volume, 100);

        // Повреждённые/устаревшие значения громкости не ломают загрузку:
        // null и нечисловые поля дают 100%, число вне диапазона обрезается.
        let null_volume: AppConfig = serde_json::from_str(r#"{"bg_music_volume": null}"#).unwrap();
        assert_eq!(null_volume.bg_music_volume, 100);
        let legacy_text: AppConfig =
            serde_json::from_str(r#"{"bg_music_volume": "громко"}"#).unwrap();
        assert_eq!(legacy_text.bg_music_volume, 100);
        let too_loud: AppConfig = serde_json::from_str(r#"{"bg_music_volume": 250}"#).unwrap();
        assert_eq!(too_loud.bg_music_volume, 100);
        let negative: AppConfig = serde_json::from_str(r#"{"bg_music_volume": -5}"#).unwrap();
        assert_eq!(negative.bg_music_volume, 100);

        // Явно выключенная музыка и громкость сохраняются без изменений.
        let muted = AppConfig {
            bg_music_enabled: false,
            bg_music_volume: 0,
            ..AppConfig::default()
        };
        let restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&muted).unwrap()).unwrap();
        assert!(!restored.bg_music_enabled);
        assert_eq!(restored.bg_music_volume, 0);
    }

    #[test]
    fn legacy_zero_volume_with_music_enabled_is_normalized_to_full() {
        let mut legacy_zero = AppConfig {
            bg_music_enabled: true,
            bg_music_volume: 0,
            ..AppConfig::default()
        };
        normalize_bg_music_settings(&mut legacy_zero);
        assert_eq!(legacy_zero.bg_music_volume, 100);

        // Явный мьют (музыка выключена) и выбранная пользователем громкость
        // сохраняются без изменений.
        let mut muted = AppConfig {
            bg_music_enabled: false,
            bg_music_volume: 0,
            ..AppConfig::default()
        };
        normalize_bg_music_settings(&mut muted);
        assert_eq!(muted.bg_music_volume, 0);

        let mut chosen = AppConfig {
            bg_music_enabled: true,
            bg_music_volume: 42,
            ..AppConfig::default()
        };
        normalize_bg_music_settings(&mut chosen);
        assert_eq!(chosen.bg_music_volume, 42);

        let mut too_loud = AppConfig {
            bg_music_enabled: true,
            bg_music_volume: 250,
            ..AppConfig::default()
        };
        normalize_bg_music_settings(&mut too_loud);
        assert_eq!(too_loud.bg_music_volume, 100);
    }

    #[test]
    fn mixed_organizer_block_migrates_without_losing_targets_and_synonyms() {
        let mixed = r#"{
            "organizer": {
                "targets": [
                    {"path": "D:\\Лето 2021", "custom_keywords": ["отпуск", "море"]}
                ],
                "sources": ["D:\\Incoming"],
                "include_video": true,
                "include_photo": false,
                "include_music": false,
                "mode": "semantic_categories",
                "photo_layout": "year_month",
                "music_layout": "artist_album",
                "depth": "local_recursive",
                "min_files_threshold": 7,
                "cooldown_minutes": 45,
                "auto_sort_enabled": true
            }
        }"#;
        let loaded = parse_app_config(mixed).expect("смешанный конфиг должен мигрировать");
        assert_eq!(loaded.organizer.targets.len(), 1);
        assert_eq!(
            loaded.organizer.targets[0].path,
            PathBuf::from(r"D:\Лето 2021")
        );
        assert_eq!(
            loaded.organizer.targets[0].custom_keywords,
            ["отпуск", "море"]
        );
        assert_eq!(
            loaded.organizer.mode,
            crate::organizer_targets::OrganizerMode::Keywords
        );
        assert_eq!(
            loaded.smart_organizer.mode,
            crate::smart_organizer::SmartMode::SemanticCategories
        );
        assert_eq!(
            loaded.smart_organizer.depth,
            crate::smart_organizer::ScanDepth::LocalRecursive
        );
        assert_eq!(loaded.smart_organizer.min_files_threshold, 7);
        assert_eq!(loaded.smart_organizer.cooldown_minutes, 45);
        assert!(loaded.smart_organizer.auto_sort_enabled);
        assert_eq!(
            loaded.smart_organizer.sources,
            [PathBuf::from(r"D:\Incoming")]
        );
        assert!(!loaded.smart_organizer.include_photo);
    }

    #[test]
    fn photo_music_and_video_settings_roundtrip_independently() {
        let mut photo = TabConfig::photo_defaults();
        photo.folders = vec![PathBuf::from(r"D:\Photos")];
        photo.exclusions = vec![PathBuf::from(r"D:\Photos\raw")];
        photo.min_size_kb = 42.0;
        photo.extensions = vec!["png".into(), "jpg".into()];
        photo.mode = SearchMode::Similar;
        photo.similarity_threshold = 6;
        let mut music = TabConfig::music_defaults();
        music.folders = vec![PathBuf::from(r"E:\Music")];
        music.min_size_kb = 250.0;
        music.extensions = vec!["flac".into(), "mp3".into()];
        music.mode = SearchMode::Exact;
        let config = AppConfig {
            folders: vec![PathBuf::from(r"C:\Video")],
            exclusions: vec![PathBuf::from(r"C:\Video\private")],
            min_size_mb: 3.0,
            mode: SearchMode::Similar,
            photo,
            music,
            ..AppConfig::default()
        };

        let json = serde_json::to_string(&config).unwrap();
        let restored: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.folders, config.folders);
        assert_eq!(restored.exclusions, config.exclusions);
        assert_eq!(restored.mode, SearchMode::Similar);
        assert_eq!(restored.photo.folders, config.photo.folders);
        assert_eq!(restored.photo.exclusions, config.photo.exclusions);
        assert_eq!(restored.photo.min_size_kb, 42.0);
        assert_eq!(restored.photo.extensions, ["png", "jpg"]);
        assert_eq!(restored.photo.mode, SearchMode::Similar);
        assert_eq!(restored.music.folders, config.music.folders);
        assert_eq!(restored.music.min_size_kb, 250.0);
        assert_eq!(restored.music.extensions, ["flac", "mp3"]);
        assert_eq!(restored.music.mode, SearchMode::Exact);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "void_cleaner_config_test_{}_{}_{}",
                std::process::id(),
                unique,
                tag
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn permission_denied_saves_settings_to_appdata_fallback() {
        let dir = TestDir::new("fallback");
        let primary = dir.path().join("portable").join("config.json");
        let fallback = dir
            .path()
            .join("appdata")
            .join("VOID_CLEANER")
            .join("config.json");
        let config = AppConfig {
            sound_enabled: true,
            ..AppConfig::default()
        };
        let json = serde_json::to_string_pretty(&config).unwrap();
        let saved = save_with_writer(&json, &primary, Some(&fallback), |path, text| {
            if path == primary.as_path() {
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "Отказано в доступе. (os error 5)",
                ))
            } else {
                write_config_atomic(path, text)
            }
        })
        .expect("PermissionDenied должен переключить сохранение на %APPDATA%");
        assert_eq!(saved, fallback);
        assert!(!primary.exists(), "основной путь не должен создаваться");

        let stored = read_app_config(&fallback).expect("резервный config.json должен читаться");
        assert!(stored.sound_enabled);
        assert!(!stored.sound_tab_slash);
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&fallback).unwrap()).unwrap();
        assert_eq!(raw["sound_enabled"], serde_json::Value::Bool(true));

        // Следующий запуск выбирает резервный файл, даже если основной ещё
        // существует со старым sound_enabled = false.
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::write(&primary, r#"{"sound_enabled":false}"#).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        fs::OpenOptions::new()
            .write(true)
            .open(&primary)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let (selected, reloaded) = select_loaded_config(&primary, &fallback)
            .expect("после fallback должен загружаться резервный конфиг");
        assert_eq!(selected, fallback);
        assert!(reloaded.sound_enabled);
    }

    #[test]
    fn other_save_errors_are_reported_without_fallback() {
        let dir = TestDir::new("other_error");
        let primary = dir.path().join("primary").join("config.json");
        let fallback = dir.path().join("fallback").join("config.json");
        let json = serde_json::to_string(&AppConfig::default()).unwrap();
        let result = save_with_writer(&json, &primary, Some(&fallback), |path, _| {
            if path == primary.as_path() {
                Err(io::Error::other("диск переполнен"))
            } else {
                panic!("fallback не должен вызываться для не-PermissionDenied ошибки");
            }
        });
        let error = result.expect_err("ошибка должна вернуться в UI");
        assert!(error.contains("не удалось сохранить настройки"));
        assert!(!fallback.exists());
    }

    #[test]
    fn readonly_config_is_cleared_and_replaced_atomically() {
        let dir = TestDir::new("readonly");
        let primary = dir.path().join("portable").join("config.json");
        let fallback = dir
            .path()
            .join("appdata")
            .join("VOID_CLEANER")
            .join("config.json");
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::write(&primary, "{}").unwrap();
        let mut permissions = fs::metadata(&primary).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&primary, permissions).unwrap();
        assert!(config_is_readonly(&primary));

        let config = AppConfig {
            animations: AnimationMode::BackgroundOnly,
            ..AppConfig::default()
        };
        let saved = save_config_to(&config, &primary, Some(&fallback))
            .expect("readonly-файл должен перезаписываться после снятия флага");
        assert_eq!(saved, primary);
        assert!(!fallback.exists());
        assert!(!config_is_readonly(&primary));
        assert_eq!(
            read_app_config(&primary).unwrap().animations,
            AnimationMode::BackgroundOnly
        );

        let temp_leftovers = fs::read_dir(primary.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(
            temp_leftovers, 0,
            "временный файл должен быть заменён/убран"
        );
    }

    #[test]
    fn failed_rename_is_retried_then_falls_back_to_direct_write() {
        let dir = TestDir::new("rename_retry");
        let primary = dir.path().join("config.json");
        let temp = dir.path().join(".config.json.tmp");
        fs::write(&primary, "{}").unwrap();
        let mut permissions = fs::metadata(&primary).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&primary, permissions).unwrap();
        let json = r#"{"sound_enabled":true}"#;
        fs::write(&temp, json).unwrap();

        let mut attempts = 0;
        let started = std::time::Instant::now();
        replace_config_file(&primary, &temp, json, |_, _| {
            attempts += 1;
            Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "Отказано в доступе. (os error 5)",
            ))
        })
        .expect("после неудачного rename должна сработать прямая перезапись");

        assert_eq!(attempts, 3, "первая попытка и два повтора rename");
        assert!(
            started.elapsed() >= RENAME_RETRY_DELAY * 2,
            "между повторами rename должна быть пауза 15 мс"
        );
        assert_eq!(fs::read_to_string(&primary).unwrap(), json);
        assert!(!config_is_readonly(&primary));
        assert!(!temp.exists(), "временный .tmp должен быть удалён");
    }

    #[test]
    fn load_selection_prefers_fallback_when_primary_is_readonly() {
        let dir = TestDir::new("select_readonly");
        let primary = dir.path().join("portable").join("config.json");
        let fallback = dir
            .path()
            .join("appdata")
            .join("VOID_CLEANER")
            .join("config.json");
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::create_dir_all(fallback.parent().unwrap()).unwrap();
        fs::write(&primary, r#"{"sound_enabled":false}"#).unwrap();
        fs::write(&fallback, r#"{"sound_enabled":true,"sound_volume":0.2}"#).unwrap();
        let mut permissions = fs::metadata(&primary).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&primary, permissions).unwrap();

        let (selected_path, loaded) =
            select_loaded_config(&primary, &fallback).expect("резервный конфиг должен выбираться");
        assert_eq!(selected_path, fallback);
        assert!(loaded.sound_enabled);
        assert!((loaded.sound_volume - 0.2).abs() < f32::EPSILON);
    }

    #[test]
    fn load_selection_prefers_newer_fallback_over_writable_primary() {
        let dir = TestDir::new("select_newer");
        let primary = dir.path().join("local").join("config.json");
        let fallback = dir
            .path()
            .join("appdata")
            .join("VOID_CLEANER")
            .join("config.json");
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::create_dir_all(fallback.parent().unwrap()).unwrap();
        fs::write(&fallback, r#"{"animations":"background_only"}"#).unwrap();
        fs::write(&primary, r#"{"animations":"full"}"#).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        fs::OpenOptions::new()
            .write(true)
            .open(&primary)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let (selected_path, loaded) = select_loaded_config(&primary, &fallback)
            .expect("должен выбраться более свежий конфиг");
        assert_eq!(selected_path, fallback);
        assert_eq!(loaded.animations, AnimationMode::BackgroundOnly);
    }

    #[test]
    fn system_cleanup_preferences_default_and_roundtrip() {
        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.system_cleanup.min_age_days, 0);
        assert!(legacy.system_cleanup.exclusions.is_empty());

        let mut config = AppConfig::default();
        config.system_cleanup.min_age_days = 30;
        config.system_cleanup.exclusions = vec![PathBuf::from(r"C:\Games\keep")];
        let stored = serde_json::to_string(&config).unwrap();
        let restored: AppConfig = serde_json::from_str(&stored).unwrap();
        assert_eq!(restored.system_cleanup.min_age_days, 30);
        assert_eq!(
            restored.system_cleanup.exclusions,
            vec![PathBuf::from(r"C:\Games\keep")]
        );
    }
}
