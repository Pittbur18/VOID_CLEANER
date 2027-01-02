//! Телеметрия аппаратного монитора «МОНИТОР СИСТЕМЫ».
//!
//! Модуль самодостаточен и не добавляет новых зависимостей. Мгновенный
//! Win32-снимок (тома, ОЗУ, аптайм, права) считается прямо в потоке UI и не
//! запускает внешних процессов. Тяжёлый опрос оборудования и SMART выполняется
//! в отдельном фоновом потоке через `powershell.exe` с флагом
//! `CREATE_NO_WINDOW`; результат забирается в UI неблокирующим `try_recv`.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Период живого сэмплирования CPU/RAM, пока открыт «МОНИТОР СИСТЕМЫ».
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(350);
/// Число точек в скользящем окне спарклайнов CPU и RAM.
pub const HISTORY_LEN: usize = 30;

// ---------------------------------------------------------------------------
// Модели данных
// ---------------------------------------------------------------------------

/// Логический том, полученный из Win32 (`GetLogicalDrives` и др.).
#[derive(Clone, Debug, Default)]
pub struct VolumeTelemetry {
    /// Буква диска (`C`, `D`, …).
    pub letter: char,
    /// Корень тома с обратной косой чертой: `C:\`.
    pub root: String,
    /// Метка тома (может быть пустой).
    pub label: String,
    /// Файловая система: `NTFS`, `exFAT`, `FAT32` и т. п.
    pub filesystem: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    /// Размер кластера тома в байтах (0 — не удалось определить).
    pub cluster_bytes: u64,
    /// Размер сектора тома в байтах (0 — не удалось определить).
    pub sector_bytes: u64,
    /// Серийный номер тома `GetVolumeInformationW` (0 — недоступен).
    pub serial: u32,
}

impl VolumeTelemetry {
    /// Занятые байты тома (с защитой от переполнения).
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// Доля занятого места в процентах (0…100).
    pub fn used_percent(&self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0) as f32
    }

    pub fn total_gib(&self) -> f32 {
        self.total_bytes as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn used_gib(&self) -> f32 {
        self.used_bytes() as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn free_gib(&self) -> f32 {
        self.free_bytes as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    /// Заголовок вида `E:\` для карточек и Инспектора.
    pub fn mount_name(&self) -> String {
        format!("{}:\\", self.letter)
    }
}

/// Тип носителя для компактной плашки на карточке диска.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaKind {
    Nvme,
    Ssd,
    Hdd,
    Usb,
    #[default]
    Unknown,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvme => "NVMe",
            Self::Ssd => "SSD",
            Self::Hdd => "HDD",
            Self::Usb => "USB",
            Self::Unknown => "DISK",
        }
    }
}

/// Агрегированное состояние SMART накопителя.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SmartHealth {
    Ok,
    Warning,
    Critical,
    #[default]
    Unknown,
}

impl SmartHealth {
    /// Короткая подпись для плашки `SMART: …`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warning => "ВНИМАНИЕ",
            Self::Critical => "КРИТИЧНО",
            Self::Unknown => "Н/Д",
        }
    }

    /// Числовой ранг для выбора худшего состояния в сводках.
    pub fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Warning => 1,
            Self::Critical => 2,
            Self::Unknown => 3,
        }
    }
}

/// Подробности одного физического накопителя, собранные фоновым воркером.
#[derive(Clone, Debug, Default)]
pub struct SmartInfo {
    pub model: String,
    /// Интерфейс/шина (`NVMe`, `SATA`, `USB`, …).
    pub bus: String,
    pub media: MediaKind,
    pub health: SmartHealth,
    pub temperature_c: Option<u32>,
    /// Остаток ресурса SSD в процентах (100 — новый накопитель).
    /// Windows `Wear` хранит износ, поэтому здесь уже `100 - Wear`.
    pub wear_remaining_percent: Option<u8>,
    pub power_on_hours: Option<u64>,
    pub read_errors: Option<u64>,
    pub write_errors: Option<u64>,
    pub uncorrected_read_errors: Option<u64>,
    pub uncorrected_write_errors: Option<u64>,
    pub firmware: String,
    pub size_bytes: Option<u64>,
    /// Таблица разделов физического диска: `GPT` / `MBR`.
    pub partition_style: String,
}

impl SmartInfo {
    pub fn has_model(&self) -> bool {
        !self.model.trim().is_empty()
    }

    pub fn model_or_placeholder(&self) -> &str {
        if self.has_model() {
            self.model.as_str()
        } else {
            "МОДЕЛЬ НЕ ОПРЕДЕЛЕНА"
        }
    }

    pub fn bus_label(&self) -> &str {
        if self.bus.trim().is_empty() {
            "Н/Д"
        } else {
            self.bus.as_str()
        }
    }

    /// Износ в процентах (обратная величина остатка ресурса).
    pub fn wear_used_percent(&self) -> Option<u8> {
        self.wear_remaining_percent.map(|remaining| 100 - remaining)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContentCategory {
    Video,
    Pictures,
    Music,
    Documents,
    System,
}

impl ContentCategory {
    /// Порядок плиток в HUD: четыре пользовательские категории и «Система».
    pub const ALL: [Self; 5] = [
        Self::Video,
        Self::Pictures,
        Self::Music,
        Self::Documents,
        Self::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Видео",
            Self::Pictures => "Картинки",
            Self::Music => "Музыка",
            Self::Documents => "Документы",
            Self::System => "Система",
        }
    }
}

/// Живой счётчик содержимого одного тома. Заполняется фоновым сканером;
/// `done` выставляется только после полного обхода и служит признаком кэша.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DriveContentUsage {
    pub video_bytes: u64,
    pub pictures_bytes: u64,
    pub music_bytes: u64,
    pub documents_bytes: u64,
    pub system_bytes: u64,
    pub done: bool,
}

impl DriveContentUsage {
    pub fn bytes_for(&self, category: ContentCategory) -> u64 {
        match category {
            ContentCategory::Video => self.video_bytes,
            ContentCategory::Pictures => self.pictures_bytes,
            ContentCategory::Music => self.music_bytes,
            ContentCategory::Documents => self.documents_bytes,
            ContentCategory::System => self.system_bytes,
        }
    }

    pub fn user_total_bytes(&self) -> u64 {
        self.video_bytes
            .saturating_add(self.pictures_bytes)
            .saturating_add(self.music_bytes)
            .saturating_add(self.documents_bytes)
    }

    /// Самая крупная пользовательская категория (для crimson-подсветки).
    /// «Система» в выборе не участвует и подсвечивается отдельно.
    pub fn largest_user_category(&self) -> Option<ContentCategory> {
        [
            ContentCategory::Video,
            ContentCategory::Pictures,
            ContentCategory::Music,
            ContentCategory::Documents,
        ]
        .into_iter()
        .filter(|category| self.bytes_for(*category) > 0)
        .max_by_key(|category| self.bytes_for(*category))
    }

    pub fn share_percent(&self, category: ContentCategory, used_bytes: u64) -> f32 {
        if used_bytes == 0 {
            return 0.0;
        }
        (self.bytes_for(category) as f64 / used_bytes as f64 * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// Том + (если воркер уже ответил) его SMART-телеметрия и разбивка содержимого.
#[derive(Clone, Debug)]
pub struct DriveTelemetry {
    pub volume: VolumeTelemetry,
    pub smart: Option<SmartInfo>,
    /// Живой снимок содержимого тома (обновляется фоновым сканером).
    pub content: DriveContentUsage,
    /// Идёт ли сейчас фоновый обход именно этого тома.
    pub content_scanning: bool,
}

/// Важность диагностического предупреждения. Порядок объявления задаёт
/// приоритет сортировки в панели: критические → предупреждения → заметки.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

/// Быстрый переход из рекомендации диагностики к встроенному инструменту
/// VOID_CLEANER. Набор действий крепится к конкретному предупреждению.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticAction {
    AnalyzeSpace,
    FindDuplicates,
    CleanJunk,
    CleanTails,
}

/// Одно структурированное сообщение движка диагностики.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticAlert {
    pub severity: Severity,
    /// Короткий технический ярлык строки (`SMART`, `РЕСУРС SSD`, …).
    pub title: &'static str,
    /// Буква диска для бейджа слева; `None` у общесистемных заметок.
    pub drive: Option<char>,
    /// Развёрнутое русское пояснение для пользователя.
    pub message: String,
    /// Кнопки быстрых переходов, показываемые рядом с рекомендацией.
    pub actions: &'static [DiagnosticAction],
}

/// Живая память и аптайм, читаемые через Win32 при каждом сэмпле.
#[derive(Clone, Debug, Default)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub available_bytes: u64,
    /// Загрузка ОЗУ в процентах по версии `GlobalMemoryStatusEx`.
    pub load_percent: u32,
    pub pagefile_total_bytes: u64,
    pub pagefile_free_bytes: u64,
    pub uptime_seconds: u64,
}

impl MemoryInfo {
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn used_gib(&self) -> f32 {
        self.used_bytes() as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn total_gib(&self) -> f32 {
        self.total_bytes as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn pagefile_used_bytes(&self) -> u64 {
        self.pagefile_total_bytes
            .saturating_sub(self.pagefile_free_bytes)
    }

    pub fn pagefile_used_gib(&self) -> f32 {
        self.pagefile_used_bytes() as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn pagefile_total_gib(&self) -> f32 {
        self.pagefile_total_bytes as f32 / (1024.0 * 1024.0 * 1024.0)
    }

    /// Аптайм в формате (дни, часы, минуты).
    pub fn uptime_parts(&self) -> (u64, u64, u64) {
        let total_minutes = self.uptime_seconds / 60;
        (
            total_minutes / (24 * 60),
            (total_minutes / 60) % 24,
            total_minutes % 60,
        )
    }
}

/// Статическая сводка оборудования и ОС, собирается один раз воркером.
#[derive(Clone, Debug, Default)]
pub struct HardwareInfo {
    pub cpu_name: String,
    pub cpu_cores: u32,
    pub cpu_threads: u32,
    pub gpu_name: String,
    pub gpu_vram_bytes: u64,
    pub gpu_driver: String,
    pub motherboard: String,
    pub os_name: String,
    pub os_version: String,
    pub os_build: String,
    pub os_arch: String,
}

impl HardwareInfo {
    pub fn loaded(&self) -> bool {
        !self.cpu_name.is_empty() || !self.os_name.is_empty() || !self.gpu_name.is_empty()
    }

    pub fn gpu_vram_gib(&self) -> f32 {
        self.gpu_vram_bytes as f32 / (1024.0 * 1024.0 * 1024.0)
    }
}

/// Результат фонового опроса PowerShell: оборудование + SMART по буквам дисков.
struct SmartUpdate {
    hardware: HardwareInfo,
    smart: HashMap<char, SmartInfo>,
    note: Option<String>,
    timestamp: String,
}

// ---------------------------------------------------------------------------
// Платформенный слой Win32 (без новых крейтов)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod platform {
    use super::{MemoryInfo, VolumeTelemetry};
    use std::ffi::c_void;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    /// `MEMORYSTATUSEX` из Win32 API. Раскладка должна в точности совпадать
    /// с системной структурой: `dwLength` обязателен и равен 64.
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        _ull_total_virtual: u64,
        _ull_avail_virtual: u64,
        _ull_avail_extended_virtual: u64,
    }

    type GlobalMemoryStatusExFn = unsafe extern "system" fn(*mut MemoryStatusEx) -> i32;
    type GetTickCount64Fn = unsafe extern "system" fn() -> u64;

    /// Ищет экспорт `kernel32.dll` по адресу. `GlobalMemoryStatusEx` и
    /// `GetTickCount64` живут в `Win32::System::SystemInformation`, фича
    /// которой в проекте не включена — поэтому берём их через `GetProcAddress`
    /// из уже включённого `Win32::System::LibraryLoader`.
    unsafe fn kernel32_proc<T: Copy>(name: &[u8]) -> Option<T> {
        let module_name: Vec<u16> = "kernel32.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        let address = unsafe { GetProcAddress(module, name.as_ptr()) }?;
        // SAFETY: `T` — сигнатура Win32-функции, адрес которой получен из
        // kernel32.dll; размеры указателя и `T` совпадают.
        Some(unsafe { std::mem::transmute_copy::<_, T>(&address) })
    }

    fn read_memory_status() -> Option<MemoryStatusEx> {
        let func: GlobalMemoryStatusExFn = unsafe { kernel32_proc(b"GlobalMemoryStatusEx\0") }?;
        let mut status = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            _ull_total_virtual: 0,
            _ull_avail_virtual: 0,
            _ull_avail_extended_virtual: 0,
        };
        // SAFETY: структура инициализирована, `dwLength` заполнен.
        let ok = unsafe { func(&mut status) };
        (ok != 0).then_some(status)
    }

    fn read_uptime_seconds() -> u64 {
        let Some(func): Option<GetTickCount64Fn> = (unsafe { kernel32_proc(b"GetTickCount64\0") })
        else {
            return 0;
        };
        // SAFETY: функция не принимает аргументов и не владеет памятью.
        let millis = unsafe { func() };
        millis / 1000
    }

    /// Мгновенный снимок логических томов через Win32.
    pub fn collect_volumes() -> Vec<VolumeTelemetry> {
        // SAFETY: GetLogicalDrives не принимает аргументов.
        let mask = unsafe { GetLogicalDrives() };
        let mut volumes = Vec::new();
        for index in 0..26_u32 {
            if mask & (1_u32 << index) == 0 {
                continue;
            }
            let letter = (b'A' + index as u8) as char;
            let root = format!("{letter}:\\");
            let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
            let mut free = 0_u64;
            let mut total = 0_u64;
            let mut total_free = 0_u64;
            // SAFETY: `wide` — нуль-терминированная строка, указатели валидны.
            let ok = unsafe {
                GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free)
            };
            if ok == 0 || total == 0 {
                continue;
            }
            let free = free.min(total);

            let mut label_buffer = [0_u16; 261];
            let mut fs_buffer = [0_u16; 261];
            let mut serial = 0_u32;
            let mut max_component = 0_u32;
            let mut flags = 0_u32;
            // SAFETY: буферы достаточного размера (MAX_PATH + 1), строки
            // нуль-терминированы; необязательные out-параметры валидны.
            let ok = unsafe {
                GetVolumeInformationW(
                    wide.as_ptr(),
                    label_buffer.as_mut_ptr(),
                    label_buffer.len() as u32,
                    &mut serial,
                    &mut max_component,
                    &mut flags,
                    fs_buffer.as_mut_ptr(),
                    fs_buffer.len() as u32,
                )
            };
            let (label, filesystem) = if ok != 0 {
                (wide_string(&label_buffer), wide_string(&fs_buffer))
            } else {
                (String::new(), String::new())
            };
            let mut sectors_per_cluster = 0_u32;
            let mut bytes_per_sector = 0_u32;
            let mut free_clusters = 0_u32;
            let mut total_clusters = 0_u32;
            // SAFETY: `wide` — нуль-терминированная строка, out-параметры валидны.
            let layout_ok = unsafe {
                GetDiskFreeSpaceW(
                    wide.as_ptr(),
                    &mut sectors_per_cluster,
                    &mut bytes_per_sector,
                    &mut free_clusters,
                    &mut total_clusters,
                )
            };
            let (cluster_bytes, sector_bytes) = if layout_ok != 0 {
                (
                    u64::from(sectors_per_cluster) * u64::from(bytes_per_sector),
                    u64::from(bytes_per_sector),
                )
            } else {
                (0, 0)
            };
            volumes.push(VolumeTelemetry {
                letter,
                root,
                label,
                filesystem,
                total_bytes: total,
                free_bytes: free,
                cluster_bytes,
                sector_bytes,
                serial,
            });
        }
        volumes
    }

    fn wide_string(buffer: &[u16]) -> String {
        let length = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..length])
            .trim()
            .to_string()
    }

    /// Мгновенный снимок ОЗУ, файла подкачки и аптайма.
    pub fn sample_memory() -> MemoryInfo {
        let Some(status) = read_memory_status() else {
            return MemoryInfo {
                uptime_seconds: read_uptime_seconds(),
                ..MemoryInfo::default()
            };
        };
        let total_phys = status.ull_total_phys;
        let avail_phys = status.ull_avail_phys.min(total_phys);
        let total_page = status.ull_total_page_file;
        let avail_page = status.ull_avail_page_file.min(total_page);
        // Вклад файла подкачки — превышение полного коммита над физической
        // памятью; занятая часть — коммит сверх занятой физической памяти.
        let pagefile_total = total_page.saturating_sub(total_phys);
        let commit_used = total_page.saturating_sub(avail_page);
        let phys_used = total_phys.saturating_sub(avail_phys);
        let pagefile_used = commit_used.saturating_sub(phys_used).min(pagefile_total);
        MemoryInfo {
            total_bytes: total_phys,
            available_bytes: avail_phys,
            load_percent: status.dw_memory_load.min(100),
            pagefile_total_bytes: pagefile_total,
            pagefile_free_bytes: pagefile_total.saturating_sub(pagefile_used),
            uptime_seconds: read_uptime_seconds(),
        }
    }

    /// Счётчики `GetSystemTimes`: (idle, kernel, user) в 100-нс единицах.
    pub fn read_system_times() -> Option<(u64, u64, u64)> {
        use windows_sys::Win32::Foundation::FILETIME;

        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = idle;
        let mut user = idle;
        // SAFETY: все три out-параметра указывают на валидные FILETIME.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        let to_u64 = |time: FILETIME| -> u64 {
            ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
        };
        Some((to_u64(idle), to_u64(kernel), to_u64(user)))
    }

    /// Неиспользуемый импорт `c_void` нужен только для совместимости типов
    /// `HMODULE` в некоторых версиях windows-sys.
    #[allow(dead_code)]
    fn _module_type_hint(_: *mut c_void) {}
}

#[cfg(not(windows))]
mod platform {
    use super::{MemoryInfo, VolumeTelemetry};

    pub fn collect_volumes() -> Vec<VolumeTelemetry> {
        Vec::new()
    }

    pub fn sample_memory() -> MemoryInfo {
        MemoryInfo::default()
    }

    pub fn read_system_times() -> Option<(u64, u64, u64)> {
        None
    }
}

// ---------------------------------------------------------------------------
// CPU-сэмплер
// ---------------------------------------------------------------------------

/// Разностный сэмплер загрузки CPU по `GetSystemTimes` (как в диспетчере
/// задач): загрузка = 1 − idle / (kernel + user).
#[derive(Default)]
struct CpuSampler {
    last: Option<(u64, u64, u64)>,
}

impl CpuSampler {
    fn new() -> Self {
        Self {
            last: platform::read_system_times(),
        }
    }

    fn sample(&mut self) -> Option<f32> {
        let current = platform::read_system_times()?;
        let previous = self.last.replace(current);
        let (idle_prev, kernel_prev, user_prev) = previous?;
        let idle_delta = current.0.saturating_sub(idle_prev);
        let kernel_delta = current.1.saturating_sub(kernel_prev);
        let user_delta = current.2.saturating_sub(user_prev);
        let total = kernel_delta.saturating_add(user_delta);
        if total == 0 {
            return None;
        }
        let busy = total.saturating_sub(idle_delta);
        Some(((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32)
    }
}

// ---------------------------------------------------------------------------
// Фоновый PowerShell-воркер: оборудование и SMART
// ---------------------------------------------------------------------------

/// Опрос оборудования и `Get-PhysicalDisk`/`Get-StorageReliabilityCounter`.
/// Намеренно без `Get-CimInstance Win32_DiskDrive` для каждого тома: один
/// проход по физическим дискам быстрее и не блокирует UI.
const POWERSHELL_SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [Console]::OutputEncoding
function Emit([string]$line) { [Console]::Out.WriteLine($line) }
function Clean([object]$value) { if ($null -eq $value) { return '' } return (([string]$value) -replace '\|', '/').Trim() }
try {
  $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
  if ($cpu) { Emit ('CPU|' + (Clean $cpu.Name) + '|' + [string]$cpu.NumberOfCores + '|' + [string]$cpu.NumberOfLogicalProcessors) }
  $gpu = Get-CimInstance Win32_VideoController | Sort-Object AdapterRAM -Descending | Select-Object -First 1
  if ($gpu) {
    $gpuName = Clean $gpu.Name
    $gpuRam = [uint64]0
    if ($null -ne $gpu.AdapterRAM) { try { $gpuRam = [uint64]$gpu.AdapterRAM } catch {} }
    # AdapterRAM — 32-битный: для карт > 4 ГБ берём 64-битный qwMemorySize из реестра.
    try {
      $adapterClass = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
      foreach ($adapterKey in Get-ChildItem -Path $adapterClass -ErrorAction SilentlyContinue) {
        $adapter = Get-ItemProperty -Path $adapterKey.PSPath -ErrorAction SilentlyContinue
        if ($null -eq $adapter) { continue }
        $desc = Clean $adapter.DriverDesc
        if ($desc -eq '') { continue }
        if (($desc -ne $gpuName) -and ($gpuName -notlike ('*' + $desc + '*')) -and ($desc -notlike ('*' + $gpuName + '*'))) { continue }
        $raw = $adapter.'HardwareInformation.qwMemorySize'
        if ($null -eq $raw) { continue }
        try {
          if ($raw -is [byte[]]) {
            if ($raw.Length -ge 8) {
              $bytes = [BitConverter]::ToUInt64($raw, 0)
              if ($bytes -gt $gpuRam) { $gpuRam = [uint64]$bytes }
            }
          } else {
            $bytes = [uint64]$raw
            if ($bytes -gt $gpuRam) { $gpuRam = $bytes }
          }
        } catch {}
      }
    } catch {}
    Emit ('GPU|' + $gpuName + '|' + [string]$gpuRam + '|' + (Clean $gpu.DriverVersion))
  }
  $board = Get-CimInstance Win32_BaseBoard | Select-Object -First 1
  if ($board) { Emit ('MB|' + (Clean $board.Manufacturer) + '|' + (Clean $board.Product)) }
  $os = Get-CimInstance Win32_OperatingSystem | Select-Object -First 1
  if ($os) { Emit ('OS|' + (Clean $os.Caption) + '|' + (Clean $os.Version) + '|' + (Clean $os.BuildNumber) + '|' + (Clean $os.OSArchitecture)) }
} catch {}
$logical = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3' -ErrorAction SilentlyContinue)
foreach ($volume in $logical) {
  $letter = [string]$volume.DeviceID
  if ($letter.Length -lt 1) { continue }
  $letter = $letter.Substring(0, 1)
  $model = ''; $bus = ''; $media = ''; $health = ''; $temp = ''; $wear = ''
  $hours = ''; $readErr = ''; $writeErr = ''; $readUnc = ''; $writeUnc = ''
  $size = ''; $firmware = ''; $partition = ''
  try {
    $disk = Get-Partition -DriveLetter $letter -ErrorAction Stop |
      Get-Disk -ErrorAction Stop |
      Select-Object -First 1
    if ($disk) {
      $partition = Clean $disk.PartitionStyle
      $physical = $disk | Get-PhysicalDisk -ErrorAction SilentlyContinue | Select-Object -First 1
      if ($physical) {
        $model = Clean $physical.FriendlyName
        $bus = Clean $physical.BusType
        $media = Clean $physical.MediaType
        $health = Clean $physical.HealthStatus
        $size = [string]$physical.Size
        $firmware = Clean $physical.FirmwareVersion
        try {
          $counter = $physical | Get-StorageReliabilityCounter -ErrorAction Stop
          if ($counter) {
            if ($null -ne $counter.Temperature) { $temp = [string]$counter.Temperature }
            if ($null -ne $counter.Wear) { $wear = [string]$counter.Wear }
            if ($null -ne $counter.PowerOnHours) { $hours = [string]$counter.PowerOnHours }
            if ($null -ne $counter.ReadErrorsTotal) { $readErr = [string]$counter.ReadErrorsTotal }
            if ($null -ne $counter.WriteErrorsTotal) { $writeErr = [string]$counter.WriteErrorsTotal }
            if ($null -ne $counter.ReadErrorsUncorrected) { $readUnc = [string]$counter.ReadErrorsUncorrected }
            if ($null -ne $counter.WriteErrorsUncorrected) { $writeUnc = [string]$counter.WriteErrorsUncorrected }
          }
        } catch {}
      }
    }
  } catch {}
  Emit ('DISK|' + (Clean $letter) + '|' + $model + '|' + $bus + '|' + $media + '|' + $health + '|' +
    $temp + '|' + $wear + '|' + $hours + '|' + $readErr + '|' + $writeErr + '|' + $readUnc + '|' +
    $writeUnc + '|' + $size + '|' + $firmware + '|' + $partition)
}
"#;

/// Разбирает stdout PowerShell. Вынесено отдельно, чтобы не смешивать
/// парсинг с запуском процесса.
fn parse_smart_output(stdout: &str) -> (HardwareInfo, HashMap<char, SmartInfo>) {
    let mut hardware = HardwareInfo::default();
    let mut smart = HashMap::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.trim().split('|').collect();
        match parts.first().copied() {
            Some("CPU") => {
                hardware.cpu_name = field(&parts, 1);
                hardware.cpu_cores = field(&parts, 2).parse().unwrap_or(0);
                hardware.cpu_threads = field(&parts, 3).parse().unwrap_or(0);
            }
            Some("GPU") => {
                hardware.gpu_name = field(&parts, 1);
                hardware.gpu_vram_bytes = field(&parts, 2).parse().unwrap_or(0);
                hardware.gpu_driver = field(&parts, 3);
            }
            Some("MB") => {
                let manufacturer = field(&parts, 1);
                let product = field(&parts, 2);
                hardware.motherboard = match (manufacturer.is_empty(), product.is_empty()) {
                    (false, false) => format!("{manufacturer} {product}"),
                    (false, true) => manufacturer,
                    (true, false) => product,
                    (true, true) => String::new(),
                };
            }
            Some("OS") => {
                hardware.os_name = field(&parts, 1);
                hardware.os_version = field(&parts, 2);
                hardware.os_build = field(&parts, 3);
                hardware.os_arch = field(&parts, 4);
            }
            Some("DISK") => {
                let Some(letter) = field(&parts, 1).chars().next() else {
                    continue;
                };
                let media_text = field(&parts, 4);
                let bus_text = field(&parts, 3);
                let wear_used = parse_u64(field(&parts, 7));
                smart.insert(
                    letter.to_ascii_uppercase(),
                    SmartInfo {
                        model: field(&parts, 2),
                        bus: bus_text.clone(),
                        media: parse_media(&bus_text, &media_text),
                        health: parse_health(&field(&parts, 5)),
                        temperature_c: parse_u64(field(&parts, 6))
                            .filter(|value| (1..=150).contains(value))
                            .map(|value| value as u32),
                        wear_remaining_percent: wear_used
                            .map(|used| 100_u8.saturating_sub(used.min(100) as u8)),
                        power_on_hours: parse_u64(field(&parts, 8)),
                        read_errors: parse_u64(field(&parts, 9)),
                        write_errors: parse_u64(field(&parts, 10)),
                        uncorrected_read_errors: parse_u64(field(&parts, 11)),
                        uncorrected_write_errors: parse_u64(field(&parts, 12)),
                        size_bytes: parse_u64(field(&parts, 13)),
                        firmware: field(&parts, 14),
                        partition_style: field(&parts, 15),
                    },
                );
            }
            _ => {}
        }
    }
    (hardware, smart)
}

fn field(parts: &[&str], index: usize) -> String {
    parts
        .get(index)
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn parse_u64(text: String) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    text.parse::<u64>().ok()
}

fn parse_media(bus: &str, media: &str) -> MediaKind {
    let bus_lower = bus.to_ascii_lowercase();
    let media_lower = media.to_ascii_lowercase();
    if bus_lower.contains("nvme") {
        MediaKind::Nvme
    } else if media_lower.contains("ssd") {
        MediaKind::Ssd
    } else if media_lower.contains("hdd") {
        MediaKind::Hdd
    } else if bus_lower.contains("usb") {
        MediaKind::Usb
    } else {
        MediaKind::Unknown
    }
}

fn parse_health(text: &str) -> SmartHealth {
    match text.trim().to_ascii_lowercase().as_str() {
        "healthy" | "ok" => SmartHealth::Ok,
        "warning" => SmartHealth::Warning,
        "unhealthy" | "critical" => SmartHealth::Critical,
        _ => SmartHealth::Unknown,
    }
}

#[cfg(windows)]
fn collect_smart_blocking() -> SmartUpdate {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            POWERSHELL_SCRIPT,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            return SmartUpdate {
                hardware: HardwareInfo::default(),
                smart: HashMap::new(),
                note: Some(format!("Не удалось запустить PowerShell: {error}")),
                timestamp,
            };
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (hardware, smart) = parse_smart_output(&stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let note = if !output.status.success() && hardware.cpu_name.is_empty() && smart.is_empty() {
        let detail = stderr.trim();
        Some(if detail.is_empty() {
            format!("PowerShell завершился с кодом {:?}", output.status.code())
        } else {
            format!("SMART недоступен: {}", truncate_text(detail, 160))
        })
    } else if smart.is_empty() {
        Some("SMART-счётчики недоступны для этих накопителей.".to_string())
    } else {
        None
    };
    SmartUpdate {
        hardware,
        smart,
        note,
        timestamp,
    }
}

#[cfg(not(windows))]
fn collect_smart_blocking() -> SmartUpdate {
    SmartUpdate {
        hardware: HardwareInfo::default(),
        smart: HashMap::new(),
        note: Some("SMART и опрос оборудования доступны только в Windows.".to_string()),
        timestamp: chrono::Local::now().format("%H:%M:%S").to_string(),
    }
}

fn truncate_text(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for character in text.chars() {
        if out.len() + character.len_utf8() > limit {
            out.push('…');
            break;
        }
        out.push(character);
    }
    out
}

// ---------------------------------------------------------------------------
// Фоновый сканер содержимого томов: пользовательские категории vs «Система»
// ---------------------------------------------------------------------------

/// Каталоги, которые никогда не попадают в пользовательские категории.
/// Сравнение регистронезависимое: `Windows`, `windows` и `WINDOWS` — одно и то же.
const SYSTEM_DIR_NAMES: &[&str] = &[
    "Windows",
    "WinSxS",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "AppData",
    "$RECYCLE.BIN",
    "System Volume Information",
    "Recovery",
    "PerfLogs",
    "MSOCache",
    "$WINDOWS.~BT",
];

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "webm", "flv", "m4v", "ts", "mpg", "mpeg",
];
const PICTURE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "heic", "heif", "raw", "cr2", "nef", "arw", "tiff",
    "svg",
];
const MUSIC_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "aac", "m4a", "wma", "opus", "alac",
];
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "md", "epub", "fb2", "csv",
];

const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

fn is_system_dir_name(name: &str) -> bool {
    SYSTEM_DIR_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

fn extension_matches(extension: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

/// Классифицирует файл по расширению. `None` — файл не относится ни к одной
/// из пяти учитываемых категорий (архивы, установщики, игры и т. п.).
fn classify_user_extension(extension: &str) -> Option<ContentCategory> {
    if extension_matches(extension, VIDEO_EXTENSIONS) {
        Some(ContentCategory::Video)
    } else if extension_matches(extension, PICTURE_EXTENSIONS) {
        Some(ContentCategory::Pictures)
    } else if extension_matches(extension, MUSIC_EXTENSIONS) {
        Some(ContentCategory::Music)
    } else if extension_matches(extension, DOCUMENT_EXTENSIONS) {
        Some(ContentCategory::Documents)
    } else {
        None
    }
}

#[cfg(windows)]
fn file_attributes(metadata: &std::fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes()
}

#[cfg(not(windows))]
fn file_attributes(_metadata: &std::fs::Metadata) -> u32 {
    0
}

/// Файлы с атрибутом `FILE_ATTRIBUTE_SYSTEM` (`pagefile.sys`, `hiberfil.sys`,
/// `swapfile.sys` и др.) учитываются только в «Системе».
fn is_system_file(metadata: &std::fs::Metadata) -> bool {
    file_attributes(metadata) & FILE_ATTRIBUTE_SYSTEM != 0
}

/// Точки повторной обработки (симлинки, junction-точки) не обходим, чтобы
/// не зациклиться и не посчитать один и тот же файл дважды.
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    file_attributes(metadata) & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.file_type().is_symlink()
}

/// Аккумулятор одного прохода. Локальные счётчики сбрасываются в общую
/// `Arc<Mutex<…>>`-карту по мере обхода, поэтому UI видит живые байты.
struct ContentScanner<'a> {
    letter: char,
    shared: &'a Arc<Mutex<HashMap<char, DriveContentUsage>>>,
    cancel: &'a AtomicBool,
    usage: DriveContentUsage,
    pending: u32,
    last_flush: Instant,
}

impl<'a> ContentScanner<'a> {
    fn new(
        letter: char,
        shared: &'a Arc<Mutex<HashMap<char, DriveContentUsage>>>,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            letter,
            shared,
            cancel,
            usage: DriveContentUsage::default(),
            pending: 0,
            last_flush: Instant::now(),
        }
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn flush(&mut self) {
        self.pending = 0;
        self.last_flush = Instant::now();
        if let Ok(mut map) = self.shared.lock() {
            map.insert(self.letter, self.usage.clone());
        }
    }

    fn maybe_flush(&mut self) {
        self.pending = self.pending.saturating_add(1);
        if self.pending >= 64 || self.last_flush.elapsed() >= Duration::from_millis(120) {
            self.flush();
        }
    }

    fn add_system(&mut self, bytes: u64) {
        self.usage.system_bytes = self.usage.system_bytes.saturating_add(bytes);
        self.maybe_flush();
    }

    fn add_user(&mut self, category: ContentCategory, bytes: u64) {
        match category {
            ContentCategory::Video => {
                self.usage.video_bytes = self.usage.video_bytes.saturating_add(bytes);
            }
            ContentCategory::Pictures => {
                self.usage.pictures_bytes = self.usage.pictures_bytes.saturating_add(bytes);
            }
            ContentCategory::Music => {
                self.usage.music_bytes = self.usage.music_bytes.saturating_add(bytes);
            }
            ContentCategory::Documents => {
                self.usage.documents_bytes = self.usage.documents_bytes.saturating_add(bytes);
            }
            ContentCategory::System => {
                self.usage.system_bytes = self.usage.system_bytes.saturating_add(bytes);
            }
        }
        self.maybe_flush();
    }

    /// Классифицирует файл: системный атрибут важнее расширения.
    fn account_file(&mut self, metadata: &std::fs::Metadata, extension: Option<&str>) {
        let bytes = metadata.len();
        if is_system_file(metadata) {
            self.add_system(bytes);
        } else if let Some(category) = extension.and_then(classify_user_extension) {
            self.add_user(category, bytes);
        }
    }

    /// Обход пользовательской части тома. При встрече системного каталога
    /// на любой глубине он целиком уходит в «Систему» и не обходится как
    /// пользовательский.
    fn scan_tree(&mut self, root: &Path) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            if self.stopped() {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if self.stopped() {
                    return;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let path = entry.path();
                if metadata.is_dir() {
                    if is_reparse_point(&metadata) {
                        continue;
                    }
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if is_system_dir_name(&name) {
                        // WinSxS состоит из жёстких ссылок и огромного числа
                        // вложенных каталогов: считаем только файлы верхнего
                        // уровня, не тратя время на глубокий обход.
                        self.measure_system_dir(&path, !name.eq_ignore_ascii_case("WinSxS"));
                    } else {
                        stack.push(path);
                    }
                } else if metadata.is_file() {
                    let extension = path
                        .extension()
                        .and_then(|value| value.to_str())
                        .map(str::to_owned);
                    self.account_file(&metadata, extension.as_deref());
                }
            }
        }
    }

    /// Суммирует системный каталог в `system_bytes`. `deep == false` — только
    /// файлы верхнего уровня (для WinSxS); вложенные каталоги и их содержимое
    /// не обходятся.
    fn measure_system_dir(&mut self, directory: &Path, deep: bool) {
        if !deep {
            self.measure_system_shallow(directory);
            return;
        }
        let mut stack = vec![directory.to_path_buf()];
        while let Some(current) = stack.pop() {
            if self.stopped() {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                if self.stopped() {
                    return;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if metadata.is_dir() {
                    if is_reparse_point(&metadata) {
                        continue;
                    }
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.eq_ignore_ascii_case("WinSxS") {
                        self.measure_system_shallow(&entry.path());
                    } else {
                        stack.push(entry.path());
                    }
                } else if metadata.is_file() {
                    self.add_system(metadata.len());
                }
            }
        }
    }

    fn measure_system_shallow(&mut self, directory: &Path) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if self.stopped() {
                return;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_file() {
                self.add_system(metadata.len());
            }
        }
    }

    fn finish(mut self) -> DriveContentUsage {
        self.usage.done = true;
        self.flush();
        self.usage
    }
}

/// Полный проход по корню тома. Возвращает итог с `done = true`; промежуточные
/// значения уже лежат в общей карте, поэтому карточки обновляются на лету.
fn scan_drive_root(
    root: &str,
    letter: char,
    shared: &Arc<Mutex<HashMap<char, DriveContentUsage>>>,
    cancel: &AtomicBool,
) -> DriveContentUsage {
    let mut scanner = ContentScanner::new(letter, shared, cancel);
    scanner.scan_tree(Path::new(root));
    scanner.finish()
}

/// Дескриптор запущенного сканирования: общая карта для UI, счётчик живых
/// потоков и флаг отмены для ручного обновления.
struct ContentScanHandle {
    shared: Arc<Mutex<HashMap<char, DriveContentUsage>>>,
    active: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
}

fn start_content_scan(roots: &[(char, String)]) -> Option<ContentScanHandle> {
    if roots.is_empty() {
        return None;
    }
    let mut initial = HashMap::new();
    for (letter, _) in roots {
        initial.insert(*letter, DriveContentUsage::default());
    }
    let shared = Arc::new(Mutex::new(initial));
    let cancel = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(roots.len()));
    for (letter, root) in roots {
        let shared = Arc::clone(&shared);
        let cancel = Arc::clone(&cancel);
        let active_worker = Arc::clone(&active);
        let letter = *letter;
        let root = root.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("disk-content-{letter}"))
            .spawn(move || {
                let usage = scan_drive_root(&root, letter, &shared, &cancel);
                if let Ok(mut map) = shared.lock() {
                    map.insert(letter, usage);
                }
                active_worker.fetch_sub(1, Ordering::Relaxed);
            });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::Relaxed);
        }
    }
    Some(ContentScanHandle {
        shared,
        active,
        cancel,
    })
}

// ---------------------------------------------------------------------------
// Состояние монитора для GUI
// ---------------------------------------------------------------------------

/// Всё состояние подвкладки «МОНИТОР СИСТЕМЫ»: мгновенный Win32-снимок,
/// истории CPU/RAM, кэш SMART и фоновый воркер.
pub struct DiskMonitorState {
    pub volumes: Vec<VolumeTelemetry>,
    pub memory: MemoryInfo,
    pub cpu_percent: f32,
    pub cpu_history: VecDeque<f32>,
    pub ram_history: VecDeque<f32>,
    pub hardware: HardwareInfo,
    pub smart: HashMap<char, SmartInfo>,
    pub elevated: bool,
    /// Выбранный пользователем диск для правого Инспектора.
    pub selected: Option<char>,
    /// Идёт ли фоновый опрос оборудования/SMART прямо сейчас.
    pub worker_running: bool,
    /// Хотя бы один фоновый ответ уже получен (успешный или нет).
    pub smart_loaded: bool,
    /// Последнее сообщение монитора (ошибка или подсказка).
    pub status: Option<(String, bool)>,
    /// Время последнего успешного обновления SMART.
    pub last_smart_update: Option<String>,
    baseline_loaded: bool,
    cpu: CpuSampler,
    last_sample: Option<Instant>,
    rx: Option<Receiver<SmartUpdate>>,
    /// Общий снапшот фонового сканера содержимого томов.
    content_scan: Option<ContentScanHandle>,
    /// Сканирование запускается один раз за сессию; сбрасывается только
    /// ручным обновлением (`refresh_content_scan`).
    content_scan_started: bool,
}

impl DiskMonitorState {
    /// Дешёвая инициализация без Win32-вызовов: снимок тома/ОЗУ снимается
    /// лениво при первом открытии подвкладки (`ensure_baseline`).
    pub fn new() -> Self {
        Self {
            volumes: Vec::new(),
            memory: MemoryInfo::default(),
            cpu_percent: 0.0,
            cpu_history: VecDeque::with_capacity(HISTORY_LEN),
            ram_history: VecDeque::with_capacity(HISTORY_LEN),
            hardware: HardwareInfo::default(),
            smart: HashMap::new(),
            elevated: false,
            selected: None,
            worker_running: false,
            smart_loaded: false,
            status: None,
            last_smart_update: None,
            baseline_loaded: false,
            cpu: CpuSampler::default(),
            last_sample: None,
            rx: None,
            content_scan: None,
            content_scan_started: false,
        }
    }

    /// Мгновенный снимок томов, ОЗУ, аптайма и прав. Вызывается при первом
    /// показе монитора и гарантирует отсутствие ожидания PowerShell.
    pub fn ensure_baseline(&mut self) {
        if self.baseline_loaded {
            return;
        }
        self.baseline_loaded = true;
        self.volumes = platform::collect_volumes();
        self.memory = platform::sample_memory();
        self.elevated = crate::system::is_elevated();
        self.cpu = CpuSampler::new();
        self.last_sample = None;
        if self
            .selected
            .is_none_or(|letter| !self.volumes.iter().any(|volume| volume.letter == letter))
        {
            self.selected = self.volumes.first().map(|volume| volume.letter);
        }
    }

    /// Ручное обновление томов (свободное место) перед опросом SMART.
    fn refresh_volumes(&mut self) {
        let fresh = platform::collect_volumes();
        if fresh.is_empty() && !self.volumes.is_empty() {
            return;
        }
        self.volumes = fresh;
        if self
            .selected
            .is_none_or(|letter| !self.volumes.iter().any(|volume| volume.letter == letter))
        {
            self.selected = self.volumes.first().map(|volume| volume.letter);
        }
    }

    /// Живой тик: раз в 350 мс обновляет ОЗУ/CPU/истории и забирает результат
    /// фонового воркера. Должен вызываться только при видимом мониторе.
    pub fn tick(&mut self) {
        self.poll_worker();
        if !self.baseline_loaded {
            self.ensure_baseline();
        }
        let now = Instant::now();
        let due = self
            .last_sample
            .is_none_or(|last| now.duration_since(last) >= SAMPLE_INTERVAL);
        if !due {
            return;
        }
        self.last_sample = Some(now);
        self.memory = platform::sample_memory();
        if let Some(load) = self.cpu.sample() {
            self.cpu_percent = load;
            push_history(&mut self.cpu_history, load);
            push_history(&mut self.ram_history, self.memory.load_percent as f32);
        }
    }

    /// Фаза между сэмплами (0…1): позволяет спарклайнам плавно скользить
    /// к следующей точке между обновлениями истории.
    pub fn sample_phase(&self) -> f32 {
        self.last_sample.map_or(0.0, |last| {
            (last.elapsed().as_secs_f64() / SAMPLE_INTERVAL.as_secs_f64()).clamp(0.0, 1.0) as f32
        })
    }

    /// Запускает фоновый обход всех томов один раз за сессию. Повторные
    /// вызовы (повторный вход на подвкладку) ничего не перезапускают.
    pub fn ensure_content_scan(&mut self) {
        if self.content_scan_started {
            return;
        }
        self.refresh_content_scan();
    }

    /// Ручной перезапуск сканера содержимого: отменяет прошлый проход и
    /// запускает новый по актуальному списку томов.
    pub fn refresh_content_scan(&mut self) {
        self.content_scan_started = true;
        if let Some(previous) = self.content_scan.take() {
            previous.cancel.store(true, Ordering::Relaxed);
        }
        let roots: Vec<(char, String)> = self
            .volumes
            .iter()
            .filter(|volume| !volume.root.is_empty())
            .map(|volume| (volume.letter, volume.root.clone()))
            .collect();
        self.content_scan = start_content_scan(&roots);
    }

    /// Идёт ли фоновый обход содержимого хотя бы одного тома.
    pub fn content_scan_running(&self) -> bool {
        self.content_scan()
            .is_some_and(|handle| handle.active.load(Ordering::Relaxed) > 0)
    }

    /// Текущие счётчики содержимого конкретного тома.
    pub fn content_usage_for(&self, letter: char) -> DriveContentUsage {
        self.content_snapshot()
            .remove(&letter.to_ascii_uppercase())
            .unwrap_or_default()
    }

    fn content_scan(&self) -> Option<&ContentScanHandle> {
        self.content_scan.as_ref()
    }

    fn content_snapshot(&self) -> HashMap<char, DriveContentUsage> {
        self.content_scan()
            .and_then(|handle| handle.shared.lock().ok().map(|map| map.clone()))
            .unwrap_or_default()
    }

    /// Запускает фоновый опрос SMART и оборудования. Повторный запуск во
    /// время уже идущего опроса игнорируется.
    pub fn refresh_smart(&mut self) {
        if !self.baseline_loaded {
            self.ensure_baseline();
        }
        self.refresh_volumes();
        self.memory = platform::sample_memory();
        if self.worker_running {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("disk-health-smart".to_string())
            .spawn(move || {
                let update = collect_smart_blocking();
                let _ = tx.send(update);
            });
        match spawned {
            Ok(_) => {
                self.rx = Some(rx);
                self.worker_running = true;
                self.status = Some(("Опрос SMART и оборудования…".to_string(), false));
            }
            Err(error) => {
                self.worker_running = false;
                self.status = Some((
                    format!("Не удалось запустить фоновый опрос SMART: {error}"),
                    true,
                ));
            }
        }
    }

    /// Неблокирующая проверка результата воркера. Возвращает `true`, если
    /// состояние SMART/оборудования обновилось.
    pub fn poll_worker(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(update) => {
                self.rx = None;
                self.worker_running = false;
                self.smart_loaded = true;
                if update.hardware.loaded() {
                    self.hardware = update.hardware;
                }
                self.smart = update.smart;
                self.last_smart_update = Some(update.timestamp);
                if let Some(note) = update.note {
                    self.status = Some((note.clone(), true));
                    if self.smart.is_empty() {
                        self.status = Some((note, false));
                    }
                } else {
                    self.status = Some((
                        format!("SMART обновлён, накопителей: {}", self.smart.len()),
                        false,
                    ));
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                self.worker_running = false;
                self.smart_loaded = true;
                self.status = Some((
                    "Фоновый опрос SMART завершился без ответа.".to_string(),
                    true,
                ));
                true
            }
        }
    }

    pub fn select_drive(&mut self, letter: char) {
        self.selected = Some(letter.to_ascii_uppercase());
    }

    /// Все тома с их SMART-данными (для отрисовки карточек).
    pub fn drives(&self) -> Vec<DriveTelemetry> {
        let running = self.content_scan_running();
        let content = self.content_snapshot();
        self.volumes
            .iter()
            .map(|volume| self.drive_telemetry(volume, &content, running))
            .collect()
    }

    /// Выбранный диск для правого Инспектора.
    pub fn selected_drive(&self) -> Option<DriveTelemetry> {
        let letter = self.selected?;
        let running = self.content_scan_running();
        let content = self.content_snapshot();
        self.volumes
            .iter()
            .find(|volume| volume.letter == letter)
            .map(|volume| self.drive_telemetry(volume, &content, running))
    }

    fn drive_telemetry(
        &self,
        volume: &VolumeTelemetry,
        content: &HashMap<char, DriveContentUsage>,
        scan_running: bool,
    ) -> DriveTelemetry {
        let usage = content.get(&volume.letter).cloned().unwrap_or_default();
        let content_scanning = scan_running && !usage.done;
        DriveTelemetry {
            volume: volume.clone(),
            smart: self.smart.get(&volume.letter).cloned(),
            content: usage,
            content_scanning,
        }
    }

    /// Число накопителей с проблемным SMART (ВНИМАНИЕ/КРИТИЧНО).
    pub fn problem_drives(&self) -> usize {
        self.smart
            .values()
            .filter(|info| matches!(info.health, SmartHealth::Warning | SmartHealth::Critical))
            .count()
    }

    /// Анализирует SMART, температуру, износ SSD, свободное место и ОЗУ,
    /// возвращая отсортированный список предупреждений для панели
    /// «ДИАГНОСТИКА И ПРЕДУПРЕЖДЕНИЯ». Информационные заметки идут последними.
    pub fn diagnostics(&self) -> Vec<DiagnosticAlert> {
        let mut alerts: Vec<DiagnosticAlert> = Vec::new();
        let drives = self.drives();

        for drive in &drives {
            let letter = drive.volume.letter;
            let mount = drive.volume.mount_name();
            let smart = drive.smart.as_ref();

            // 1. SMART-здоровье и счётчики ошибок чтения/записи.
            if let Some(info) = smart {
                let bad_health =
                    matches!(info.health, SmartHealth::Warning | SmartHealth::Critical);
                let errors = info
                    .read_errors
                    .unwrap_or(0)
                    .saturating_add(info.write_errors.unwrap_or(0))
                    .saturating_add(info.uncorrected_read_errors.unwrap_or(0))
                    .saturating_add(info.uncorrected_write_errors.unwrap_or(0));
                if bad_health || errors > 0 {
                    alerts.push(DiagnosticAlert {
                        severity: Severity::Critical,
                        title: "SMART",
                        drive: Some(letter),
                        message: format!(
                            "Критическое состояние SMART на диске {mount} — рекомендуется немедленно создать резервную копию данных"
                        ),
                        actions: &[],
                    });
                }

                // 2. Остаток ресурса SSD/NVMe.
                let is_ssd = matches!(info.media, MediaKind::Ssd | MediaKind::Nvme);
                if is_ssd {
                    if let Some(remaining) = info.wear_remaining_percent {
                        if remaining < 10 {
                            alerts.push(DiagnosticAlert {
                                severity: Severity::Critical,
                                title: "РЕСУРС SSD",
                                drive: Some(letter),
                                message: format!(
                                    "Высокий износ ячеек SSD на диске {mount} — ресурс подходит к концу"
                                ),
                                actions: &[],
                            });
                        } else if remaining < 20 {
                            alerts.push(DiagnosticAlert {
                                severity: Severity::Warning,
                                title: "РЕСУРС SSD",
                                drive: Some(letter),
                                message: format!(
                                    "Износ ячеек SSD на диске {mount} — осталось {remaining}% ресурса, рекомендуется заменить накопитель"
                                ),
                                actions: &[],
                            });
                        }
                    }
                }

                // 3. Температура накопителя.
                if let Some(temperature) = info.temperature_c {
                    if temperature >= 62 {
                        alerts.push(DiagnosticAlert {
                            severity: Severity::Critical,
                            title: "ТЕМПЕРАТУРА",
                            drive: Some(letter),
                            message: format!(
                                "Перегрев накопителя на диске {mount} — {temperature} °C, проверьте охлаждение"
                            ),
                            actions: &[],
                        });
                    } else if temperature >= 52 {
                        alerts.push(DiagnosticAlert {
                            severity: Severity::Warning,
                            title: "ТЕМПЕРАТУРА",
                            drive: Some(letter),
                            message: format!(
                                "Повышенный нагрев накопителя на диске {mount} — {temperature} °C (порог 52 °C), проверьте охлаждение"
                            ),
                            actions: &[],
                        });
                    }
                }
            }

            // 4. Критически мало свободного места.
            let is_ssd =
                smart.is_some_and(|info| matches!(info.media, MediaKind::Ssd | MediaKind::Nvme));
            let used = drive.volume.used_percent();
            if letter.eq_ignore_ascii_case(&'C') && used >= 90.0 {
                alerts.push(DiagnosticAlert {
                    severity: Severity::Warning,
                    title: "МЕСТО",
                    drive: Some(letter),
                    message: format!(
                        "На системном диске {mount} мало свободного места — рекомендуется проверить кэш в «Очистке мусора» или «Анализе места»."
                    ),
                    actions: &[
                        DiagnosticAction::CleanJunk,
                        DiagnosticAction::AnalyzeSpace,
                    ],
                });
            }
            if is_ssd && used >= 90.0 {
                alerts.push(DiagnosticAlert {
                    severity: Severity::Warning,
                    title: "МЕСТО",
                    drive: Some(letter),
                    message: format!(
                        "На SSD {mount} осталось менее 10% свободного места — для стабильной работы TRIM стоит освободить немного места через «Анализ места» или «Поиск дубликатов»."
                    ),
                    actions: &[
                        DiagnosticAction::AnalyzeSpace,
                        DiagnosticAction::FindDuplicates,
                    ],
                });
            }
            if !is_ssd && used >= 92.0 {
                alerts.push(DiagnosticAlert {
                    severity: Severity::Warning,
                    title: "МЕСТО",
                    drive: Some(letter),
                    message: format!(
                        "Том {mount} заполнен на {used:.1}% — можно освободить пространство с помощью «Уборки хвостов» или «Поиска дубликатов»."
                    ),
                    actions: &[
                        DiagnosticAction::CleanTails,
                        DiagnosticAction::FindDuplicates,
                    ],
                });
            }
        }

        // 5. Давление на ОЗУ.
        if self.memory.load_percent > 88 {
            alerts.push(DiagnosticAlert {
                severity: Severity::Warning,
                title: "ОЗУ",
                drive: None,
                message: format!(
                    "Высокая загрузка ОЗУ: {}% — закройте лишние приложения, иначе система начнёт подвисать",
                    self.memory.load_percent
                ),
                actions: &[],
            });
        }

        // 6. Без прав администратора часть низкоуровневых счётчиков скрыта.
        if !self.elevated {
            let counters_hidden = drives.iter().any(|drive| {
                drive.smart.as_ref().is_some_and(|info| {
                    info.temperature_c.is_none() || info.wear_remaining_percent.is_none()
                })
            });
            if counters_hidden {
                alerts.push(DiagnosticAlert {
                    severity: Severity::Info,
                    title: "ДОСТУП",
                    drive: None,
                    message: "Запустите программу от имени администратора — откроются низкоуровневые счётчики температуры и износа SSD.".to_string(),
                    actions: &[],
                });
            }
        }

        alerts.sort_by_key(|alert| alert.severity);
        alerts
    }

    /// Плоскотекстовая спецификация ПК для буфера обмена.
    pub fn specification_text(&self) -> String {
        let mut out = String::new();
        out.push_str("СПЕЦИФИКАЦИЯ ПК // VOID CLEANER — МОНИТОР СИСТЕМЫ\n");
        out.push_str(&format!(
            "Сформировано: {}\n",
            chrono::Local::now().format("%d.%m.%Y %H:%M:%S")
        ));
        out.push_str(&format!(
            "Права: {}\n\n",
            if self.elevated {
                "Администратор"
            } else {
                "Пользователь (стандарт)"
            }
        ));

        out.push_str("[ПРОЦЕССОР]\n");
        let cpu_name = if self.hardware.cpu_name.is_empty() {
            "н/д"
        } else {
            self.hardware.cpu_name.as_str()
        };
        out.push_str(&format!("Модель: {cpu_name}\n"));
        out.push_str(&format!(
            "Ядра: {} / потоки: {}\n\n",
            self.hardware.cpu_cores, self.hardware.cpu_threads
        ));

        out.push_str("[ПАМЯТЬ]\n");
        out.push_str(&format!(
            "ОЗУ: {:.1} ГБ, занято {:.1} ГБ ({}%)\n",
            self.memory.total_gib(),
            self.memory.used_gib(),
            self.memory.load_percent
        ));
        out.push_str(&format!(
            "Файл подкачки: занято {:.1} / {:.1} ГБ\n",
            self.memory.pagefile_used_gib(),
            self.memory.pagefile_total_gib()
        ));
        let (days, hours, minutes) = self.memory.uptime_parts();
        out.push_str(&format!("Аптайм: {days} дн. {hours:02}:{minutes:02}\n\n"));

        out.push_str("[ГРАФИКА И СИСТЕМА]\n");
        out.push_str(&format!("GPU: {}\n", or_na(&self.hardware.gpu_name)));
        out.push_str(&format!(
            "Видеопамять: {}; драйвер: {}\n",
            if self.hardware.gpu_vram_bytes > 0 {
                format!("{:.1} ГБ", self.hardware.gpu_vram_gib())
            } else {
                "н/д".to_string()
            },
            or_na(&self.hardware.gpu_driver)
        ));
        out.push_str(&format!(
            "Материнская плата: {}\n",
            or_na(&self.hardware.motherboard)
        ));
        out.push_str(&format!(
            "ОС: {} (сборка {}, версия {})\n",
            or_na(&self.hardware.os_name),
            or_na(&self.hardware.os_build),
            or_na(&self.hardware.os_version)
        ));
        out.push_str(&format!(
            "Архитектура: {}\n\n",
            or_na(&self.hardware.os_arch)
        ));

        out.push_str("[НАКОПИТЕЛИ]\n");
        if self.volumes.is_empty() {
            out.push_str("Логические тома не найдены.\n");
        }
        for drive in self.drives() {
            let volume = &drive.volume;
            let label = if volume.label.is_empty() {
                "без метки"
            } else {
                volume.label.as_str()
            };
            out.push_str(&format!(
                "{} ({}) — ФС {}\n",
                volume.mount_name(),
                label,
                if volume.filesystem.is_empty() {
                    "н/д"
                } else {
                    volume.filesystem.as_str()
                }
            ));
            out.push_str(&format!(
                "  Занято {:.1} ГБ из {:.1} ГБ ({:.1}%), свободно {:.1} ГБ\n",
                volume.used_gib(),
                volume.total_gib(),
                volume.used_percent(),
                volume.free_gib()
            ));
            match &drive.smart {
                Some(info) => {
                    out.push_str(&format!(
                        "  Модель: {}; интерфейс: {}; тип: {}\n",
                        info.model_or_placeholder(),
                        info.bus_label(),
                        info.media.label()
                    ));
                    out.push_str(&format!(
                        "  SMART: {}; температура: {}; остаток ресурса: {}; наработка: {} ч\n",
                        info.health.label(),
                        info.temperature_c
                            .map(|value| format!("{value} °C"))
                            .unwrap_or_else(|| "н/д".to_string()),
                        info.wear_remaining_percent
                            .map(|value| format!("{value}%"))
                            .unwrap_or_else(|| "н/д".to_string()),
                        info.power_on_hours
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "н/д".to_string())
                    ));
                    out.push_str(&format!(
                        "  Ошибки чтения: {}; записи: {}; неисправленные чтение/запись: {} / {}\n",
                        info.read_errors
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "н/д".to_string()),
                        info.write_errors
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "н/д".to_string()),
                        info.uncorrected_read_errors
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "н/д".to_string()),
                        info.uncorrected_write_errors
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "н/д".to_string())
                    ));
                    if !info.firmware.is_empty() {
                        out.push_str(&format!("  Прошивка: {}\n", info.firmware));
                    }
                }
                None => {
                    out.push_str("  SMART: данные ещё не получены\n");
                }
            }
            out.push('\n');
        }
        out
    }
}

impl Default for DiskMonitorState {
    fn default() -> Self {
        Self::new()
    }
}

fn or_na(text: &str) -> &str {
    if text.trim().is_empty() {
        "н/д"
    } else {
        text
    }
}

fn push_history(history: &mut VecDeque<f32>, value: f32) {
    if history.len() >= HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(value.clamp(0.0, 100.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hardware_and_smart_lines() {
        let output = "\
CPU|AMD Ryzen 7 7800X3D|8|16
GPU|NVIDIA GeForce RTX 4070|12884901888|31.0.15.3699
MB|ASUSTeK COMPUTER INC.|ROG STRIX B650|IGNORED
OS|Microsoft Windows 11 Pro|10.0.22631|22631|64-bit
DISK|C|Samsung SSD 990 PRO 2TB|NVMe|SSD|Healthy|38|5|1234|0|0|0|0|2000409265152|1B2QEXP7|GPT
DISK|D|WDC WD40EZRZ|SATA|HDD|Warning|61|100|25000|3|4|1|2|4000787030016||MBR
DISK|E|USB Flash|USB|Unspecified|Unknown|||0|||||64023257088||
";
        let (hardware, smart) = parse_smart_output(output);
        assert_eq!(hardware.cpu_name, "AMD Ryzen 7 7800X3D");
        assert_eq!(hardware.cpu_cores, 8);
        assert_eq!(hardware.cpu_threads, 16);
        assert_eq!(hardware.gpu_vram_bytes, 12_884_901_888);
        assert_eq!(hardware.motherboard, "ASUSTeK COMPUTER INC. ROG STRIX B650");
        assert_eq!(hardware.os_build, "22631");
        assert_eq!(hardware.os_arch, "64-bit");

        let c = smart.get(&'C').expect("C: present");
        assert_eq!(c.media, MediaKind::Nvme);
        assert_eq!(c.health, SmartHealth::Ok);
        assert_eq!(c.temperature_c, Some(38));
        assert_eq!(c.wear_remaining_percent, Some(95));
        assert_eq!(c.read_errors, Some(0));
        assert_eq!(c.power_on_hours, Some(1234));
        assert_eq!(c.partition_style, "GPT");

        let d = smart.get(&'D').expect("D: present");
        assert_eq!(d.media, MediaKind::Hdd);
        assert_eq!(d.health, SmartHealth::Warning);
        assert_eq!(d.temperature_c, Some(61));
        assert_eq!(d.wear_remaining_percent, Some(0));
        assert_eq!(d.write_errors, Some(4));
        assert_eq!(d.uncorrected_read_errors, Some(1));
        assert_eq!(d.uncorrected_write_errors, Some(2));
        assert_eq!(d.partition_style, "MBR");

        let e = smart.get(&'E').expect("E: present");
        assert_eq!(e.media, MediaKind::Usb);
        assert_eq!(e.health, SmartHealth::Unknown);
        assert_eq!(e.temperature_c, None);
        assert_eq!(e.wear_remaining_percent, None);
        assert_eq!(e.bus_label(), "USB");
    }

    #[test]
    fn media_and_health_mapping_is_conservative() {
        assert_eq!(parse_media("NVMe", "SSD"), MediaKind::Nvme);
        assert_eq!(parse_media("SATA", "SSD"), MediaKind::Ssd);
        assert_eq!(parse_media("SATA", "HDD"), MediaKind::Hdd);
        assert_eq!(parse_media("USB", "Unspecified"), MediaKind::Usb);
        assert_eq!(parse_media("RAID", "Unspecified"), MediaKind::Unknown);
        assert_eq!(parse_health("Healthy"), SmartHealth::Ok);
        assert_eq!(parse_health("Warning"), SmartHealth::Warning);
        assert_eq!(parse_health("Unhealthy"), SmartHealth::Critical);
        assert_eq!(parse_health(""), SmartHealth::Unknown);
    }

    #[test]
    fn history_is_capped_at_thirty_points() {
        let mut history = VecDeque::new();
        for index in 0..(HISTORY_LEN + 12) {
            push_history(&mut history, index as f32 * 5.5);
        }
        assert_eq!(history.len(), HISTORY_LEN);
        assert_eq!(*history.back().unwrap(), 100.0);
        assert!(history.iter().all(|value| (0.0..=100.0).contains(value)));
    }

    #[test]
    fn volume_math_and_uptime_parts() {
        let volume = VolumeTelemetry {
            letter: 'E',
            root: r"E:\".to_string(),
            label: "DATA".to_string(),
            filesystem: "NTFS".to_string(),
            total_bytes: 1000,
            free_bytes: 100,
            cluster_bytes: 4096,
            sector_bytes: 512,
            serial: 0x1234_5678,
        };
        assert_eq!(volume.used_bytes(), 900);
        assert!((volume.used_percent() - 90.0).abs() < 0.01);
        assert_eq!(volume.mount_name(), r"E:\");
        assert_eq!(volume.free_bytes, 100);
        assert_eq!(volume.used_gib(), 900.0 / (1024.0 * 1024.0 * 1024.0));

        let memory = MemoryInfo {
            uptime_seconds: 2 * 86_400 + 3 * 3600 + 4 * 60 + 5,
            ..MemoryInfo::default()
        };
        assert_eq!(memory.uptime_parts(), (2, 3, 4));
    }

    #[test]
    fn content_categories_classify_extensions_and_system_dirs() {
        assert_eq!(classify_user_extension("MP4"), Some(ContentCategory::Video));
        assert_eq!(
            classify_user_extension("heic"),
            Some(ContentCategory::Pictures)
        );
        assert_eq!(
            classify_user_extension("opus"),
            Some(ContentCategory::Music)
        );
        assert_eq!(
            classify_user_extension("Fb2"),
            Some(ContentCategory::Documents)
        );
        assert_eq!(classify_user_extension("zip"), None);
        assert_eq!(classify_user_extension(""), None);

        for name in [
            "Windows",
            "windows",
            "WinSxS",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "AppData",
            "$RECYCLE.BIN",
            "System Volume Information",
            "Recovery",
            "PerfLogs",
            "MSOCache",
            "$WINDOWS.~BT",
        ] {
            assert!(is_system_dir_name(name), "{name} must be excluded");
        }
        assert!(!is_system_dir_name("Movies"));
        assert!(!is_system_dir_name("Users"));
    }

    #[test]
    fn content_usage_picks_largest_user_category_and_share() {
        let usage = DriveContentUsage {
            video_bytes: 4_000,
            pictures_bytes: 1_000,
            music_bytes: 2_000,
            documents_bytes: 500,
            system_bytes: 9_000,
            done: true,
        };
        assert_eq!(usage.user_total_bytes(), 7_500);
        // «Система» не участвует в выборе лидера пользовательских категорий.
        assert_eq!(usage.largest_user_category(), Some(ContentCategory::Video));
        assert!((usage.share_percent(ContentCategory::Video, 20_000) - 20.0).abs() < 0.001);
        assert_eq!(usage.share_percent(ContentCategory::Video, 0), 0.0);
        assert_eq!(usage.bytes_for(ContentCategory::System), 9_000);
        assert_eq!(DriveContentUsage::default().largest_user_category(), None);
    }

    #[test]
    fn content_scan_separates_system_dirs_and_user_media() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("vd_content_scan_{}_{unique}", std::process::id()));
        let write = |relative: &str, bytes: usize| {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(&path, vec![0_u8; bytes]).expect("write fixture");
        };

        write("Movies/clip.MP4", 1_500);
        write("Photos/cover.png", 700);
        write("Music/track.opus", 400);
        write("Docs/report.pdf", 300);
        write("Windows/system.dll", 100);
        write("Windows/WinSxS/direct.bin", 50);
        // Глубокое содержимое WinSxS не обходится: считаются только файлы
        // верхнего уровня, поэтому этот файл в «Систему» не попадает.
        write("Windows/WinSxS/deep/huge.bin", 9_999);
        write("Photos/archive.zip", 5_000);

        let shared = Arc::new(Mutex::new(HashMap::new()));
        let cancel = AtomicBool::new(false);
        let usage = scan_drive_root(
            root.to_str().expect("utf-8 temp path"),
            'T',
            &shared,
            &cancel,
        );
        assert_eq!(usage.video_bytes, 1_500);
        assert_eq!(usage.pictures_bytes, 700);
        assert_eq!(usage.music_bytes, 400);
        assert_eq!(usage.documents_bytes, 300);
        assert_eq!(usage.system_bytes, 150);
        assert!(usage.done);
        let cached = shared.lock().expect("shared map").get(&'T').cloned();
        assert_eq!(cached, Some(usage));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lazy_state_does_not_start_smart_worker() {
        let mut state = DiskMonitorState::new();
        assert!(!state.worker_running);
        assert!(!state.smart_loaded);
        assert!(state.volumes.is_empty());
        assert!(!state.poll_worker());
        state.ensure_baseline();
        assert!(!state.worker_running);
    }

    fn test_volume(letter: char, total_bytes: u64, free_bytes: u64) -> VolumeTelemetry {
        VolumeTelemetry {
            letter,
            root: format!("{letter}:\\"),
            label: String::new(),
            filesystem: "NTFS".to_string(),
            total_bytes,
            free_bytes,
            cluster_bytes: 4096,
            sector_bytes: 512,
            serial: 0,
        }
    }

    #[test]
    fn diagnostics_flag_smart_wear_temperature_and_low_space() {
        let mut state = DiskMonitorState::new();
        state.volumes = vec![
            test_volume('C', 1000, 60), // 94% занято, системный SSD
            test_volume('D', 1000, 20), // 98% занято, HDD
            test_volume('E', 1000, 200),
        ];
        state.smart.insert(
            'C',
            SmartInfo {
                media: MediaKind::Nvme,
                health: SmartHealth::Critical,
                temperature_c: Some(63),
                wear_remaining_percent: Some(8),
                read_errors: Some(2),
                ..SmartInfo::default()
            },
        );
        state.smart.insert(
            'D',
            SmartInfo {
                media: MediaKind::Hdd,
                health: SmartHealth::Ok,
                temperature_c: Some(55),
                ..SmartInfo::default()
            },
        );
        state.smart.insert(
            'E',
            SmartInfo {
                media: MediaKind::Ssd,
                health: SmartHealth::Ok,
                temperature_c: Some(40),
                wear_remaining_percent: Some(15),
                ..SmartInfo::default()
            },
        );
        state.memory.load_percent = 92;
        state.elevated = true;

        let alerts = state.diagnostics();
        let has = |needle: &str, severity: Severity| {
            alerts
                .iter()
                .any(|alert| alert.severity == severity && alert.message.contains(needle))
        };
        assert!(has(
            "Критическое состояние SMART на диске C:\\",
            Severity::Critical
        ));
        assert!(has(
            "Высокий износ ячеек SSD на диске C:\\",
            Severity::Critical
        ));
        assert!(has("Перегрев накопителя на диске C:\\", Severity::Critical));
        assert!(has(
            "На системном диске C:\\ мало свободного места",
            Severity::Warning
        ));
        assert!(has(
            "На SSD C:\\ осталось менее 10% свободного места",
            Severity::Warning
        ));
        assert!(has("Том D:\\ заполнен на 98.0%", Severity::Warning));
        assert!(has(
            "Повышенный нагрев накопителя на диске D:\\",
            Severity::Warning
        ));
        assert!(has("осталось 15% ресурса", Severity::Warning));
        assert!(has("Высокая загрузка ОЗУ: 92%", Severity::Warning));
        assert!(alerts.iter().all(|alert| alert.severity != Severity::Info));
        // Тон рекомендаций спокойный, без алармистского «срочно».
        assert!(alerts.iter().all(|alert| !alert.message.contains("срочно")));
        // Рядом с рекомендациями по месту есть кнопки встроенных инструментов.
        let space = alerts
            .iter()
            .find(|alert| alert.message.contains("На SSD C:\\ осталось"))
            .expect("SSD space warning");
        assert_eq!(
            space.actions,
            &[
                DiagnosticAction::AnalyzeSpace,
                DiagnosticAction::FindDuplicates
            ]
        );
        let system = alerts
            .iter()
            .find(|alert| alert.message.contains("На системном диске C:\\"))
            .expect("system space warning");
        assert_eq!(
            system.actions,
            &[DiagnosticAction::CleanJunk, DiagnosticAction::AnalyzeSpace]
        );
        let hdd = alerts
            .iter()
            .find(|alert| alert.message.contains("Том D:\\ заполнен"))
            .expect("HDD space warning");
        assert_eq!(
            hdd.actions,
            &[
                DiagnosticAction::CleanTails,
                DiagnosticAction::FindDuplicates
            ]
        );

        // Список отсортирован по важности: сначала все критические.
        let last_critical = alerts
            .iter()
            .rposition(|alert| alert.severity == Severity::Critical)
            .expect("critical alerts");
        let first_warning = alerts
            .iter()
            .position(|alert| alert.severity == Severity::Warning)
            .expect("warning alerts");
        assert!(last_critical < first_warning);
    }

    #[test]
    fn diagnostics_clean_state_and_admin_visibility_note() {
        let mut state = DiskMonitorState::new();
        state.volumes = vec![test_volume('C', 1000, 500), test_volume('D', 1000, 500)];
        state.smart.insert(
            'C',
            SmartInfo {
                media: MediaKind::Nvme,
                health: SmartHealth::Ok,
                temperature_c: Some(38),
                wear_remaining_percent: Some(92),
                read_errors: Some(0),
                write_errors: Some(0),
                ..SmartInfo::default()
            },
        );
        state.smart.insert(
            'D',
            SmartInfo {
                media: MediaKind::Hdd,
                health: SmartHealth::Ok,
                ..SmartInfo::default()
            },
        );
        state.memory.load_percent = 35;
        state.elevated = false;

        let alerts = state.diagnostics();
        assert!(
            alerts.iter().all(|alert| alert.severity == Severity::Info),
            "clean system must not raise warnings: {alerts:?}"
        );
        assert!(alerts.iter().any(|alert| {
            alert
                .message
                .contains("Запустите программу от имени администратора")
        }));

        // С правами администратора подсказка о доступе не требуется.
        state.elevated = true;
        assert!(state.diagnostics().is_empty());
    }
}
