//! Тёмный десктопный интерфейс VIDEO_DUPES на eframe/egui.

mod broken_files_gui;
mod charts;
mod inspector;
mod media_gui;
mod onboarding_gui;
mod organizer_targets_gui;
mod review;
mod screens;
mod smart_organizer_gui;
mod system_gui;
mod tools_gui;
mod video_gui;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crate::cli::min_size_bytes;
use crate::config::{self, AnimationMode, AppConfig, SearchMode, TabConfig};
use crate::duplicates::{
    DuplicateGroup, HashStats, KeepStrategy, best_name_index, keep_index,
    reclaimable_bytes_for_selection,
};
use crate::fx::{
    self, FREED_BANNER_SECONDS, REVIEW_FINISH_SECONDS, SCAN_CUT_SECONDS, SCAN_INTRO_SECONDS,
};
use crate::media::MediaKind;
use crate::progress::{Progress, Stage};
use crate::removal::{
    DeleteStats, RemovalFailureKind, RemovalMode, remove_scanned_file_detailed, validate_unchanged,
};
use crate::scan::{
    FileInfo, ScanStats, cached_hard_link_flag, scan_directory_with_exclusions_and_hidden,
};
use crate::session;
use crate::similar::{self, MediaTools, PreviewImage, SimilarOutcome, VideoMeta};
use crate::sound::{self, SoundEvent};
use egui::{
    Align, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    LayerId, Layout, Margin, Order, Rect, RichText, Sense, Shape, Stroke, TextStyle, Ui, Vec2,
    pos2, vec2,
};

use inspector::winning_side;
use video_gui::video_cache_present;

const BG: Color32 = Color32::from_rgb(11, 11, 13);
const HEADER_BG: Color32 = Color32::from_rgb(11, 12, 16);
const CARD: Color32 = Color32::from_rgb(18, 18, 22);
const CARD_ALT: Color32 = Color32::from_rgb(23, 23, 28);
const CARD_BORDER: Color32 = Color32::from_rgb(34, 34, 40);
const TACTICAL_FILL: Color32 = Color32::from_rgb(17, 17, 21);
const ROW_ALT: Color32 = Color32::from_rgb(23, 23, 28);
const BORDER: Color32 = Color32::from_rgb(52, 52, 62);
const ACCENT: Color32 = Color32::from_rgb(184, 29, 36);
const ACCENT_BRIGHT: Color32 = Color32::from_rgb(229, 9, 20);
const TEXT: Color32 = Color32::from_rgb(226, 226, 230);
const MUTED: Color32 = Color32::from_rgb(136, 136, 148);
const WHITE: Color32 = Color32::from_rgb(248, 248, 250);
/// Подписи и значения правого инспектора: светлее общего MUTED.
pub(super) const INSPECTOR_LABEL: Color32 = Color32::from_rgb(184, 184, 196);
pub(super) const INSPECTOR_VALUE: Color32 = Color32::from_rgb(242, 242, 247);
/// Единая ширина левой панели настроек для всех разделов и подвкладок.
pub const LEFT_SIDEBAR_WIDTH: f32 = 288.0;
/// Единая ширина правого инспектора для всех разделов и подвкладок.
pub const RIGHT_INSPECTOR_WIDTH: f32 = 344.0;
/// Зафиксированные габариты верхней части «ИНСПЕКТОРА» и видоискателя
/// «СИСТЕМНЫЙ МОНИТОР»: не зависят от вкладки и от ширины инспектора.
const INSPECTOR_HEADER_HEIGHT: f32 = 24.0;
const MONITOR_CARD_HEIGHT: f32 = 210.0;
const MONITOR_RADAR_RADIUS: f32 = 84.0;
const ACTIVE_TAB_SCANNING_ID: &str = "vd_active_tab_scanning";
const ABOUT_CARD_WIDTH: f32 = 430.0;
const ABOUT_CARD_HEIGHT: f32 = 226.0;
const ABOUT_CARD_PADDING: f32 = 26.0;
const ABOUT_SHIMMER_SECONDS: f32 = 3.2;
/// Канал (через `ctx.data`) для события «пользователь выбрал папку».
const FOLDER_PICK_EVENT_ID: &str = "vd_folder_pick_event";
const SCAN_TOAST_SECONDS: f64 = 7.0;
const THUMB_WIDTH: u32 = 160;
const THUMB_HEIGHT: u32 = 90;
const PREVIEW_WORKERS: usize = 4;

/// Пресеты минимального размера в левой панели (МБ для видео, КБ для фото/музыки).
const VIDEO_MIN_PRESETS: [(&str, f64); 4] = [
    ("1 МБ", 1.0),
    ("50 МБ", 50.0),
    ("100 МБ", 100.0),
    ("500 МБ", 500.0),
];
const PHOTO_MIN_PRESETS: [(&str, f64); 3] = [("10 КБ", 10.0), ("500 КБ", 500.0), ("2 МБ", 2048.0)];
const MUSIC_MIN_PRESETS: [(&str, f64); 3] = [("100 КБ", 100.0), ("1 МБ", 1024.0), ("5 МБ", 5120.0)];
/// Пресеты расширений: (подпись чипа, текст для поля, список расширений).
const VIDEO_FORMAT_PRESETS: [(&str, &str, &[&str]); 2] =
    [("ВСЕ", "", &[]), ("MP4/MKV", "mp4, mkv", &["mp4", "mkv"])];
const PHOTO_FORMAT_PRESETS: [(&str, &str, &[&str]); 3] = [
    ("ВСЕ", "", &[]),
    ("JPG/PNG", "jpg, png", &["jpg", "png"]),
    ("HEIC/AVIF", "heic, avif", &["heic", "avif"]),
];
const MUSIC_FORMAT_PRESETS: [(&str, &str, &[&str]); 3] = [
    ("ВСЕ", "", &[]),
    ("FLAC/WAV", "flac, wav", &["flac", "wav"]),
    ("MP3", "mp3", &["mp3"]),
];
const DOCUMENTS_MIN_PRESETS: [(&str, f64); 4] = [
    ("10 КБ", 10.0),
    ("1 МБ", 1024.0),
    ("10 МБ", 10240.0),
    ("100 МБ", 102400.0),
];
const DOCUMENTS_FORMAT_PRESETS: [(&str, &str, &[&str]); 4] = [
    ("ВСЕ", "", &[]),
    (
        "АРХИВЫ",
        "zip, rar, 7z, tar, gz, iso",
        &["zip", "rar", "7z", "tar", "gz", "iso"],
    ),
    (
        "ДОКУМЕНТЫ",
        "pdf, doc, docx, xls, xlsx, ppt, pptx, txt, rtf, epub, fb2",
        &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "epub", "fb2",
        ],
    ),
    ("УСТАНОВЩИКИ", "exe, msi", &["exe", "msi"]),
];

fn window_icon() -> Option<egui::IconData> {
    const ICO: &[u8] = include_bytes!("../assets/video_dupes.ico");
    let count = usize::from(u16::from_le_bytes(ICO.get(4..6)?.try_into().ok()?));
    let mut largest_png: Option<(u32, usize, usize)> = None;

    for index in 0..count {
        let entry = ICO.get(6 + index * 16..6 + (index + 1) * 16)?;
        let side = if entry[0] == 0 {
            256
        } else {
            u32::from(entry[0])
        };
        let length = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let start = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let end = start.checked_add(length)?;
        let embedded = ICO.get(start..end)?;
        if embedded.starts_with(b"\x89PNG\r\n\x1a\n")
            && largest_png.is_none_or(|(largest, _, _)| side > largest)
        {
            largest_png = Some((side, start, end));
        }
    }

    let (_, start, end) = largest_png?;
    let mut reader = png::Decoder::new(std::io::Cursor::new(&ICO[start..end]))
        .read_info()
        .ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut rgba).ok()?;
    if frame.color_type != png::ColorType::Rgba
        || frame.bit_depth != png::BitDepth::Eight
        || frame.width != frame.height
    {
        return None;
    }
    rgba.truncate(frame.buffer_size());
    Some(egui::IconData {
        rgba,
        width: frame.width,
        height: frame.height,
    })
}

pub fn run() -> eframe::Result<()> {
    run_with_options(false)
}

/// Запуск GUI сразу в системном трее (флаг `--minimized`).
pub fn run_minimized() -> eframe::Result<()> {
    run_with_options(true)
}

fn run_with_options(minimized: bool) -> eframe::Result<()> {
    // GUI — единственный режим, где звук должен работать: снимаем возможную
    // CLI-блокировку до запуска окна и прогреваем audio-поток.
    crate::sound::enable_for_gui();
    // Лёгкий фоновый таймер ежедневной автосортировки живёт и в трее.
    crate::smart_organizer::spawn_auto_sort_timer();
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1540.0, 930.0])
        .with_min_inner_size([1220.0, 720.0])
        .with_clamp_size_to_monitor_size(true)
        .with_decorations(false)
        .with_transparent(false)
        .with_title(crate::smart_organizer::MAIN_WINDOW_TITLE);
    let viewport = match window_icon() {
        Some(icon) => viewport.with_icon(icon),
        None => viewport,
    };
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        crate::smart_organizer::MAIN_WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            let mut app = VideoDupesApp::new(cc);
            app.start_minimized = minimized;
            Ok(Box::new(app))
        }),
    )
}

/// Рендерит ключевые экраны приложения без окна, GPU и дисплея и сохраняет
/// их в `directory` как PNG. Используется скрытым флагом `--dump-ui-screens`.
pub fn dump_ui_screens(directory: &Path) -> Result<Vec<PathBuf>, String> {
    crate::sound::disable_for_cli();
    screens::dump_all(directory)
}

/// Состояние приложения для headless-рендера и тестов: без чтения
/// пользовательского конфига, дисков, сети и без запуска фоновых задач.
fn demo_app() -> VideoDupesApp {
    let (tx, rx) = mpsc::channel();
    let config = AppConfig {
        system_cleanup: Default::default(),
        folders: Vec::new(),
        exclusions: Vec::new(),
        min_size_mb: 1.0,
        extensions: Vec::new(),
        mode: SearchMode::Similar,
        similarity_threshold: 10,
        duration_tolerance: 1.5,
        notifications_enabled: false,
        sound_enabled: false,
        sound_tab_slash: false,
        sound_volume: sound::DEFAULT_SOUND_VOLUME,
        include_hidden: true,
        photo: TabConfig::photo_defaults(),
        music: TabConfig::music_defaults(),
        documents: TabConfig::documents_defaults(),
        portable: false,
        animations: AnimationMode::Full,
        screen_shake_enabled: true,
        organizer: crate::organizer_targets::OrganizerConfig::default(),
        smart_organizer: crate::smart_organizer::SmartOrganizerConfig::default(),
        tools: config::ToolsConfig::default(),
    };
    let photo_tab = media_gui::MediaTabState::new(MediaKind::Photo, config.photo.clone());
    let music_tab = media_gui::MediaTabState::new(MediaKind::Music, config.music.clone());
    let docs_tab = media_gui::MediaTabState::new(MediaKind::Documents, config.documents.clone());
    let organizer = organizer_targets_gui::OrganizerTabState::new(&config.organizer);
    // Headless-рендер детерминирован: не зависит от реального журнала/Startup.
    let mut smart_organizer =
        smart_organizer_gui::SmartOrganizerTabState::new(&config.smart_organizer);
    smart_organizer.undo_available = false;
    smart_organizer.autostart_enabled = false;
    let tools = tools_gui::ToolsState::new(&config.tools);
    let mut broken_files = broken_files_gui::BrokenFilesState::new(&[]);
    broken_files.undo_available = false;
    VideoDupesApp {
        extensions_input: config.extensions.join(", "),
        config,
        config_dirty: false,
        config_error: None,
        reposition_frames: 0,
        extensions_error: None,
        drives: Vec::new(),
        last_clicked_drive: None,
        media_tools: None,
        tx,
        rx,
        result: None,
        scanning: false,
        scan_intro_started: None,
        scan_progress: None,
        next_scan_id: 0,
        active_scan_id: 0,
        selected_file: None,
        groups_shown: 40,
        previews: HashMap::new(),
        thumbs: HashMap::new(),
        row_thumbs: RowThumbCache::default(),
        preview_queue: VecDeque::new(),
        preview_in_flight: 0,
        video_analysis_errors_open: false,
        review_open: false,
        compare_mode: true,
        review_finish: None,
        pending_delete_report: None,
        freed_animation: None,
        folder_pick_animation: None,
        center_rect: None,
        removal_choice: RemovalChoice::Trash,
        deleting: false,
        hardlinking: false,
        delete_progress: None,
        status: None,
        last_delete_messages: Vec::new(),
        active_tab: AppTab::Video,
        scan_cut_seed: 0x51A7_C0DE,
        tab_cut_seed: 0x0B10_0D77,
        tab_blade_started: None,
        tab_transition_counter: 0,
        last_active_tab: None,
        main_underline: None,
        main_underline_from: None,
        sub_underline: None,
        sub_underline_from: None,
        system_cut_started: None,
        system_cut_seed: 0x5EED_5EED,
        system: system_gui::SystemTabState::new(),
        broken_files,
        organizer,
        smart_organizer,
        photo_tab,
        music_tab,
        docs_tab,
        tools,
        last_dup_tab: AppTab::Video,
        last_sys_tab: AppTab::Tails,
        last_sort_tab: AppTab::SortTargets,
        analysis_trash_confirm: None,
        copy_feedback: None,
        general_settings_open: false,
        about_open: false,
        about_visibility: 0.0,
        about_animation: None,
        startup_splash: fx::StartupSplash::new(),
        onboarding: onboarding_gui::OnboardingState::default(),
        settings_tab: onboarding_gui::SettingsTab::General,
        cache_usage: config::CacheUsage::default(),
        result_search: String::new(),
        reference_folder: None,
        video_charts: charts::ChartsState::default(),
        video_chart_group: None,
        video_chart_extension: None,
        video_chart_scroll_to: None,
        start_minimized: false,
        in_tray: false,
        scan_toasts: VecDeque::new(),
        active_scan_toast: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GroupKind {
    Exact,
    Similar,
}

/// Внутренние разделы приложения. В шапке они сгруппированы в три главные
/// вкладки: «ПОИСК ДУБЛИКАТОВ ФАЙЛОВ», «ОЧИСТКА СИСТЕМЫ» и «СОРТИРОВКА»
/// (два независимых раздела: «ПО ЦЕЛЕВЫМ ПАПКАМ» и «УМНАЯ РАСКЛАДКА»).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AppTab {
    Video,
    Photo,
    Music,
    Documents,
    System,
    BrokenFiles,
    Space,
    Tails,
    SortTargets,
    SortSmart,
}

impl AppTab {
    #[cfg(test)]
    fn from_media(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Video => Self::Video,
            MediaKind::Photo => Self::Photo,
            MediaKind::Music => Self::Music,
            MediaKind::Documents => Self::Documents,
        }
    }

    fn is_duplicates(self) -> bool {
        matches!(
            self,
            Self::Video | Self::Photo | Self::Music | Self::Documents
        )
    }

    fn is_system(self) -> bool {
        matches!(
            self,
            Self::System | Self::BrokenFiles | Self::Space | Self::Tails
        )
    }

    fn is_sort(self) -> bool {
        matches!(self, Self::SortTargets | Self::SortSmart)
    }

    /// Раздел для тематического фонового водяного знака рабочей области.
    fn tab_kind(self) -> fx::TabKind {
        match self {
            Self::Video => fx::TabKind::Video,
            Self::Photo => fx::TabKind::Photo,
            Self::Music => fx::TabKind::Music,
            Self::Documents => fx::TabKind::Documents,
            Self::System => fx::TabKind::System,
            Self::BrokenFiles => fx::TabKind::BrokenFiles,
            Self::Space => fx::TabKind::Space,
            Self::Tails => fx::TabKind::Tails,
            Self::SortTargets => fx::TabKind::SortTargets,
            Self::SortSmart => fx::TabKind::SortSmart,
        }
    }

    /// Числовой ID раздела для смешивания в seed перехода вкладок.
    fn id(self) -> u32 {
        self as u32
    }
}

#[derive(Clone)]
struct GuiFile {
    info: FileInfo,
    meta: Option<VideoMeta>,
}

#[derive(Clone)]
struct GuiGroup {
    kind: GroupKind,
    files: Vec<GuiFile>,
    selected: HashSet<usize>,
    oldest: usize,
    newest: usize,
    best_name: usize,
    best_quality: Option<usize>,
    max_distance: Option<f64>,
    potential_reclaim: u64,
}

impl GuiGroup {
    fn from_files(kind: GroupKind, files: Vec<GuiFile>, max_distance: Option<f64>) -> Self {
        let infos: Vec<FileInfo> = files.iter().map(|file| file.info.clone()).collect();
        let mut reclaim_selected = vec![true; files.len()];
        if let Some((kept, _)) = files
            .iter()
            .enumerate()
            .max_by_key(|(_, file)| file.info.size)
        {
            reclaim_selected[kept] = false;
        }
        let potential_reclaim = reclaimable_bytes_for_selection(&infos, &reclaim_selected);
        let oldest = keep_index(&infos, KeepStrategy::Oldest);
        let newest = keep_index(&infos, KeepStrategy::Newest);
        let best_name = best_name_index(&infos);
        let best_quality = if kind == GroupKind::Similar {
            files
                .iter()
                .enumerate()
                .filter_map(|(index, file)| {
                    file.meta.as_ref().map(|meta| (index, meta.quality_key()))
                })
                .max_by(|(_, left), (_, right)| left.cmp(right))
                .map(|(index, _)| index)
        } else {
            None
        };
        Self {
            kind,
            files,
            selected: HashSet::new(),
            oldest,
            newest,
            best_name,
            best_quality,
            max_distance,
            potential_reclaim,
        }
    }

    fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.info.size).sum()
    }

    fn selected_bytes(&self) -> u64 {
        self.selected
            .iter()
            .filter_map(|index| self.files.get(*index))
            .map(|file| file.info.size)
            .sum()
    }

    fn potential_reclaim(&self) -> u64 {
        self.potential_reclaim
    }
}

#[derive(Clone)]
struct ScanModel {
    mode: SearchMode,
    groups: Vec<GuiGroup>,
    scanned_videos: u64,
    failed_analysis: usize,
    analysis_errors: Vec<String>,
    notice: Option<String>,
}

impl ScanModel {
    fn from_exact(groups: Vec<DuplicateGroup>, scan: ScanStats, notice: Option<String>) -> Self {
        let groups = groups
            .into_iter()
            .map(|group| {
                let files = group
                    .files
                    .into_iter()
                    .map(|info| GuiFile { info, meta: None })
                    .collect();
                GuiGroup::from_files(GroupKind::Exact, files, None)
            })
            .collect();
        Self {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: scan.scanned_videos,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice,
        }
    }

    fn from_similar(outcome: SimilarOutcome, scan: ScanStats) -> Self {
        let groups = outcome
            .groups
            .into_iter()
            .map(|group| {
                let max_distance = Some(group.max_distance);
                let files = group
                    .files
                    .into_iter()
                    .map(|candidate| GuiFile {
                        info: candidate.file,
                        meta: Some(candidate.meta),
                    })
                    .collect();
                GuiGroup::from_files(GroupKind::Similar, files, max_distance)
            })
            .collect();
        Self {
            mode: SearchMode::Similar,
            groups,
            scanned_videos: scan.scanned_videos,
            failed_analysis: outcome.failed,
            analysis_errors: outcome.errors,
            notice: None,
        }
    }

    fn total_files(&self) -> usize {
        self.groups.iter().map(|group| group.files.len()).sum()
    }

    fn selected_count(&self) -> usize {
        self.groups.iter().map(|group| group.selected.len()).sum()
    }

    fn selected_bytes(&self) -> u64 {
        self.groups.iter().map(GuiGroup::selected_bytes).sum()
    }

    fn reclaimable_bytes(&self) -> u64 {
        self.groups.iter().map(GuiGroup::potential_reclaim).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemovalChoice {
    Trash,
    Permanent,
}

impl RemovalChoice {
    fn as_mode(self) -> RemovalMode {
        match self {
            Self::Trash => RemovalMode::Trash,
            Self::Permanent => RemovalMode::Permanent,
        }
    }
}

struct PreviewJob {
    path: PathBuf,
    thumbnail: bool,
}

pub(super) const ROW_THUMB_WIDTH: u32 = 64;
pub(super) const ROW_THUMB_HEIGHT: u32 = 48;
const ROW_THUMB_CAPACITY: usize = 200;
const ROW_THUMB_WORKERS: usize = 2;

pub(super) struct RowThumbImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum RowThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

/// Ограниченный LRU-кэш миниатюр строк. В очереди и в работе путь
/// встречается не более одного раза; кэш хранит до 200 текстур на вкладку.
#[derive(Default)]
pub(super) struct RowThumbCache {
    entries: HashMap<PathBuf, RowThumbState>,
    lru: VecDeque<PathBuf>,
    queue: VecDeque<PathBuf>,
    queued: HashSet<PathBuf>,
    in_flight: usize,
}

impl RowThumbCache {
    fn touch(&mut self, path: &Path) {
        if let Some(index) = self.lru.iter().position(|known| known == path) {
            if let Some(known) = self.lru.remove(index) {
                self.lru.push_back(known);
            }
        }
    }

    fn ensure(&mut self, path: &Path) {
        if self.entries.contains_key(path) {
            self.touch(path);
            return;
        }
        if self.queued.insert(path.to_path_buf()) {
            self.entries
                .insert(path.to_path_buf(), RowThumbState::Loading);
            self.lru.push_back(path.to_path_buf());
            self.queue.push_back(path.to_path_buf());
            self.evict();
        }
    }

    fn evict(&mut self) {
        let mut attempts = self.lru.len();
        while self.entries.len() > ROW_THUMB_CAPACITY && attempts > 0 {
            attempts -= 1;
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            if self.queued.contains(&oldest) {
                self.lru.push_back(oldest);
                continue;
            }
            self.entries.remove(&oldest);
        }
    }

    fn complete(
        &mut self,
        ctx: &egui::Context,
        tab: MediaKind,
        path: PathBuf,
        result: Result<RowThumbImage, String>,
    ) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.queued.remove(&path);
        if !self.entries.contains_key(&path) {
            return;
        }
        let state = match result {
            Ok(image) => {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.rgba,
                );
                let name = format!("row-thumb:{}:{}", tab.cache_key(), path.display());
                RowThumbState::Ready(ctx.load_texture(name, color, egui::TextureOptions::LINEAR))
            }
            Err(_) => RowThumbState::Failed,
        };
        self.entries.insert(path.clone(), state);
        self.touch(&path);
        self.evict();
    }
}

enum PreviewState {
    Loading,
    Ready {
        texture: egui::TextureHandle,
        meta: Option<VideoMeta>,
    },
    Failed(String),
}

#[derive(Clone, Copy)]
struct ReviewFinishAnimation {
    started: f64,
    total_cards: usize,
}

#[derive(Clone, Copy)]
struct FreedAnimation {
    started: f64,
    bytes: u64,
    files: u64,
    trashed_bytes: u64,
    freed_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CompareWinners {
    resolution: Option<MetricSide>,
    bitrate: Option<MetricSide>,
    size: Option<MetricSide>,
}

enum UiMessage {
    ScanFinished {
        id: u64,
        outcome: Result<ScanModel, String>,
        cancelled: bool,
    },
    PreviewReady {
        path: PathBuf,
        thumbnail: bool,
        result: Result<PreviewImage, String>,
    },
    DeleteFinished(DeleteReport),
    MediaScanFinished {
        tab: MediaKind,
        id: u64,
        outcome: Result<media_gui::MediaScanModel, String>,
        cancelled: bool,
    },
    MediaPreviewReady {
        tab: MediaKind,
        path: PathBuf,
        thumbnail: bool,
        result: Result<media_gui::MediaPreviewImage, String>,
    },
    RowThumbReady {
        tab: MediaKind,
        path: PathBuf,
        result: Result<RowThumbImage, String>,
    },
    MediaDeleteFinished {
        tab: MediaKind,
        report: DeleteReport,
    },
    SystemScanFinished(Box<crate::system::SystemScan>),
    SystemCleanFinished(Box<crate::system::CleanReport>),
    ToolsSpaceFinished(Box<crate::space::SpaceScan>),
    ToolsTailsFinished(Box<crate::tails::TailScan>),
    ToolsDeleteFinished(tools_gui::TailDeleteReport),
    OrganizerScanFinished {
        id: u64,
        scan: Box<crate::organizer_targets::OrganizerScan>,
    },
    OrganizerPreviewReady {
        path: PathBuf,
        thumbnail: bool,
        result: Result<PreviewImage, String>,
    },
    OrganizerMoveFinished(Box<crate::organizer_targets::MoveOutcome>),
    OrganizerUndoFinished(Box<crate::organizer_targets::UndoOutcome>),
    SmartOrganizerMoveFinished(Box<crate::smart_organizer::SmartMoveOutcome>),
    SmartOrganizerDuplicatesFinished {
        trashed: usize,
        errors: Vec<String>,
    },
    SmartOrganizerUndoFinished {
        outcome: Box<crate::smart_organizer::UndoOutcome>,
        had_transaction: bool,
    },
    BrokenScanFinished(Box<crate::broken_files::BrokenScanOutcome>),
    BrokenMoveFinished(Box<crate::broken_files::QuarantineOutcome>),
    BrokenUndoFinished(Box<crate::broken_files::QuarantineUndoOutcome>),
    HardlinkFinished(Box<HardlinkUiReport>),
    AnalysisTrashFinished {
        path: PathBuf,
        result: Result<(), String>,
    },
}

struct HardlinkUiReport {
    converted: usize,
    already_linked: usize,
    failed: usize,
    freed_bytes: u64,
    errors: Vec<String>,
}

struct DeleteReport {
    removed: HashSet<PathBuf>,
    stats: DeleteStats,
    messages: Vec<String>,
}

struct StatusMessage {
    text: String,
    error: bool,
}

#[derive(Clone)]
struct ScanToast {
    target: AppTab,
    title: String,
    body: String,
    started: f64,
}

#[derive(Clone, Copy)]
enum WindowControlAction {
    Tray,
    Minimize,
    ToggleMaximize,
    Close,
}

#[derive(Clone, Copy)]
enum Preset {
    Oldest,
    Newest,
    BestName,
    BestQuality,
    Clear,
}

pub(crate) struct VideoDupesApp {
    config: AppConfig,
    config_dirty: bool,
    config_error: Option<String>,
    reposition_frames: u8,
    extensions_input: String,
    extensions_error: Option<String>,
    drives: Vec<PathBuf>,
    /// Последний диск, по карточке которого щёлкнули в любой вкладке.
    last_clicked_drive: Option<PathBuf>,
    media_tools: Option<MediaTools>,
    tx: Sender<UiMessage>,
    rx: Receiver<UiMessage>,
    result: Option<ScanModel>,
    scanning: bool,
    scan_intro_started: Option<f64>,
    scan_progress: Option<Arc<Progress>>,
    next_scan_id: u64,
    active_scan_id: u64,
    selected_file: Option<(usize, usize)>,
    groups_shown: usize,
    previews: HashMap<PathBuf, PreviewState>,
    thumbs: HashMap<PathBuf, PreviewState>,
    row_thumbs: RowThumbCache,
    preview_queue: VecDeque<PreviewJob>,
    preview_in_flight: usize,
    video_analysis_errors_open: bool,
    review_open: bool,
    compare_mode: bool,
    review_finish: Option<ReviewFinishAnimation>,
    pending_delete_report: Option<DeleteReport>,
    freed_animation: Option<FreedAnimation>,
    /// Оверлей «ВЫБРАНА ПАПКА ДЛЯ СКАНИРОВАНИЯ» после выбора папки.
    folder_pick_animation: Option<fx::FolderPickAnimation>,
    center_rect: Option<Rect>,
    removal_choice: RemovalChoice,
    deleting: bool,
    hardlinking: bool,
    delete_progress: Option<Arc<Progress>>,
    status: Option<StatusMessage>,
    last_delete_messages: Vec<String>,
    active_tab: AppTab,
    scan_cut_seed: u32,
    tab_cut_seed: u32,
    tab_blade_started: Option<f64>,
    /// Сквозной счётчик переходов вкладок: входит в seed каждого разреза.
    tab_transition_counter: u64,
    /// Последняя вкладка, для которой уже запускался (или учитывался) переход.
    last_active_tab: Option<AppTab>,
    /// Текущая геометрия `(left, width)` подчёркивания главных вкладок.
    main_underline: Option<(f32, f32)>,
    /// Геометрия, от которой подчёркивание главных вкладок скользит к цели.
    main_underline_from: Option<(f32, f32)>,
    /// Текущая геометрия `(left, width)` подчёркивания подвкладок.
    sub_underline: Option<(f32, f32)>,
    /// Геометрия, от которой подчёркивание подвкладок скользит к цели.
    sub_underline_from: Option<(f32, f32)>,
    system_cut_started: Option<f64>,
    system_cut_seed: u32,
    system: system_gui::SystemTabState,
    broken_files: broken_files_gui::BrokenFilesState,
    organizer: organizer_targets_gui::OrganizerTabState,
    smart_organizer: smart_organizer_gui::SmartOrganizerTabState,
    photo_tab: media_gui::MediaTabState,
    music_tab: media_gui::MediaTabState,
    docs_tab: media_gui::MediaTabState,
    tools: tools_gui::ToolsState,
    last_dup_tab: AppTab,
    last_sys_tab: AppTab,
    last_sort_tab: AppTab,
    /// Файл из списка ошибок анализа, ожидающий подтверждения Корзины.
    analysis_trash_confirm: Option<PathBuf>,
    /// Путь, который только что скопирован, и момент, до которого держим отклик.
    copy_feedback: Option<(String, f64)>,
    general_settings_open: bool,
    /// Целевое состояние модалки «О ПРОЕКТЕ».
    about_open: bool,
    /// Текущая видимость модалки (0…1), управляет масштабом и прозрачностью.
    about_visibility: f32,
    /// Активная анимация: `(монотонное время старта, from, to)`.
    about_animation: Option<(f64, f32, f32)>,
    /// Стартовая заставка с рассыпающейся папкой (один раз за запуск).
    startup_splash: fx::StartupSplash,
    /// Рантайм-состояние подсказок: открываются только кнопкой в настройках.
    onboarding: onboarding_gui::OnboardingState,
    /// Активная вкладка окна «⚙ НАСТРОЙКИ».
    settings_tab: onboarding_gui::SettingsTab,
    cache_usage: config::CacheUsage,
    result_search: String,
    reference_folder: Option<PathBuf>,
    video_charts: charts::ChartsState,
    video_chart_group: Option<usize>,
    video_chart_extension: Option<String>,
    video_chart_scroll_to: Option<usize>,
    /// При запуске с `--minimized` — сразу скрыть окно и показать трей.
    start_minimized: bool,
    /// Окно скрыто в трей; опрашиваем запрос на восстановление.
    in_tray: bool,
    scan_toasts: VecDeque<ScanToast>,
    active_scan_toast: Option<ScanToast>,
}

/// Радиус внешнего контура окна: 8 px в оконном режиме и 0 у развёрнутого.
/// Совпадает с нативным скруглением DWM, поэтому углы не дают острых выступов.
fn window_frame_radius(is_maximized: bool) -> CornerRadius {
    if is_maximized {
        CornerRadius::ZERO
    } else {
        CornerRadius::same(8)
    }
}

/// Плавная синусоида 3.6 с: тёмно-багровая → алая артериальная рамка.
fn window_outline_color(phase: f32) -> Color32 {
    const DEEP: [f32; 4] = [110.0, 14.0, 24.0, 150.0];
    const VIVID: [f32; 4] = [230.0, 32.0, 48.0, 235.0];
    let mix =
        |index: usize| -> u8 { (DEEP[index] + (VIVID[index] - DEEP[index]) * phase).round() as u8 };
    Color32::from_rgba_unmultiplied(mix(0), mix(1), mix(2), mix(3))
}

/// Рисует тонкий пульсирующий контур безрамочного окна поверх интерфейса.
/// Слой `Foreground` неинтерактивен и не перехватывает ввод.
fn paint_window_frame(ctx: &egui::Context, is_maximized: bool, pulse: bool) {
    let rect = ctx.screen_rect();
    let color = if pulse {
        let now = ctx.input(|input| input.time);
        let phase = (now * std::f64::consts::TAU / 3.6).sin() * 0.5 + 0.5;
        ctx.request_repaint_after(Duration::from_millis(33));
        window_outline_color(phase as f32)
    } else {
        Color32::from_rgba_unmultiplied(230, 32, 48, 235)
    };
    let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_window_frame"));
    ctx.layer_painter(layer).with_clip_rect(rect).rect_stroke(
        rect,
        window_frame_radius(is_maximized),
        Stroke::new(1.2_f32, color),
        egui::StrokeKind::Inside,
    );
}

/// Сообщает DWM желаемое скругление внешних углов безрамочного окна:
/// `DWMWCP_ROUND` в оконном режиме и `DWMWCP_DONOTROUND` у развёрнутого.
/// Атрибут обновляется только при смене состояния, не каждый кадр.
#[cfg(target_os = "windows")]
fn sync_native_window_corners(is_maximized: bool) {
    use std::sync::atomic::{AtomicU8, Ordering};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;

    const DO_NOT_ROUND: u8 = 1;
    const ROUND: u8 = 2;
    const UNKNOWN: u8 = u8::MAX;
    static APPLIED: AtomicU8 = AtomicU8::new(UNKNOWN);

    let preference = if is_maximized { DO_NOT_ROUND } else { ROUND };
    if APPLIED.load(Ordering::Relaxed) == preference {
        return;
    }
    let title: Vec<u16> = crate::smart_organizer::MAIN_WINDOW_TITLE
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: заголовок NUL-терминирован, HWND используется только для
    // синхронного вызова DWM, указатель на значение живёт до конца вызова.
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return;
        }
        let value = u32::from(preference);
        let result = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if result >= 0 {
            APPLIED.store(preference, Ordering::Relaxed);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn sync_native_window_corners(_is_maximized: bool) {}

/// Единая компактная карточка-заглушка диаграмм для всех разделов.
/// Показывается вместо панели диаграмм, пока для неё нет данных.
pub(super) fn render_charts_empty_state(ui: &mut egui::Ui, section_title: &str) {
    Frame::new()
        .fill(Color32::from_rgb(15, 20, 29))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(128, 26, 36)))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 44.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new(format!("ДИАГРАММЫ // {section_title}"))
                            .size(11.0)
                            .color(Color32::from_rgb(255, 104, 112))
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "Нет данных для построения диаграмм — запустите проверку, чтобы увидеть распределение.",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
        });
}

/// Возвращает признак развёрнутого окна и запускает resize у внешних 8 px.
fn handle_window_edge_resize(ctx: &egui::Context) -> bool {
    let (pointer_pos, primary_pressed, is_maximized) = ctx.input(|input| {
        (
            input.pointer.hover_pos(),
            input.pointer.primary_pressed(),
            input.viewport().maximized.unwrap_or(false),
        )
    });
    if is_maximized {
        return true;
    }
    let Some(pos) = pointer_pos else {
        return false;
    };
    let rect = ctx.screen_rect();
    if pos.x < rect.left() || pos.x > rect.right() || pos.y < rect.top() || pos.y > rect.bottom() {
        return false;
    }
    const EDGE: f32 = 8.0;
    let left = pos.x <= rect.left() + EDGE;
    let right = pos.x >= rect.right() - EDGE;
    let top = pos.y <= rect.top() + EDGE;
    let bottom = pos.y >= rect.bottom() - EDGE;
    let (direction, cursor) = match (top, bottom, left, right) {
        (true, _, true, _) => (
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNwSe,
        ),
        (true, _, _, true) => (
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        ),
        (_, true, true, _) => (
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeNeSw,
        ),
        (_, true, _, true) => (
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeNwSe,
        ),
        (true, _, _, _) => (
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeVertical,
        ),
        (_, true, _, _) => (
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeVertical,
        ),
        (_, _, true, _) => (
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (_, _, _, true) => (
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeHorizontal,
        ),
        _ => return false,
    };
    if primary_pressed {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
    }
    ctx.set_cursor_icon(cursor);
    false
}

fn window_control_button(ui: &mut Ui, glyph: fx::WindowGlyph, is_close: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(28.0, 26.0), Sense::click());
    let hovered = response.hovered();
    let fill = if hovered && is_close {
        ACCENT_BRIGHT
    } else if hovered {
        Color32::from_rgb(55, 16, 22)
    } else {
        Color32::TRANSPARENT
    };
    let color = if hovered && is_close {
        WHITE
    } else if hovered {
        Color32::from_rgb(255, 112, 122)
    } else {
        Color32::from_rgb(235, 65, 75)
    };
    ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
    fx::paint_window_glyph(ui.painter(), rect, glyph, color);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

#[cfg(windows)]
fn windows_toast_context_ok() -> bool {
    use windows_sys::Win32::UI::Shell::{QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let mut state = 0;
        if SHQueryUserNotificationState(&mut state) != 0 || state != QUNS_ACCEPTS_NOTIFICATIONS {
            return false;
        }
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut process_id = 0_u32;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        process_id == std::process::id()
    }
}

#[cfg(not(windows))]
fn windows_toast_context_ok() -> bool {
    true
}

fn show_in_app_toast(ctx: &egui::Context, in_tray: bool) -> bool {
    if in_tray {
        return false;
    }
    let (focused, minimized) = ctx.input(|input| {
        let viewport = input.viewport();
        (
            viewport.focused.unwrap_or(true),
            viewport.minimized.unwrap_or(false),
        )
    });
    focused && !minimized && windows_toast_context_ok()
}

/// Рисует карточку уведомления и возвращает (клик по карточке, клик по ✕).
fn draw_scan_toast(ctx: &egui::Context, toast: &ScanToast, elapsed: f64, now: f64) -> (bool, bool) {
    const WIDTH: f32 = 320.0;
    const HEIGHT: f32 = 82.0;
    let appear = fx::ease_out_cubic((elapsed / 0.24).clamp(0.0, 1.0) as f32);
    let fade = ((SCAN_TOAST_SECONDS - elapsed) / 0.35).clamp(0.0, 1.0) as f32;
    let alpha = appear * fade;
    let screen = ctx.screen_rect();
    let top_left = pos2(
        screen.right() - 16.0 - WIDTH + (1.0 - appear) * 24.0,
        screen.bottom() - 16.0 - HEIGHT,
    );
    let mut card_clicked = false;
    let mut close_clicked = false;
    egui::Area::new(egui::Id::new("vd_scan_toast"))
        .order(Order::Foreground)
        .fixed_pos(top_left)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(vec2(WIDTH, HEIGHT), Sense::click());
            let close_rect = Rect::from_min_size(
                pos2(rect.right() - 28.0, rect.top() + 8.0),
                vec2(20.0, 20.0),
            );
            let close_response = ui.interact(
                close_rect,
                ui.make_persistent_id("vd_scan_toast_close"),
                Sense::click(),
            );
            let painter = ui.painter();
            // Мягкий красный ореол и тёмная непрозрачная подложка карточки.
            painter.rect_filled(
                rect.expand(3.0),
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(229, 9, 20, (20.0 * alpha) as u8),
            );
            painter.rect_filled(
                rect,
                CornerRadius::same(6),
                fx::fade(Color32::from_rgb(16, 18, 24), alpha),
            );
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.2_f32, fx::fade(ACCENT_BRIGHT, alpha * 0.92)),
                egui::StrokeKind::Inside,
            );
            let dot = pos2(rect.left() + 17.0, rect.top() + 23.0);
            let pulse = 0.5 + 0.5 * (now as f32 * 3.6).sin();
            painter.circle_filled(
                dot,
                8.0,
                fx::fade(
                    Color32::from_rgb(229, 9, 20),
                    0.10 * alpha * (0.6 + 0.4 * pulse),
                ),
            );
            painter.circle_filled(dot, 3.8, fx::fade(Color32::from_rgb(235, 65, 75), alpha));
            let title_clip = Rect::from_min_max(
                pos2(rect.left() + 29.0, rect.top() + 9.0),
                pos2(rect.right() - 32.0, rect.top() + 33.0),
            );
            painter.with_clip_rect(title_clip).text(
                pos2(rect.left() + 29.0, rect.top() + 12.0),
                Align2::LEFT_TOP,
                &toast.title,
                FontId::proportional(13.0),
                fx::fade(WHITE, alpha),
            );
            let body_clip = Rect::from_min_max(
                pos2(rect.left() + 29.0, rect.top() + 35.0),
                pos2(rect.right() - 12.0, rect.bottom() - 9.0),
            );
            painter.with_clip_rect(body_clip).text(
                pos2(rect.left() + 29.0, rect.top() + 37.0),
                Align2::LEFT_TOP,
                &toast.body,
                FontId::proportional(11.5),
                fx::fade(INSPECTOR_LABEL, alpha),
            );
            if close_response.hovered() {
                painter.rect_filled(
                    close_rect,
                    CornerRadius::same(4),
                    fx::fade(Color32::from_rgb(55, 16, 22), alpha),
                );
            }
            let center = close_rect.center();
            let close_stroke =
                Stroke::new(1.3_f32, fx::fade(Color32::from_rgb(235, 65, 75), alpha));
            painter.line_segment(
                [center + vec2(-4.0, -4.0), center + vec2(4.0, 4.0)],
                close_stroke,
            );
            painter.line_segment(
                [center + vec2(4.0, -4.0), center + vec2(-4.0, 4.0)],
                close_stroke,
            );
            let track = Rect::from_min_max(
                pos2(rect.left() + 2.0, rect.bottom() - 4.0),
                pos2(rect.right() - 2.0, rect.bottom() - 1.5),
            );
            painter.rect_filled(
                track,
                CornerRadius::same(1),
                fx::fade(Color32::from_rgb(40, 31, 38), alpha),
            );
            let remaining = (1.0 - elapsed / SCAN_TOAST_SECONDS).clamp(0.0, 1.0) as f32;
            painter.rect_filled(
                Rect::from_min_max(
                    track.min,
                    pos2(track.left() + track.width() * remaining, track.max.y),
                ),
                CornerRadius::same(1),
                fx::fade(ACCENT_BRIGHT, alpha),
            );
            if close_response.hovered() || response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            close_clicked = close_response.clicked();
            card_clicked = response.clicked() && !close_clicked;
        });
    (card_clicked, close_clicked)
}

impl VideoDupesApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx);
        let mut config = config::load();
        normalize_config(&mut config);
        let (tx, rx) = mpsc::channel();
        let photo_tab = media_gui::MediaTabState::new(MediaKind::Photo, config.photo.clone());
        let music_tab = media_gui::MediaTabState::new(MediaKind::Music, config.music.clone());
        let docs_tab =
            media_gui::MediaTabState::new(MediaKind::Documents, config.documents.clone());
        let organizer = organizer_targets_gui::OrganizerTabState::new(&config.organizer);
        let smart_organizer =
            smart_organizer_gui::SmartOrganizerTabState::new(&config.smart_organizer);
        let tools = tools_gui::ToolsState::new(&config.tools);
        let drives = config::detect_drives();
        let broken_files = broken_files_gui::BrokenFilesState::new(&drives);
        let extensions_input = config.extensions.join(", ");
        Self {
            extensions_input,
            config,
            config_dirty: false,
            config_error: None,
            reposition_frames: 12,
            extensions_error: None,
            drives,
            last_clicked_drive: None,
            media_tools: similar::locate_tools(),
            tx,
            rx,
            result: None,
            scanning: false,
            scan_intro_started: None,
            scan_progress: None,
            next_scan_id: 0,
            active_scan_id: 0,
            selected_file: None,
            groups_shown: 40,
            previews: HashMap::new(),
            thumbs: HashMap::new(),
            row_thumbs: RowThumbCache::default(),
            preview_queue: VecDeque::new(),
            preview_in_flight: 0,
            video_analysis_errors_open: false,
            review_open: false,
            compare_mode: true,
            review_finish: None,
            pending_delete_report: None,
            freed_animation: None,
            folder_pick_animation: None,
            center_rect: None,
            removal_choice: RemovalChoice::Trash,
            deleting: false,
            hardlinking: false,
            delete_progress: None,
            status: None,
            last_delete_messages: Vec::new(),
            active_tab: AppTab::Video,
            scan_cut_seed: 0,
            tab_cut_seed: 0,
            tab_blade_started: None,
            tab_transition_counter: 0,
            last_active_tab: None,
            main_underline: None,
            main_underline_from: None,
            sub_underline: None,
            sub_underline_from: None,
            system_cut_started: None,
            system_cut_seed: 0,
            system: system_gui::SystemTabState::new(),
            broken_files,
            organizer,
            smart_organizer,
            photo_tab,
            music_tab,
            docs_tab,
            tools,
            last_dup_tab: AppTab::Video,
            last_sys_tab: AppTab::Tails,
            last_sort_tab: AppTab::SortTargets,
            analysis_trash_confirm: None,
            copy_feedback: None,
            general_settings_open: false,
            about_open: false,
            about_visibility: 0.0,
            about_animation: None,
            startup_splash: fx::StartupSplash::new(),
            onboarding: onboarding_gui::OnboardingState::default(),
            settings_tab: onboarding_gui::SettingsTab::General,
            cache_usage: config::CacheUsage::default(),
            result_search: String::new(),
            reference_folder: None,
            video_charts: charts::ChartsState::default(),
            video_chart_group: None,
            video_chart_extension: None,
            video_chart_scroll_to: None,
            start_minimized: false,
            in_tray: false,
            scan_toasts: VecDeque::new(),
            active_scan_toast: None,
        }
    }

    /// Свернуть окно в трей: скрыть окно и очистить кэши UI-текстур/превью,
    /// оставив лёгкий фоновый таймер автосортировки.
    fn enter_tray(&mut self, ctx: &egui::Context) {
        self.in_tray = true;
        self.previews.clear();
        self.thumbs.clear();
        self.preview_queue.clear();
        self.row_thumbs = RowThumbCache::default();
        self.organizer.previews.clear();
        self.organizer.thumbs.clear();
        self.organizer.preview_queue.clear();
        crate::smart_organizer::enter_tray();
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    /// Включён ли фоновый агент в трее (ежедневная тихая автосортировка).
    fn background_tray_enabled(&self) -> bool {
        self.config.smart_organizer.auto_sort_enabled
    }

    /// Полное завершение: сохранить конфигурацию, убрать значок трея и выйти.
    fn exit_completely(&mut self) -> ! {
        self.sync_tab_configs();
        let _ = config::save(&self.config);
        crate::smart_organizer::remove_tray_icon_now();
        std::process::exit(0);
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some(StatusMessage {
            text: text.into(),
            error,
        });
    }

    fn active_tab_scanning(&self) -> bool {
        match self.active_tab {
            AppTab::Video => self.scanning,
            AppTab::Photo => self.photo_tab.scanning,
            AppTab::Music => self.music_tab.scanning,
            AppTab::Documents => self.docs_tab.scanning,
            AppTab::System => self.system.scanning,
            AppTab::BrokenFiles => self.broken_files.scanning,
            AppTab::Space => self.tools.space_scanning(),
            AppTab::Tails => self.tools.tails_scanning(),
            AppTab::SortTargets => self.organizer.scanning,
            AppTab::SortSmart => self.smart_organizer.scanning,
        }
    }

    fn queue_scan_toast(
        &mut self,
        ctx: &egui::Context,
        target: AppTab,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        if !show_in_app_toast(ctx, self.in_tray) {
            return;
        }
        if self.scan_toasts.len() >= 3 {
            self.scan_toasts.pop_front();
        }
        self.scan_toasts.push_back(ScanToast {
            target,
            title: title.into(),
            body: body.into(),
            started: 0.0,
        });
        ctx.request_repaint();
    }

    fn show_scan_toast(&mut self, ctx: &egui::Context, now: f64) {
        if self.active_scan_toast.is_none() && self.scan_toasts.is_empty() {
            return;
        }
        if !show_in_app_toast(ctx, self.in_tray) {
            self.active_scan_toast = None;
            self.scan_toasts.clear();
            return;
        }
        if self.active_scan_toast.is_none() {
            let Some(mut toast) = self.scan_toasts.pop_front() else {
                return;
            };
            toast.started = now;
            self.active_scan_toast = Some(toast);
        }
        let elapsed = self
            .active_scan_toast
            .as_ref()
            .map_or(0.0, |toast| now - toast.started);
        if elapsed >= SCAN_TOAST_SECONDS {
            self.active_scan_toast = None;
            ctx.request_repaint();
            return;
        }
        let Some(toast) = self.active_scan_toast.clone() else {
            return;
        };
        let (card_clicked, close_clicked) = draw_scan_toast(ctx, &toast, elapsed, now);
        if close_clicked {
            self.active_scan_toast = None;
            ctx.request_repaint();
        } else if card_clicked {
            self.active_scan_toast = None;
            self.activate_tab(ctx, toast.target);
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    /// Воспроизводит звуковой эффект с учётом настроек и CLI-режима.
    pub(super) fn play_sound(&self, event: SoundEvent) {
        sound::play(event, &self.config);
    }

    fn persist_config(&mut self) {
        if !self.config_dirty {
            return;
        }
        self.sync_tab_configs();
        self.config_dirty = false;
        match config::save(&self.config) {
            Ok(()) => self.config_error = None,
            Err(error) => self.config_error = Some(error),
        }
    }

    /// Тихо сохраняет настройки перед стартом сканирования: последние
    /// выбранные диски и фильтры уже применены, а ошибка фоновой записи
    /// (например, `os error 5` на Windows) не должна показываться красным
    /// баннером поверх идущего сканирования.
    fn save_config_silently(&mut self) {
        self.config_dirty = false;
        self.config_error = None;
        let _ = config::save(&self.config);
    }

    fn sync_tab_configs(&mut self) {
        self.config.photo = self.photo_tab.config.clone();
        self.config.music = self.music_tab.config.clone();
        self.config.documents = self.docs_tab.config.clone();
        self.config.tools = self.tools.to_config();
        self.organizer.apply_keyword_edits();
        self.config.organizer = self.organizer.to_config();
        self.config.smart_organizer = self.smart_organizer.to_config();
    }

    fn receive_messages(&mut self, ctx: &egui::Context) {
        // Dry-Run «Умной раскладки» живёт в отдельном канале: опрашиваем его
        // в каждом кадре, даже если открыта другая вкладка.
        smart_organizer_gui::poll_smart_scan(self, ctx);
        loop {
            match self.rx.try_recv() {
                Ok(UiMessage::ScanFinished {
                    id,
                    outcome,
                    cancelled,
                }) => {
                    if id != self.active_scan_id {
                        continue;
                    }
                    self.scanning = false;
                    self.scan_progress = None;
                    match outcome {
                        Ok(model) => {
                            let group_count = model.groups.len();
                            let file_count = model.total_files();
                            let reclaimable = model.reclaimable_bytes();
                            let failed = model.failed_analysis;
                            self.result = Some(model);
                            self.selected_file = None;
                            self.groups_shown = 40;
                            self.video_chart_group = None;
                            self.video_chart_extension = None;
                            self.video_chart_scroll_to = None;
                            self.review_open = false;
                            if group_count == 0 {
                                self.set_status(
                                    if failed > 0 {
                                        format!("Подходящих групп не найдено; не удалось проанализировать файлов: {failed}.")
                                    } else {
                                        "Дубликаты не найдены. Файлы не изменялись.".into()
                                    },
                                    failed > 0,
                                );
                            } else {
                                self.set_status(
                                    format!(
                                        "Сканирование завершено: групп {group_count}, файлов {file_count}{}.",
                                        if failed > 0 {
                                            format!("; ошибок анализа: {failed}")
                                        } else {
                                            String::new()
                                        }
                                    ),
                                    false,
                                );
                            }
                            let body = if group_count == 0 {
                                "Дубликаты не найдены.".to_string()
                            } else {
                                format!(
                                    "Групп: {group_count}; файлов: {file_count}. Можно открыть список на удаление."
                                )
                            };
                            send_scan_notification(body, self.config.notifications_enabled);
                            self.queue_scan_toast(
                                ctx,
                                AppTab::Video,
                                "ПОИСК ВИДЕО ЗАВЕРШЁН",
                                format!(
                                    "Найдено: {group_count} групп · {}",
                                    format_size(reclaimable)
                                ),
                            );
                            self.play_sound(SoundEvent::ScanComplete);
                        }
                        Err(error) => {
                            if cancelled {
                                self.set_status(
                                    "Сканирование отменено. Файлы не изменялись.",
                                    false,
                                );
                            } else {
                                self.set_status(format!("Ошибка сканирования: {error}"), true);
                                self.play_sound(SoundEvent::Warning);
                            }
                        }
                    }
                }
                Ok(UiMessage::PreviewReady {
                    path,
                    thumbnail,
                    result,
                }) => {
                    self.preview_in_flight = self.preview_in_flight.saturating_sub(1);
                    let state = match result {
                        Ok(image) => {
                            let PreviewImage {
                                width,
                                height,
                                rgba,
                                meta,
                            } = image;
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [width as usize, height as usize],
                                &rgba,
                            );
                            let name = format!("preview:{}:{thumbnail}", path.display());
                            let texture =
                                ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
                            PreviewState::Ready { texture, meta }
                        }
                        Err(error) => PreviewState::Failed(error),
                    };
                    let target = if thumbnail {
                        &mut self.thumbs
                    } else {
                        &mut self.previews
                    };
                    if target.contains_key(&path) {
                        target.insert(path, state);
                    }
                }
                Ok(UiMessage::DeleteFinished(report)) => {
                    if self.review_finish.is_some() {
                        // Работа уже выполнена, но церемония с клинком ещё
                        // идёт: покажем итог и счётчик после её завершения.
                        self.pending_delete_report = Some(report);
                    } else {
                        let now = ctx.input(|input| input.time);
                        self.finish_delete(report, now);
                    }
                }
                Ok(UiMessage::MediaScanFinished {
                    tab,
                    id,
                    outcome,
                    cancelled,
                }) => {
                    media_gui::handle_scan_finished(self, tab, id, outcome, cancelled, ctx);
                }
                Ok(UiMessage::MediaPreviewReady {
                    tab,
                    path,
                    thumbnail,
                    result,
                }) => {
                    self.preview_in_flight = self.preview_in_flight.saturating_sub(1);
                    media_gui::handle_preview_ready(self, tab, path, thumbnail, result, ctx);
                }
                Ok(UiMessage::RowThumbReady { tab, path, result }) => {
                    let cache = match tab {
                        MediaKind::Video => &mut self.row_thumbs,
                        MediaKind::Photo => &mut self.photo_tab.row_thumbs,
                        _ => continue,
                    };
                    cache.complete(ctx, tab, path, result);
                    ctx.request_repaint();
                }
                Ok(UiMessage::MediaDeleteFinished { tab, report }) => {
                    let now = ctx.input(|input| input.time);
                    media_gui::handle_delete_finished(self, tab, report, now);
                }
                Ok(UiMessage::SystemScanFinished(scan)) => {
                    let files = scan.total_files();
                    let bytes = scan.total_bytes();
                    if system_gui::handle_scan_finished(self, *scan) {
                        self.queue_scan_toast(
                            ctx,
                            AppTab::System,
                            "АНАЛИЗ СИСТЕМЫ ЗАВЕРШЁН",
                            format!("Элементов: {files} · {}", format_size(bytes)),
                        );
                    }
                }
                Ok(UiMessage::SystemCleanFinished(report)) => {
                    system_gui::handle_clean_finished(self, *report, ctx);
                }
                Ok(UiMessage::ToolsSpaceFinished(scan)) => {
                    let body = format!(
                        "Объём: {} · папок: {} · файлов: {}",
                        format_size(scan.total_bytes),
                        scan.folders.len(),
                        scan.files.len()
                    );
                    if tools_gui::handle_space_finished(self, *scan) {
                        self.queue_scan_toast(ctx, AppTab::Space, "АНАЛИЗ МЕСТА ЗАВЕРШЁН", body);
                    }
                }
                Ok(UiMessage::ToolsTailsFinished(scan)) => {
                    let total_bytes: u64 = scan.items.iter().map(|item| item.bytes).sum();
                    let body = format!(
                        "Найдено: {} элементов · {}",
                        scan.items.len(),
                        format_size(total_bytes)
                    );
                    if tools_gui::handle_tails_finished(self, *scan) {
                        self.queue_scan_toast(ctx, AppTab::Tails, "ПОИСК ХВОСТОВ ЗАВЕРШЁН", body);
                    }
                }
                Ok(UiMessage::ToolsDeleteFinished(report)) => {
                    tools_gui::handle_delete_finished(self, report, ctx);
                }
                Ok(UiMessage::OrganizerScanFinished { id, scan }) => {
                    organizer_targets_gui::handle_scan_finished(self, id, *scan, ctx);
                }
                Ok(UiMessage::OrganizerPreviewReady {
                    path,
                    thumbnail,
                    result,
                }) => {
                    organizer_targets_gui::handle_preview_ready(self, path, thumbnail, result, ctx);
                }
                Ok(UiMessage::OrganizerMoveFinished(outcome)) => {
                    organizer_targets_gui::handle_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::OrganizerUndoFinished(outcome)) => {
                    organizer_targets_gui::handle_undo_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::SmartOrganizerMoveFinished(outcome)) => {
                    smart_organizer_gui::handle_smart_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::SmartOrganizerDuplicatesFinished { trashed, errors }) => {
                    smart_organizer_gui::handle_smart_duplicates_finished(
                        self, trashed, errors, ctx,
                    );
                }
                Ok(UiMessage::SmartOrganizerUndoFinished {
                    outcome,
                    had_transaction,
                }) => {
                    smart_organizer_gui::handle_smart_undo_finished(
                        self,
                        *outcome,
                        had_transaction,
                        ctx,
                    );
                }
                Ok(UiMessage::BrokenScanFinished(outcome)) => {
                    broken_files_gui::handle_scan_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BrokenMoveFinished(outcome)) => {
                    broken_files_gui::handle_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BrokenUndoFinished(outcome)) => {
                    broken_files_gui::handle_undo_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::HardlinkFinished(report)) => {
                    self.hardlinking = false;
                    self.delete_progress = None;
                    if report.converted > 0 || report.already_linked > 0 {
                        if let Some(model) = &mut self.result {
                            for group in &mut model.groups {
                                group.selected.clear();
                            }
                        }
                    }
                    self.last_delete_messages = report.errors.clone();
                    let failed_suffix = if report.failed > 0 {
                        format!(" Не заменено файлов: {}.", report.failed)
                    } else {
                        String::new()
                    };
                    self.set_status(
                        format!(
                            "Жёсткие ссылки: заменено {}, уже были ссылками {}, освобождено {}.{}",
                            report.converted,
                            report.already_linked,
                            format_size(report.freed_bytes),
                            failed_suffix
                        ),
                        report.failed > 0,
                    );
                    ctx.request_repaint();
                }
                Ok(UiMessage::AnalysisTrashFinished { path, result }) => {
                    match result {
                        Ok(()) => {
                            self.remove_failed_analysis_path(&path);
                            self.set_status(
                                format!("Файл перемещён в Корзину: {}", path.display()),
                                false,
                            );
                        }
                        Err(error) => {
                            self.set_status(
                                format!("Не удалось отправить в Корзину: {error}"),
                                true,
                            );
                        }
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn ensure_preview(&mut self, path: &Path, thumbnail: bool) {
        let exists = if thumbnail {
            self.thumbs.contains_key(path)
        } else {
            self.previews.contains_key(path)
        };
        if exists {
            return;
        }
        let target = if thumbnail {
            &mut self.thumbs
        } else {
            &mut self.previews
        };
        target.insert(path.to_path_buf(), PreviewState::Loading);
        self.preview_queue.push_back(PreviewJob {
            path: path.to_path_buf(),
            thumbnail,
        });
    }

    fn pump_previews(&mut self, ctx: &egui::Context) {
        let tools = self.media_tools.clone();
        while self.preview_in_flight < PREVIEW_WORKERS {
            let Some(job) = self.preview_queue.pop_front() else {
                break;
            };
            self.preview_in_flight += 1;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            let tools = tools.clone();
            std::thread::spawn(move || {
                let (width, height) = if job.thumbnail {
                    (THUMB_WIDTH, THUMB_HEIGHT)
                } else {
                    (similar::PREVIEW_WIDTH, similar::PREVIEW_HEIGHT)
                };
                let result = similar::load_preview_sized(tools.as_ref(), &job.path, width, height);
                let _ = tx.send(UiMessage::PreviewReady {
                    path: job.path,
                    thumbnail: job.thumbnail,
                    result,
                });
                ctx.request_repaint();
            });
        }
        self.pump_media_previews(ctx);
        match self.active_tab {
            AppTab::Video if !self.scanning && !self.deleting => {
                pump_row_thumb_queue(ctx, &self.tx, MediaKind::Video, &mut self.row_thumbs)
            }
            AppTab::Photo if !self.photo_tab.scanning && !self.photo_tab.deleting => {
                pump_row_thumb_queue(
                    ctx,
                    &self.tx,
                    MediaKind::Photo,
                    &mut self.photo_tab.row_thumbs,
                )
            }
            _ => {}
        }
    }

    /// Продвигает тайминги после отрисовки кадра: закрывает ревью, когда
    /// клинок закончил работу, и запускает счётчик освобождённого места.
    fn advance_animations(&mut self, now: f64) {
        if let Some(animation) = self.review_finish {
            if (now - animation.started) >= f64::from(REVIEW_FINISH_SECONDS) {
                self.review_finish = None;
                self.review_open = false;
                if let Some(report) = self.pending_delete_report.take() {
                    self.finish_delete(report, now);
                }
            }
        }
        if let Some(animation) = self.freed_animation {
            if (now - animation.started) >= f64::from(FREED_BANNER_SECONDS) {
                self.freed_animation = None;
            }
        }
    }

    /// Запускает стартовую заставку в первом кадре, продвигает её по времени
    /// и завершает досрочно по любому клику мыши или нажатию клавиши.
    fn update_startup_splash(&mut self, ctx: &egui::Context, now: f64) {
        if self.config.animations == AnimationMode::Off {
            self.startup_splash.skip();
            return;
        }
        if self.startup_splash.is_pending() {
            self.startup_splash.start(now);
        }
        let was_running = self.startup_splash.is_active();
        let dismiss = was_running
            && ctx.input(|input| {
                input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::PointerButton { pressed: true, .. }
                            | egui::Event::Key { pressed: true, .. }
                    )
                })
            });
        if dismiss {
            self.startup_splash.skip();
        }
        self.startup_splash.advance(now);
        if was_running {
            // Невидимая полноэкранная область выше панелей принимает клик,
            // закрывающий заставку, и не даёт ему нажать элемент под ней.
            let screen = ctx.screen_rect();
            let _ = egui::Area::new(egui::Id::new("vd_startup_splash_blocker"))
                .order(Order::Foreground)
                .fixed_pos(screen.min)
                .show(ctx, |ui| {
                    let _ = ui.allocate_exact_size(screen.size(), Sense::click());
                });
        }
    }

    fn paint_startup_splash(&self, ctx: &egui::Context, now: f64) {
        let rect = ctx.screen_rect();
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_startup_splash"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        self.startup_splash.paint(&painter, rect, now);
    }

    fn has_active_animation(&self, now: f64) -> bool {
        if self.startup_splash.is_active() {
            return true;
        }
        if self.folder_pick_animation.is_some() {
            return true;
        }
        if self.scanning
            || self.deleting
            || self.hardlinking
            || self.photo_tab.scanning
            || self.photo_tab.deleting
            || self.music_tab.scanning
            || self.music_tab.deleting
            || self.docs_tab.scanning
            || self.docs_tab.deleting
            || self.system.is_busy()
            || self.broken_files.is_busy()
            || self.tools.is_busy()
            || self.organizer.is_busy()
            || self.smart_organizer.is_busy()
        {
            return true;
        }
        if self.config.animations != AnimationMode::Full {
            return false;
        }
        self.review_finish.is_some()
            || self.scan_intro_active(now)
            || self.freed_animation.is_some()
            || self
                .tab_blade_started
                .is_some_and(|started| (now - started) < f64::from(fx::SCANNER_SWEEP_SECONDS))
            || self.about_open
            || self.about_visibility > 0.001
            || self
                .system_cut_started
                .is_some_and(|started| (now - started) < f64::from(SCAN_CUT_SECONDS))
            || self.photo_tab.is_animating(now)
            || self.music_tab.is_animating(now)
            || self.docs_tab.is_animating(now)
            || self.tools.is_animating(now)
            || self.organizer.is_animating(now)
            // «Матрица» итогов системы крутится, пока не сменится графиками.
            || (self.active_tab == AppTab::System
                && self.system.outcome.is_some()
                && !self.system.show_dashboard)
    }

    fn ambient_active(&self) -> bool {
        self.active_tab == AppTab::Video
            && self.result.is_none()
            && !self.scanning
            && !self.deleting
            && !self.general_settings_open
            && self.config.animations != AnimationMode::Off
    }

    /// Прогресс скольжения подчёркиваний по тому же таймеру и кривой, что и
    /// Cyber-Scanner: 0…1 за `SCANNER_SWEEP_SECONDS` с `ease_out_quint`.
    fn tab_slide_ease(&self, now: f64) -> f32 {
        match self.tab_blade_started {
            Some(started) => {
                let t =
                    ((now - started) / f64::from(fx::SCANNER_SWEEP_SECONDS)).clamp(0.0, 1.0) as f32;
                fx::ease_out_quint(t)
            }
            None => 1.0,
        }
    }

    fn paint_tab_transition(&self, ctx: &egui::Context, now: f64) {
        let Some(started) = self.tab_blade_started else {
            return;
        };
        let elapsed = (now - started) as f32;
        // Cyber-Scanner живёт ровно 0.18 с: за пределами окна ни эффекта,
        // ни запроса перерисовки — вкладка не создаёт idle-нагрузку.
        if elapsed < 0.0 || elapsed >= fx::SCANNER_SWEEP_SECONDS {
            return;
        }
        // Сканер рисуется только в пределах рабочей области CentralPanel.
        let rect = self
            .center_rect
            .unwrap_or_else(|| ctx.screen_rect())
            .intersect(ctx.screen_rect());
        if rect.width() <= 4.0 || rect.height() <= 4.0 {
            return;
        }
        if self.config.screen_shake_enabled {
            if let Some(central) = self.center_rect {
                fx::apply_tab_content_shake(ctx, central, elapsed, self.tab_cut_seed);
            }
        }
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_tab_cut"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        // Кадры запрашиваются строго пока сканер активен (elapsed < 0.18 с).
        ctx.request_repaint();
        fx::paint_cyber_scanner(&painter, rect, elapsed);
    }

    fn paint_system_cut(&self, ctx: &egui::Context, now: f64) {
        if self.config.animations != AnimationMode::Full {
            return;
        }
        let Some(started) = self.system_cut_started else {
            return;
        };
        let elapsed = (now - started) as f32;
        if elapsed < 0.0 || elapsed >= SCAN_CUT_SECONDS {
            return;
        }
        let rect = ctx.screen_rect();
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_system_cut"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        fx::paint_scan_cut(&painter, rect, elapsed, self.system_cut_seed);
    }

    /// Забирает событие выбора папки (его пишет общий пикер источников и
    /// «УБОРКА») и запускает 0.85-секундный оверлей подтверждения.
    fn collect_folder_pick_animation(&mut self, ctx: &egui::Context) {
        let picked = ctx.data_mut(|data| {
            data.get_temp::<Option<(PathBuf, Instant)>>(egui::Id::new(FOLDER_PICK_EVENT_ID))
                .flatten()
        });
        let Some((folder, started)) = picked else {
            return;
        };
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(FOLDER_PICK_EVENT_ID),
                Option::<(PathBuf, Instant)>::None,
            );
        });
        if self.config.animations != AnimationMode::Off {
            self.folder_pick_animation = Some(fx::FolderPickAnimation::new(folder, started));
        }
    }

    /// Рисует неинтерактивный `Area` строго по центру рабочей области и
    /// запрашивает кадры только пока анимация активна (после 0.85 с — ноль
    /// фоновой нагрузки). Клики проходят сквозь оверлей сразу.
    fn paint_folder_pick_animation(&mut self, ctx: &egui::Context) {
        if self.config.animations == AnimationMode::Off {
            self.folder_pick_animation = None;
            return;
        }
        let Some(anim) = self.folder_pick_animation.clone() else {
            return;
        };
        if !anim.is_active() {
            self.folder_pick_animation = None;
            return;
        }
        let workspace = self
            .center_rect
            .unwrap_or_else(|| ctx.screen_rect())
            .intersect(ctx.screen_rect());
        if workspace.width() > 4.0 && workspace.height() > 4.0 {
            let panel_size = fx::FolderPickAnimation::panel_size(workspace);
            let panel_rect = Rect::from_center_size(workspace.center(), panel_size);
            egui::Area::new(egui::Id::new("vd_folder_pick"))
                .order(Order::Foreground)
                .interactable(false)
                .fixed_pos(panel_rect.min)
                .show(ctx, |ui| {
                    let (rect, _) = ui.allocate_exact_size(panel_rect.size(), Sense::hover());
                    anim.paint(ui.painter(), rect);
                });
        }
        ctx.request_repaint();
    }

    fn show_header(&mut self, ctx: &egui::Context) {
        let mut switch_to: Option<AppTab> = None;
        let mut open_general_settings = false;
        let mut open_about = false;
        let mut window_action: Option<WindowControlAction> = None;
        let now = ctx.input(|input| input.time);
        let is_maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        let (scanning, deleting) = match self.active_tab {
            AppTab::Video => (self.scanning, self.deleting || self.hardlinking),
            AppTab::Photo => (self.photo_tab.scanning, self.photo_tab.deleting),
            AppTab::Music => (self.music_tab.scanning, self.music_tab.deleting),
            AppTab::Documents => (self.docs_tab.scanning, self.docs_tab.deleting),
            AppTab::System => (self.system.scanning, self.system.cleaning),
            AppTab::BrokenFiles => (
                self.broken_files.scanning,
                self.broken_files.moving || self.broken_files.undoing,
            ),
            AppTab::Space | AppTab::Tails => (self.tools.is_busy(), false),
            AppTab::SortTargets => (self.organizer.scanning, self.organizer.moving),
            AppTab::SortSmart => (
                self.smart_organizer.scanning,
                self.smart_organizer.moving
                    || self.smart_organizer.trash_busy
                    || self.smart_organizer.undo_busy,
            ),
        };
        let status_text = if scanning {
            if self.active_tab == AppTab::System {
                "ИДЁТ АНАЛИЗ СИСТЕМЫ"
            } else if self.active_tab == AppTab::BrokenFiles {
                "ИДЁТ ПОИСК БИТЫХ ФАЙЛОВ"
            } else if self.active_tab == AppTab::Space {
                "ИДЁТ АНАЛИЗ МЕСТА"
            } else if self.active_tab == AppTab::Tails {
                "ИДЁТ ПОИСК ХВОСТОВ"
            } else if self.active_tab == AppTab::SortTargets {
                "ИДЁТ ПОИСК ПО ВАРИАЦИЯМ"
            } else if self.active_tab == AppTab::SortSmart {
                "ИДЁТ DRY-RUN АНАЛИЗ"
            } else {
                "ИДЁТ СКАНИРОВАНИЕ"
            }
        } else if deleting {
            if self.active_tab == AppTab::Video && self.hardlinking {
                "ИДЁТ ЗАМЕНА ССЫЛКАМИ"
            } else if self.active_tab == AppTab::System {
                "ИДЁТ ОЧИСТКА СИСТЕМЫ"
            } else if self.active_tab == AppTab::BrokenFiles {
                "ИДЁТ ПЕРЕНОС В КАРАНТИН"
            } else if self.active_tab == AppTab::Tails {
                "ИДЁТ УБОРКА ХВОСТОВ"
            } else if self.active_tab.is_sort() {
                "ИДЁТ ПЕРЕНОС ФАЙЛОВ"
            } else {
                "ИДЁТ УДАЛЕНИЕ"
            }
        } else {
            "ГОТОВ"
        };
        let status_busy = scanning || deleting;
        // Пентаграмма в шапке: один спокойный оборот за 20 секунд.
        let logo_angle = if self.config.animations != AnimationMode::Off {
            (now * std::f64::consts::TAU / 20.0) as f32
        } else {
            0.0
        };
        let active_mode = if self.active_tab.is_duplicates() {
            0
        } else if self.active_tab.is_system() {
            1
        } else {
            2
        };
        let main_modes: [(&str, AppTab); 3] = [
            ("ПОИСК ДУБЛИКАТОВ ФАЙЛОВ", self.last_dup_tab),
            ("ОЧИСТКА СИСТЕМЫ", self.last_sys_tab),
            ("СОРТИРОВКА", self.last_sort_tab),
        ];
        // Скользящее подчёркивание главных вкладок: та же кривая и тот же
        // таймер, что у кровавого разреза.
        let main_slide = self.tab_slide_ease(now);
        let main_from = self.main_underline_from;
        let mut main_underline_now: Option<(f32, f32)> = None;
        let header_panel = egui::TopBottomPanel::top("main_top_header")
            .exact_height(74.0)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(HEADER_BG)
                    .inner_margin(Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(46.0, 46.0), Sense::hover());
                    paint_pentagram_rotating(
                        ui.painter(),
                        icon_rect.shrink(3.0),
                        ACCENT_BRIGHT,
                        logo_angle,
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("VOID_CLEANER")
                                .size(25.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.label(
                            RichText::new("ОЧИСТКА, СОРТИРОВКА И КОНТРОЛЬ МЕДИА // SYSTEM")
                                .size(11.5)
                                .color(MUTED),
                        );
                    });
                    ui.add_space(10.0);
                    // Ровно три равные прямоугольные вкладки главных режимов.
                    let remaining = ui.available_width();
                    let probe_busy = ui.painter().layout_no_wrap(
                        status_text.to_owned(),
                        FontId::proportional(12.0),
                        ACCENT_BRIGHT,
                    );
                    let probe_ready = ui.painter().layout_no_wrap(
                        "ГОТОВ".to_owned(),
                        FontId::proportional(12.0),
                        TEXT,
                    );
                    let probe_settings = ui.painter().layout_no_wrap(
                        "⚙ НАСТРОЙКИ".to_owned(),
                        FontId::proportional(12.0),
                        TEXT,
                    );
                    let probe_about = ui.painter().layout_no_wrap(
                        "О ПРОЕКТЕ".to_owned(),
                        FontId::proportional(12.0),
                        TEXT,
                    );
                    let badge_probe = probe_busy.size().x.max(probe_ready.size().x) + 18.0;
                    let settings_probe = (probe_settings.size().x + 22.0).max(44.0);
                    let about_probe = (probe_about.size().x + 22.0).max(44.0);
                    // Справа в одной строке живут 4 оконные кнопки, «НАСТРОЙКИ»
                    // «О ПРОЕКТЕ» и статус-бейдж — резервируем всю строку целиком.
                    let window_controls_w = 4.0 * 28.0 + 3.0 * 3.0;
                    let right_reserve = window_controls_w
                        + 6.0
                        + settings_probe
                        + 6.0
                        + about_probe
                        + 8.0
                        + badge_probe
                        + 18.0;
                    let center_w = (remaining - right_reserve).max(320.0);
                    let (center_rect, center_response) =
                        ui.allocate_exact_size(vec2(center_w, 46.0), Sense::click_and_drag());
                    let gap = 6.0_f32;
                    let tab_w = ((center_rect.width() - gap * 2.0) / 3.0).clamp(118.0, 230.0);
                    let total_w = tab_w * 3.0 + gap * 2.0;
                    let start_x = center_rect.center().x - total_w / 2.0;
                    let tab_top = center_rect.center().y - 18.0;
                    let mut tab_rects = Vec::with_capacity(main_modes.len());
                    for (index, (label, target)) in main_modes.iter().enumerate() {
                        let rect = Rect::from_min_size(
                            pos2(start_x + index as f32 * (tab_w + gap), tab_top),
                            vec2(tab_w, 36.0),
                        );
                        tab_rects.push(rect);
                        let response = ui.interact(
                            rect,
                            ui.id().with(("vd_main_mode", index)),
                            Sense::click(),
                        );
                        let active = active_mode == index;
                        let hovered = response.hovered();
                        if active {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::ZERO,
                                Color32::from_rgb(24, 24, 31),
                            );
                        } else if hovered {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::ZERO,
                                Color32::from_rgb(18, 18, 24),
                            );
                        }
                        let text_color = if active || hovered {
                            INSPECTOR_VALUE
                        } else {
                            INSPECTOR_LABEL
                        };
                        let galley = ui.painter().layout_no_wrap(
                            (*label).to_owned(),
                            FontId::proportional(13.5),
                            text_color,
                        );
                        ui.painter().galley(
                            pos2(
                                rect.center().x - galley.size().x / 2.0,
                                rect.center().y - galley.size().y / 2.0,
                            ),
                            galley,
                            text_color,
                        );
                        if active {
                            let from = main_from.unwrap_or((rect.left(), rect.width()));
                            let left = lerp(from.0, rect.left(), main_slide);
                            let width = lerp(from.1, rect.width(), main_slide);
                            main_underline_now = Some((left, width));
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    pos2(left, rect.bottom() - 3.0),
                                    pos2(left + width, rect.bottom()),
                                ),
                                CornerRadius::ZERO,
                                ACCENT_BRIGHT,
                            );
                        }
                        if hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if response.clicked() && !active {
                            switch_to = Some(*target);
                        }
                    }
                    let pressed_on_tab = ui
                        .input(|input| input.pointer.press_origin())
                        .is_some_and(|pos| tab_rects.iter().any(|rect| rect.contains(pos)));
                    if !pressed_on_tab {
                        if center_response.drag_started() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if center_response.double_clicked() {
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                        }
                    }
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 58.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing = vec2(3.0, 0.0);
                            let close = window_control_button(ui, fx::WindowGlyph::Close, true);
                            if close.on_hover_text("Закрыть").clicked() {
                                window_action = Some(WindowControlAction::Close);
                            }
                            let toggle = window_control_button(
                                ui,
                                if is_maximized {
                                    fx::WindowGlyph::Restore
                                } else {
                                    fx::WindowGlyph::Maximize
                                },
                                false,
                            );
                            if toggle
                                .on_hover_text(if is_maximized {
                                    "Свернуть в окно"
                                } else {
                                    "Развернуть"
                                })
                                .clicked()
                            {
                                window_action = Some(WindowControlAction::ToggleMaximize);
                            }
                            let minimize =
                                window_control_button(ui, fx::WindowGlyph::Minimize, false);
                            if minimize.on_hover_text("Свернуть").clicked() {
                                window_action = Some(WindowControlAction::Minimize);
                            }
                            let tray = window_control_button(ui, fx::WindowGlyph::Tray, false);
                            if tray.on_hover_text("Свернуть в трей").clicked() {
                                window_action = Some(WindowControlAction::Tray);
                            }
                            ui.add_space(6.0);
                            if outline_button(ui, "⚙ НАСТРОЙКИ")
                                .on_hover_text("Общие настройки хранения, анимаций и кэша")
                                .clicked()
                            {
                                open_general_settings = true;
                            }
                            ui.add_space(6.0);
                            if outline_button(ui, "О ПРОЕКТЕ")
                                .on_hover_text("Сведения о проекте и ссылки на сообщество")
                                .clicked()
                            {
                                open_about = true;
                            }
                            ui.add_space(8.0);
                            // Плоский статус-бейдж без рамки и без фона кнопки.
                            let label = if status_busy {
                                status_text
                            } else {
                                "ГОТОВ"
                            };
                            let text_color = if status_busy { ACCENT_BRIGHT } else { TEXT };
                            let galley = ui.painter().layout_no_wrap(
                                label.to_owned(),
                                FontId::proportional(12.0),
                                text_color,
                            );
                            let badge_w = galley.size().x + 18.0;
                            let (rect, _) =
                                ui.allocate_exact_size(vec2(badge_w, 24.0), Sense::hover());
                            let pulse = if status_busy {
                                0.35 + 0.65 * (0.5 + 0.5 * (now as f32 * 4.4).sin())
                            } else {
                                1.0
                            };
                            let dot_color = if status_busy {
                                blend_color(BG, ACCENT_BRIGHT, pulse)
                            } else {
                                Color32::from_rgb(126, 153, 133)
                            };
                            ui.painter().circle_filled(
                                pos2(rect.left() + 4.0, rect.center().y),
                                3.0,
                                dot_color,
                            );
                            ui.painter().galley(
                                pos2(rect.left() + 11.0, rect.center().y - galley.size().y / 2.0),
                                galley,
                                text_color,
                            );
                        },
                    );
                });
            });
        self.main_underline = main_underline_now;
        {
            let rect = header_panel.response.rect;
            ctx.layer_painter(LayerId::new(
                Order::Foreground,
                egui::Id::new("vd_header_border"),
            ))
            .with_clip_rect(rect)
            .line_segment(
                [
                    pos2(rect.left(), rect.bottom() - 0.5),
                    pos2(rect.right(), rect.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(95, 24, 32)),
            );
        }
        if let Some(kind) = switch_to {
            self.activate_tab(ctx, kind);
        }
        match window_action {
            Some(WindowControlAction::Tray) => self.enter_tray(ctx),
            Some(WindowControlAction::Minimize) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            Some(WindowControlAction::ToggleMaximize) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
            Some(WindowControlAction::Close) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
        if self.config.animations != AnimationMode::Off {
            // Вращение логотипа требует кадров, даже когда фон и списки статичны.
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if open_general_settings {
            self.general_settings_open = true;
            self.cache_usage = config::cache_usage();
        }
        if open_about {
            self.set_about_open(ctx, now, true);
        }
    }

    /// Запускает или сворачивает модалку «О ПРОЕКТЕ» с 0.18-секундной
    /// ease-out_cubic анимацией; при AnimationMode::Off переключает мгновенно.
    fn set_about_open(&mut self, ctx: &egui::Context, now: f64, open: bool) {
        self.about_open = open;
        let target = if open { 1.0 } else { 0.0 };
        if self.config.animations == AnimationMode::Off {
            self.about_visibility = target;
            self.about_animation = None;
        } else {
            self.about_animation = Some((now, self.about_visibility, target));
        }
        ctx.request_repaint();
    }

    fn advance_about_animation(&mut self, now: f64) {
        let Some((started, from, to)) = self.about_animation else {
            return;
        };
        let t = ((now - started) / f64::from(fx::SCANNER_SWEEP_SECONDS)).clamp(0.0, 1.0) as f32;
        self.about_visibility = from + (to - from) * fx::ease_out_cubic(t);
        if t >= 1.0 {
            self.about_visibility = to;
            self.about_animation = None;
        }
    }

    /// Центрированная модалка «О ПРОЕКТЕ»: затемнение фона, масштаб 0.94→1.0,
    /// пульсирующая алая типографика и две shimmer-кнопки GitHub / Telegram.
    /// Пока окно закрыто и анимация завершена, метод не рисует и не просит кадры.
    fn show_about_modal(&mut self, ctx: &egui::Context, now: f64) {
        self.advance_about_animation(now);
        let opacity = self.about_visibility.clamp(0.0, 1.0);
        if opacity <= 0.001 {
            if self.about_animation.is_some() {
                ctx.request_repaint();
            }
            return;
        }
        let screen = ctx.screen_rect();
        let scale = 0.94 + 0.06 * opacity;
        let card_size = vec2(ABOUT_CARD_WIDTH, ABOUT_CARD_HEIGHT) * scale;
        let card_rect = Rect::from_center_size(screen.center(), card_size);
        let pointer_in_card = ctx
            .input(|input| input.pointer.interact_pos())
            .is_some_and(|pos| card_rect.contains(pos));
        let mut close_requested = ctx.input(|input| input.key_pressed(egui::Key::Escape));

        let scrim_clicked = egui::Area::new(egui::Id::new("vd_about_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha((176.0 * opacity).round() as u8),
                );
                response.clicked()
            })
            .inner;
        if scrim_clicked && !pointer_in_card {
            close_requested = true;
        }

        let mut github_clicked = false;
        let mut telegram_clicked = false;
        let _ = egui::Area::new(egui::Id::new("vd_about_card"))
            .order(Order::Tooltip)
            .fixed_pos(card_rect.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(card_size, Sense::hover());
                let painter = ui.painter();
                let s = scale;
                let at = |x: f32, y: f32| pos2(rect.left() + x * s, rect.top() + y * s);
                let radius = CornerRadius::same(8);
                painter.rect_filled(
                    rect.expand(9.0 * s),
                    CornerRadius::same(12),
                    Color32::from_black_alpha((72.0 * opacity).round() as u8),
                );
                painter.rect_filled(
                    rect,
                    radius,
                    fx::fade(Color32::from_rgb(9, 10, 13), opacity),
                );
                painter.rect_stroke(
                    rect,
                    radius,
                    Stroke::new(
                        1.2_f32 * s,
                        fx::fade(Color32::from_rgb(166, 27, 40), opacity * 0.95),
                    ),
                    egui::StrokeKind::Inside,
                );

                let pulse = (((now as f32) * std::f32::consts::TAU / 2.8).sin() * 0.5 + 0.5)
                    .clamp(0.0, 1.0);
                let pulse_color = blend_color(
                    Color32::from_rgb(165, 18, 30),
                    Color32::from_rgb(250, 44, 62),
                    pulse,
                );
                let red = fx::fade(pulse_color, opacity);
                // Каждая строка рисуется по общей оси X карточки: никакой
                // перенос или разная длина строки не сдвигает её влево.
                let center_x = rect.center().x;
                painter.text(
                    pos2(center_x, rect.top() + 36.0 * s),
                    Align2::CENTER_CENTER,
                    "VOID_CLEANER // О ПРОЕКТЕ",
                    FontId::proportional(15.0 * s),
                    red,
                );
                painter.text(
                    pos2(center_x, rect.top() + 62.0 * s),
                    Align2::CENTER_CENTER,
                    "Задумка и проектировка: pittbur",
                    FontId::proportional(13.5 * s),
                    red,
                );
                // Тэглайн — чистое центрированное двухстрочное разбиение.
                for (line, y) in [
                    ("«Разработано по брейндед системе", 87.0),
                    ("в обнимку с ИИ-ассистентами.»", 103.0),
                ] {
                    painter.text(
                        pos2(center_x, rect.top() + y * s),
                        Align2::CENTER_CENTER,
                        line,
                        FontId::proportional(12.5 * s),
                        red,
                    );
                }

                let badge_text =
                    "Портативная утилита · Без записи в реестр · Удаление только в Корзину";
                let badge_color = fx::fade(Color32::from_rgb(126, 134, 150), opacity);
                let max_badge_w = (ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s;
                let mut badge_font = FontId::proportional(11.0 * s);
                let mut badge_galley =
                    painter.layout_no_wrap(badge_text.to_owned(), badge_font.clone(), badge_color);
                if badge_galley.size().x > max_badge_w {
                    badge_font.size *= max_badge_w / badge_galley.size().x;
                    badge_galley =
                        painter.layout_no_wrap(badge_text.to_owned(), badge_font, badge_color);
                }
                painter.galley(
                    pos2(
                        center_x - badge_galley.size().x / 2.0,
                        rect.top() + 132.0 * s - badge_galley.size().y / 2.0,
                    ),
                    badge_galley,
                    badge_color,
                );
                painter.line_segment(
                    [
                        at(ABOUT_CARD_PADDING, 152.0),
                        at(ABOUT_CARD_WIDTH - ABOUT_CARD_PADDING, 152.0),
                    ],
                    Stroke::new(
                        1.0_f32,
                        fx::fade(Color32::from_rgb(76, 20, 28), opacity * 0.8),
                    ),
                );

                let close_center = at(ABOUT_CARD_WIDTH - 26.0, 26.0);
                let close_rect = Rect::from_center_size(close_center, vec2(26.0, 26.0) * s);
                let close_response =
                    ui.interact(close_rect, ui.id().with("vd_about_close"), Sense::click());
                if close_response.hovered() {
                    painter.circle_filled(
                        close_center,
                        12.0 * s,
                        fx::fade(Color32::from_rgb(48, 18, 24), opacity),
                    );
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let cross_color = if close_response.hovered() {
                    fx::fade(Color32::from_rgb(250, 44, 62), opacity)
                } else {
                    fx::fade(Color32::from_rgb(176, 172, 182), opacity)
                };
                let cross = 5.0 * s;
                let cross_stroke = Stroke::new(1.5_f32 * s, cross_color);
                painter.line_segment(
                    [
                        close_center + vec2(-cross, -cross),
                        close_center + vec2(cross, cross),
                    ],
                    cross_stroke,
                );
                painter.line_segment(
                    [
                        close_center + vec2(cross, -cross),
                        close_center + vec2(-cross, cross),
                    ],
                    cross_stroke,
                );
                if close_response.clicked() {
                    close_requested = true;
                }

                let link_gap = 10.0 * s;
                let link_w = ((ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s - link_gap) / 2.0;
                let link_y = rect.top() + 166.0 * s;
                let github_rect = Rect::from_min_size(
                    pos2(rect.left() + ABOUT_CARD_PADDING * s, link_y),
                    vec2(link_w, 38.0 * s),
                );
                let telegram_rect = Rect::from_min_size(
                    pos2(github_rect.right() + link_gap, link_y),
                    vec2(link_w, 38.0 * s),
                );
                let github = paint_about_link(
                    ui,
                    github_rect,
                    ui.id().with("vd_about_github"),
                    "GitHub",
                    AboutLinkIcon::GitHub,
                    now,
                    opacity,
                );
                let telegram = paint_about_link(
                    ui,
                    telegram_rect,
                    ui.id().with("vd_about_telegram"),
                    "Telegram",
                    AboutLinkIcon::Telegram,
                    now,
                    opacity,
                );
                github_clicked = github.clicked();
                telegram_clicked = telegram.clicked();
            });

        if github_clicked {
            ctx.open_url(egui::OpenUrl::new_tab("https://github.com/Pittbur18"));
        }
        if telegram_clicked {
            ctx.open_url(egui::OpenUrl::new_tab("https://t.me/uselessexe"));
        }
        if close_requested {
            self.set_about_open(ctx, now, false);
        }
        if self.about_visibility > 0.001 {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn activate_tab(&mut self, ctx: &egui::Context, kind: AppTab) {
        if kind == self.active_tab {
            return;
        }
        let previous = self.active_tab;
        // Текущее положение подчёркиваний становится стартом плавного
        // скольжения к геометрии новой вкладки за те же 0.18 с.
        self.main_underline_from = self.main_underline;
        self.sub_underline_from = self.sub_underline;
        self.active_tab = kind;
        self.last_active_tab = Some(kind);
        if kind.is_duplicates() {
            self.last_dup_tab = kind;
        } else if kind.is_system() {
            self.last_sys_tab = kind;
        } else {
            self.last_sort_tab = kind;
        }
        if kind == AppTab::BrokenFiles {
            self.broken_files.refresh_undo_available();
        }
        self.start_tab_transition(ctx, previous, kind);
        // Звук рассечения следует настройке sound_tab_slash и не привязан к
        // полной анимации: в BackgroundOnly лезвия нет, а звук остаётся.
        self.play_sound(SoundEvent::TabSlash);
        ctx.request_repaint();
    }

    /// Запускает 0.18-секундный Cyber-Scanner при смене главной вкладки или подвкладки.
    /// Seed смешивает счётчик переходов, ID обеих вкладок и текущее время.
    fn start_tab_transition(&mut self, ctx: &egui::Context, from: AppTab, to: AppTab) {
        self.tab_transition_counter = self.tab_transition_counter.wrapping_add(1);
        self.tab_cut_seed = fx::next_tab_cut_seed(self.tab_transition_counter, from.id(), to.id());
        self.tab_blade_started =
            (self.config.animations == AnimationMode::Full).then(|| ctx.input(|input| input.time));
        if self.tab_blade_started.is_some() {
            ctx.request_repaint();
        }
    }

    /// Второй уровень навигации внутри центральной панели. Слева — подвкладки
    /// выбранного главного режима, справа — «📊 ДИАГРАММЫ» активного раздела.
    /// Для сортировки под полосой остаётся пояснение выбранного способа.
    fn show_workspace_tabs(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let active_tab = self.active_tab;
        // Прямоугольник CentralPanel: им клипуется луч сканера вкладок.
        self.center_rect = Some(ui.max_rect());
        // Подхватываем смену вкладки, даже если она произошла не через клик
        // (тост, горячая клавиша, программный переход).
        if self.last_active_tab != Some(active_tab) {
            if let Some(previous) = self.last_active_tab {
                self.start_tab_transition(ctx, previous, active_tab);
            }
            self.last_active_tab = Some(active_tab);
        }
        // Тематический водяной знак рисуется на фоне рабочей области до
        // остальных виджетов: карточки и панели перекрывают его.
        fx::draw_tab_watermark_bg(ui, active_tab.tab_kind(), self.config.animations);
        // Фиксированный верхний отступ — единственный источник вертикальной
        // позиции полосы подвкладок во всех разделах.
        ui.add_space(CENTER_SUBTAB_TOP_SPACER);
        let switch_to = self.workspace_tabs_content(ui, active_tab);
        if let Some(tab) = switch_to {
            self.activate_tab(ctx, tab);
        }
    }

    fn workspace_tabs_content(&mut self, ui: &mut Ui, active_tab: AppTab) -> Option<AppTab> {
        let mut switch_to: Option<AppTab> = None;
        let now = ui.input(|input| input.time);
        let animate = self.config.animations == AnimationMode::Full;
        let tabs = workspace_subtabs(active_tab);
        let mut active_subtab_rect: Option<Rect> = None;
        let strip = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
            for (label, tab) in tabs {
                let response = subtab_button(ui, label, *tab == active_tab);
                if *tab == active_tab {
                    active_subtab_rect = Some(response.rect);
                }
                if response.clicked() {
                    switch_to = Some(*tab);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.charts_toggle_for_active(ui, now, animate);
            });
        });
        // Единое скользящее подчёркивание подвкладок: X и ширина плавно
        // интерполируются к активной подвкладке по тому же таймеру 0.18 с.
        if let Some(target) = active_subtab_rect {
            let from = self
                .sub_underline_from
                .unwrap_or((target.left(), target.width()));
            let slide = self.tab_slide_ease(now);
            let left = lerp(from.0, target.left(), slide);
            let width = lerp(from.1, target.width(), slide);
            self.sub_underline = Some((left, width));
            ui.painter().rect_filled(
                Rect::from_min_max(
                    pos2(left, target.bottom() - 2.0),
                    pos2(left + width, target.bottom()),
                ),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
        }
        let separator_y = (strip.response.rect.bottom() + 4.0).min(ui.max_rect().bottom());
        ui.painter().line_segment(
            [
                pos2(ui.max_rect().left(), separator_y),
                pos2(ui.max_rect().right(), separator_y),
            ],
            Stroke::new(1.0_f32, ACCENT),
        );
        ui.add_space(6.0);
        if let Some(hint) = sort_mode_hint(active_tab) {
            let frame = Frame::new()
                .fill(Color32::from_rgb(0x15, 0x15, 0x1C))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin {
                    left: 14,
                    right: 10,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                    ui.add(
                        egui::Label::new(
                            RichText::new(hint)
                                .size(14.0)
                                .color(Color32::from_rgb(0xD0, 0xD0, 0xDC)),
                        )
                        .wrap(),
                    );
                });
            ui.painter().rect_filled(
                Rect::from_min_size(
                    frame.response.rect.min,
                    vec2(3.0, frame.response.rect.height()),
                ),
                CornerRadius::ZERO,
                ACCENT,
            );
            ui.add_space(10.0);
        }
        switch_to
    }

    /// Кнопка «📊 ДИАГРАММЫ» активной подвкладки в строке второго уровня.
    fn charts_toggle_for_active(&mut self, ui: &mut Ui, now: f64, animate: bool) {
        match self.active_tab {
            AppTab::Video => {
                // Кнопка всегда кликабельна; до проверки она открывает
                // компактную карточку-заглушку вместо пустой панели.
                charts::toggle_button(ui, &mut self.video_charts, now, animate);
            }
            AppTab::Photo | AppTab::Music | AppTab::Documents => {
                let state = match self.active_tab {
                    AppTab::Photo => &mut self.photo_tab,
                    AppTab::Music => &mut self.music_tab,
                    _ => &mut self.docs_tab,
                };
                charts::toggle_button(ui, &mut state.charts, now, animate);
            }
            AppTab::System => {
                charts::toggle_button(ui, &mut self.system.charts, now, animate);
            }
            AppTab::BrokenFiles => {
                // Диаграммы для битых файлов пока не строятся, но кнопка
                // остаётся на том же месте и в той же геометрии, что и в
                // остальных подвкладках «ОЧИСТКИ СИСТЕМЫ».
                let mut unavailable = charts::ChartsState::default();
                charts::toggle_button_enabled(ui, &mut unavailable, now, animate, false);
            }
            AppTab::Space => {
                charts::toggle_button(ui, &mut self.tools.space.charts, now, animate);
            }
            AppTab::Tails => {
                charts::toggle_button(ui, &mut self.tools.tails.charts, now, animate);
            }
            AppTab::SortTargets => {
                charts::toggle_button(ui, &mut self.organizer.charts, now, animate);
            }
            AppTab::SortSmart => {
                charts::toggle_button(ui, &mut self.smart_organizer.charts, now, animate);
            }
        }
    }
    fn show_general_settings(&mut self, ctx: &egui::Context) {
        if !self.general_settings_open {
            return;
        }
        let portable = self.config.portable;
        let animations = self.config.animations;
        let busy = self.scanning
            || self.deleting
            || self.photo_tab.scanning
            || self.photo_tab.deleting
            || self.music_tab.scanning
            || self.music_tab.deleting;
        let usage = config::cache_usage();
        self.cache_usage = usage;
        let mut chosen_portable: Option<bool> = None;
        let mut chosen_animations: Option<AnimationMode> = None;
        let mut clear_cache = false;
        let mut test_sound = false;
        let mut close = false;
        let mut settings_tab = self.settings_tab;
        let mut restart_onboarding = false;
        let modal = egui::Modal::new(egui::Id::new("vd_general_settings_modal"))
            .frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(105, 30, 38)))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(22, 18)),
            )
            .backdrop_color(Color32::from_black_alpha(205));
        let response = modal.show(ctx, |ui| {
            ui.set_width(620.0);
            egui::ScrollArea::vertical()
                .id_salt("vd_general_settings_scroll")
                .auto_shrink([false, true])
                .max_height((ctx.screen_rect().height() - 120.0).max(360.0))
                .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(4.0, 38.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("⚙  ОБЩИЕ НАСТРОЙКИ")
                            .size(19.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("ХРАНЕНИЕ  //  АНИМАЦИИ  //  ЗВУК  //  КЭШ")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if onboarding_gui::settings_tab_button(
                    ui,
                    settings_tab == onboarding_gui::SettingsTab::General,
                    "⚙ НАСТРОЙКИ",
                ) {
                    settings_tab = onboarding_gui::SettingsTab::General;
                }
                ui.add_space(4.0);
                if onboarding_gui::settings_tab_button(
                    ui,
                    settings_tab == onboarding_gui::SettingsTab::Help,
                    "📖 СПРАВКА И РУКОВОДСТВО",
                ) {
                    settings_tab = onboarding_gui::SettingsTab::Help;
                }
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);

            if settings_tab == onboarding_gui::SettingsTab::Help {
                restart_onboarding = onboarding_gui::show_help(ui);
            } else {
            settings_section_heading(ui, "01", "ПОРТАТИВНЫЙ РЕЖИМ");
            ui.label(
                RichText::new("Где хранить config.json и кэш сканирования")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(5.0);
            if general_choice_card(
                ui,
                portable,
                "Рядом с .exe",
                "config.json и кэш — в папке программы; удобно для переноса на другой ПК",
                !busy,
            ) {
                chosen_portable = Some(true);
            }
            ui.add_space(5.0);
            if general_choice_card(
                ui,
                !portable,
                "В системной папке %LOCALAPPDATA%",
                "config.json и кэш — в %LOCALAPPDATA%\\video_dupes; рекомендуется по умолчанию",
                !busy,
            ) {
                chosen_portable = Some(false);
            }
            ui.add_space(5.0);
            ui.label(
                RichText::new(format!(
                    "Конфиг: {}",
                    config::config_path().display()
                ))
                .size(11.5)
                .color(Color32::from_rgb(112, 112, 128)),
            );
            if busy {
                ui.label(
                    RichText::new(
                        "Переключение режима доступно после завершения текущей операции.",
                    )
                    .size(11.5)
                    .color(ACCENT_BRIGHT),
                );
            }

            ui.add_space(14.0);
            settings_section_heading(ui, "02", "АНИМАЦИИ ИНТЕРФЕЙСА");
            ui.add_space(5.0);
            if general_choice_card(
                ui,
                animations == AnimationMode::Full,
                "Полные",
                "Переходы, эффекты и лёгкий ambient-фон ожидания",
                true,
            ) {
                chosen_animations = Some(AnimationMode::Full);
            }
            ui.add_space(4.0);
            if general_choice_card(
                ui,
                animations == AnimationMode::BackgroundOnly,
                "Только фоновые",
                "Спокойный фон ожидания; без декоративных переходов",
                true,
            ) {
                chosen_animations = Some(AnimationMode::BackgroundOnly);
            }
            ui.add_space(4.0);
            if general_choice_card(
                ui,
                animations == AnimationMode::Off,
                "Отключить",
                "Без анимаций; интерфейс обновляется по действиям и прогрессу",
                true,
            ) {
                chosen_animations = Some(AnimationMode::Off);
            }
            ui.add_space(8.0);
            Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    let mut changed = false;
                    let shake_available =
                        chosen_animations.unwrap_or(animations) == AnimationMode::Full;
                    ui.add_enabled_ui(shake_available, |ui| {
                        if tactical_checkbox(
                            ui,
                            &mut self.config.screen_shake_enabled,
                            "Дрожание экрана при переключении вкладок (микро-импульс разреза)",
                        )
                        .changed()
                        {
                            changed = true;
                        }
                    });
                    if !shake_available {
                        ui.label(
                            RichText::new(
                                "Доступно только в режиме анимаций «Полные».",
                            )
                            .size(11.0)
                            .color(MUTED),
                        );
                    }
                    if changed {
                        self.config_dirty = true;
                    }
                });

            ui.add_space(14.0);
            settings_section_heading(ui, "03", "ЗВУКОВОЕ СОПРОВОЖДЕНИЕ");
            ui.add_space(5.0);
            Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    let mut changed = false;
                    if tactical_checkbox(
                        ui,
                        &mut self.config.sound_enabled,
                        "Звуковые сигналы событий (завершение сканирования, очистка, сортировка)",
                    )
                    .changed()
                    {
                        changed = true;
                    }
                    if tactical_checkbox(
                        ui,
                        &mut self.config.sound_tab_slash,
                        "Звук рассечения при переключении вкладок",
                    )
                    .changed()
                    {
                        changed = true;
                    }
                    let mut percent = self.config.sound_volume * 100.0;
                    if tactical_slider(
                        ui,
                        "ГРОМКОСТЬ ЗВУКОВЫХ ЭФФЕКТОВ",
                        &mut percent,
                        10.0..=100.0,
                        5.0,
                        true,
                        "%",
                        "Громкость WAV-буферов, синтезированных в памяти",
                    ) {
                        self.config.sound_volume = sound::clamp_volume(percent / 100.0);
                        sound::set_volume(self.config.sound_volume);
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        // Проверочный сигнал звучит напрямую: он не зависит от
                        // sound_tab_slash, sound_enabled и AnimationMode::Off.
                        if cut_button(ui, "🔊 ПРОВЕРИТЬ ЗВУК", ACCENT, WHITE, true, true)
                            .on_hover_text("Короткий проверочный сигнал текущей громкости")
                            .clicked()
                        {
                            test_sound = true;
                        }
                        ui.label(
                            RichText::new("16-бит PCM  //  только в памяти")
                                .size(11.5)
                                .color(Color32::from_rgb(112, 112, 128)),
                        );
                    });
                    if self.config.animations == AnimationMode::Off {
                        ui.label(
                            RichText::new(
                                "При режиме анимаций «Отключить» сигналы событий беззвучны; проверочный сигнал звучит всегда.",
                            )
                            .size(11.5)
                            .color(ACCENT_BRIGHT),
                        );
                    }
                    if changed {
                        self.config_dirty = true;
                    }
                });

            ui.add_space(14.0);
            settings_section_heading(ui, "04", "УПРАВЛЕНИЕ КЭШЕМ");
            ui.add_space(5.0);
            Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("КЭШ СКАНИРОВАНИЯ НА ДИСКЕ")
                                    .size(12.0)
                                    .color(TEXT)
                                    .strong(),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Файлов: {}  //  Общий размер: {}",
                                    usage.files,
                                    format_size(usage.bytes)
                                ))
                                .size(14.0)
                                .color(if usage.bytes > 0 { TEXT } else { MUTED }),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let can_clear = usage.files > 0 && !busy;
                            if cut_button(ui, "ОЧИСТИТЬ ВЕСЬ КЭШ", ACCENT, WHITE, true, can_clear)
                                .clicked()
                            {
                                clear_cache = true;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Будут удалены оба хранилища: {} и {}",
                            config::cache_dir_for(true)
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "рядом с .exe".to_string()),
                            config::cache_dir_for(false)
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "%LOCALAPPDATA%".to_string())
                        ))
                        .size(11.5)
                        .color(Color32::from_rgb(112, 112, 128)),
                    );
                    if busy {
                        ui.label(
                            RichText::new("Очистка недоступна во время сканирования или удаления.")
                                .size(12.0)
                                .color(ACCENT_BRIGHT),
                        );
                    }
                });
            }

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Изменения сохраняются автоматически.")
                        .size(12.0)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if outline_button(ui, "ЗАКРЫТЬ").clicked() {
                        close = true;
                    }
                });
            });
                });
        });
        if response.should_close() {
            close = true;
        }
        self.settings_tab = settings_tab;
        if let Some(mode) = chosen_animations {
            if self.config.animations != mode {
                self.config.animations = mode;
                self.config_dirty = true;
                if mode != AnimationMode::Full {
                    self.scan_intro_started = None;
                    self.tab_blade_started = None;
                    self.system_cut_started = None;
                    self.freed_animation = None;
                }
            }
        }
        if test_sound {
            sound::preview(&self.config);
        }
        if let Some(wanted) = chosen_portable {
            if wanted != self.config.portable {
                self.sync_tab_configs();
                match config::switch_portable(wanted, &mut self.config) {
                    Ok(()) => {
                        self.config_dirty = false;
                        self.config_error = None;
                        self.set_status(
                            if wanted {
                                "Портативный режим включён: config.json и кэш хранятся рядом с .exe."
                            } else {
                                "Портативный режим выключен: config.json и кэш хранятся в %LOCALAPPDATA%."
                            },
                            false,
                        );
                    }
                    Err(error) => {
                        self.config_error = Some(error.clone());
                        self.set_status(error, true);
                    }
                }
            }
        }
        if clear_cache {
            match config::clear_all_caches() {
                Ok(()) => {
                    self.cache_usage = config::cache_usage();
                    self.set_status("Весь кэш сканирования очищен.", false);
                }
                Err(error) => {
                    self.cache_usage = config::cache_usage();
                    self.set_status(error, true);
                }
            }
        }
        if restart_onboarding {
            // Подсказки запускаются только вручную и не сохраняют состояние
            // автопоказа: после закрытия в конфиг ничего не записывается.
            self.onboarding.start();
            self.general_settings_open = false;
            self.set_status(
                "Интерактивные подсказки по интерфейсу запущены с шага 1/5.",
                false,
            );
        }
        if close {
            self.general_settings_open = false;
        }
    }

    /// Ошибки анализа активной вкладки и признак открытого списка.
    fn active_analysis_errors(&self) -> (usize, Vec<String>, bool) {
        match self.active_tab {
            AppTab::Video => match &self.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.video_analysis_errors_open,
                ),
                None => (0, Vec::new(), self.video_analysis_errors_open),
            },
            AppTab::Photo => match &self.photo_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.photo_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.photo_tab.analysis_errors_open),
            },
            AppTab::Music => match &self.music_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.music_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.music_tab.analysis_errors_open),
            },
            AppTab::Documents => match &self.docs_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.docs_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.docs_tab.analysis_errors_open),
            },
            _ => (0, Vec::new(), false),
        }
    }

    fn set_analysis_errors_open(&mut self, open: bool) {
        match self.active_tab {
            AppTab::Video => self.video_analysis_errors_open = open,
            AppTab::Photo => self.photo_tab.analysis_errors_open = open,
            AppTab::Music => self.music_tab.analysis_errors_open = open,
            AppTab::Documents => self.docs_tab.analysis_errors_open = open,
            _ => {}
        }
    }

    /// Убирает из списков ошибок запись об успешно отправленном в Корзину файле.
    fn remove_failed_analysis_path(&mut self, path: &Path) {
        let update = |errors: &mut Vec<String>, failed: &mut usize| {
            let before = errors.len();
            errors.retain(|raw| {
                let matches = match split_analysis_error(raw) {
                    Some((candidate, _)) => same_path(Path::new(candidate.trim()), path),
                    None => raw
                        .to_lowercase()
                        .starts_with(&path.to_string_lossy().to_lowercase()),
                };
                !matches
            });
            let removed = before.saturating_sub(errors.len());
            if removed > 0 {
                *failed = failed.saturating_sub(removed);
            }
        };
        if let Some(model) = self.result.as_mut() {
            update(&mut model.analysis_errors, &mut model.failed_analysis);
        }
        for tab in [&mut self.photo_tab, &mut self.music_tab, &mut self.docs_tab] {
            if let Some(model) = tab.result.as_mut() {
                update(&mut model.analysis_errors, &mut model.failed_analysis);
            }
        }
    }

    /// Общее модальное окно непрочитанных / битых файлов: путь, причина,
    /// «Открыть в проводнике» и «В корзину» через подтверждение и штатный removal.
    fn show_analysis_errors_modal(&mut self, ctx: &egui::Context) {
        let (failed, errors, open) = self.active_analysis_errors();
        if !open && self.analysis_trash_confirm.is_none() {
            return;
        }
        let mut close = false;
        let mut reveal_raw: Option<String> = None;
        let mut trash_raw: Option<String> = None;
        if open {
            let modal = egui::Modal::new(egui::Id::new("vd_analysis_errors_modal")).frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(105, 30, 38)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(20, 16)),
            );
            let response = modal.show(ctx, |ui| {
                ui.set_width(820.0);
                ui.horizontal(|ui| {
                    let (bar, _) = ui.allocate_exact_size(vec2(4.0, 34.0), Sense::hover());
                    ui.painter()
                        .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "⚠ НЕ УДАЛОСЬ ПРОАНАЛИЗИРОВАТЬ ФАЙЛОВ: {}",
                                failed.max(errors.len())
                            ))
                            .size(16.0)
                            .color(INSPECTOR_VALUE)
                            .strong(),
                        );
                        ui.label(
                            RichText::new(
                                "Эти файлы не попали в группы. Можно открыть их расположение или отправить в Корзину Windows.",
                            )
                            .size(12.0)
                            .color(INSPECTOR_LABEL),
                        );
                    });
                });
                ui.add_space(8.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .id_salt("vd_analysis_errors_scroll")
                    .max_height(420.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if errors.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Причины ошибок не сохранены — попробуйте повторить сканирование.",
                                )
                                .size(12.8)
                                .color(INSPECTOR_LABEL),
                            );
                        }
                        for raw in &errors {
                            let (path_text, reason) = match split_analysis_error(raw) {
                                Some((path, reason)) => (path, reason.to_string()),
                                None => (raw.as_str(), String::new()),
                            };
                            Frame::new()
                                .fill(CARD_ALT)
                                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(path_text)
                                                .size(12.8)
                                                .color(INSPECTOR_VALUE)
                                                .strong(),
                                        )
                                        .wrap(),
                                    );
                                    if !reason.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(reason).size(12.0).color(INSPECTOR_LABEL),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    ui.add_space(3.0);
                                    ui.horizontal(|ui| {
                                        if outline_button(ui, "ОТКРЫТЬ В ПРОВОДНИКЕ").clicked() {
                                            reveal_raw = Some(raw.clone());
                                        }
                                        if outline_button(ui, "В КОРЗИНУ").clicked() {
                                            trash_raw = Some(raw.clone());
                                        }
                                    });
                                });
                            ui.add_space(5.0);
                        }
                    });
                ui.add_space(6.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Удаление — только в Корзину Windows, после подтверждения.")
                            .size(11.5)
                            .color(INSPECTOR_LABEL),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if outline_button(ui, "ЗАКРЫТЬ").clicked() {
                            close = true;
                        }
                    });
                });
            });
            if response.should_close() {
                close = true;
            }
        }
        if let Some(raw) = reveal_raw {
            match resolve_analysis_error_path(&raw) {
                Some(path) => match reveal_in_explorer(&path) {
                    Ok(()) => {}
                    Err(error) => self.set_status(error, true),
                },
                None => self.set_status("Файл не найден на диске.", true),
            }
        }
        if let Some(raw) = trash_raw {
            match resolve_analysis_error_path(&raw) {
                Some(path) => {
                    close = true;
                    self.analysis_trash_confirm = Some(path);
                }
                None => self.set_status("Файл не найден на диске.", true),
            }
        }
        if close {
            self.set_analysis_errors_open(false);
        }
        if let Some(path) = self.analysis_trash_confirm.clone() {
            let mut confirmed = false;
            let mut cancelled = false;
            let modal = egui::Modal::new(egui::Id::new("vd_analysis_trash_confirm")).frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(150, 40, 50)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(20, 16)),
            );
            let response = modal.show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(
                    RichText::new("ОТПРАВИТЬ ФАЙЛ В КОРЗИНУ?")
                        .size(15.0)
                        .color(INSPECTOR_VALUE)
                        .strong(),
                );
                ui.add_space(5.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(path.display().to_string())
                            .size(12.8)
                            .color(INSPECTOR_VALUE),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Файл будет перемещён в Корзину Windows и останется доступен для восстановления.",
                    )
                    .size(12.0)
                    .color(INSPECTOR_LABEL),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if outline_button(ui, "ОТМЕНА").clicked() {
                        cancelled = true;
                    }
                    if cut_button(ui, "В КОРЗИНУ", ACCENT, WHITE, true, true).clicked() {
                        confirmed = true;
                    }
                });
            });
            if response.should_close() {
                cancelled = true;
            }
            if confirmed {
                self.analysis_trash_confirm = None;
                self.start_trash_failed_file(ctx, path);
            } else if cancelled {
                self.analysis_trash_confirm = None;
            }
        }
    }

    /// Отправляет непрочитанный файл в Корзину в фоновом потоке через штатный
    /// `removal`, с повторной проверкой актуальных метаданных.
    fn start_trash_failed_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.set_status(format!("Отправка в Корзину: {}", path.display()), false);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let metadata = std::fs::symlink_metadata(&path)
                    .map_err(|error| format!("файл недоступен: {error}"))?;
                if metadata.file_type().is_symlink() {
                    return Err("ссылки не отправляются в Корзину".to_string());
                }
                let modified = metadata
                    .modified()
                    .map_err(|error| format!("время изменения недоступно: {error}"))?;
                let info = FileInfo {
                    path: path.clone(),
                    size: metadata.len(),
                    modified,
                };
                remove_scanned_file_detailed(&info, RemovalMode::Trash, false)
                    .map(|_| ())
                    .map_err(|failure| failure.message)
            })();
            let _ = tx.send(UiMessage::AnalysisTrashFinished { path, result });
            ctx.request_repaint();
        });
    }
}

impl eframe::App for VideoDupesApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let window_is_maximized = handle_window_edge_resize(ctx);
        sync_native_window_corners(window_is_maximized);
        let tray_enabled = self.background_tray_enabled();
        // Крестик окна и Alt+F4. Без фонового агента закрытие полностью
        // завершает процесс; с включённым агентом окно уходит в трей.
        if ctx.input(|input| input.viewport().close_requested()) {
            if tray_enabled && !self.in_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.enter_tray(ctx);
            } else {
                self.exit_completely();
            }
        }
        // Трей: запуск с `--minimized`, свёртывание окна, восстановление по ЛКМ.
        if self.start_minimized {
            self.start_minimized = false;
            // Без фонового режима не создаём значок и показываем окно как обычно.
            if tray_enabled {
                self.enter_tray(ctx);
            }
        } else if tray_enabled && !self.in_tray && crate::smart_organizer::main_window_minimized() {
            self.enter_tray(ctx);
        }
        if self.in_tray {
            if crate::smart_organizer::take_tray_restore_request() {
                self.in_tray = false;
                crate::smart_organizer::leave_tray();
            }
            // Лёгкий опрос: окно скрыто, но app продолжает получать тики таймера.
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let now = ctx.input(|input| input.time);
        self.update_startup_splash(ctx, now);
        if self.reposition_frames > 0 {
            // На конфигурациях с несколькими мониторами Windows может
            // каскадировать новое окно далеко за пределы основного экрана.
            // Несколько первых кадров явно удерживаем окно в видимой области.
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2(90.0, 50.0)));
            self.reposition_frames -= 1;
            ctx.request_repaint();
        }
        self.receive_messages(ctx);
        if self.smart_organizer.scanning {
            // Пока строится Dry-Run план, гарантированно запрашиваем кадр:
            // так живой прогресс и завершение видны даже при AnimationMode::Off.
            ctx.request_repaint();
        }
        self.pump_previews(ctx);
        organizer_targets_gui::pump_previews(self, ctx);
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(ACTIVE_TAB_SCANNING_ID),
                self.active_tab_scanning(),
            );
        });
        self.show_header(ctx);
        match self.active_tab {
            AppTab::Video => {
                self.show_settings(ctx);
                if self.selected_file.is_some() {
                    self.show_inspector(ctx);
                } else {
                    video_gui::show_video_empty_inspector(self, ctx);
                }
                self.show_center(ctx);
                self.show_bottom_bar(ctx);
                self.show_review(ctx);
            }
            AppTab::Photo => media_gui::show_media_workspace(self, ctx, MediaKind::Photo),
            AppTab::Music => media_gui::show_media_workspace(self, ctx, MediaKind::Music),
            AppTab::Documents => media_gui::show_media_workspace(self, ctx, MediaKind::Documents),
            AppTab::System => system_gui::show_system_workspace(self, ctx),
            AppTab::BrokenFiles => broken_files_gui::show_broken_files_workspace(self, ctx),
            AppTab::Space => tools_gui::show_space_workspace(self, ctx),
            AppTab::Tails => tools_gui::show_tails_workspace(self, ctx),
            AppTab::SortTargets => organizer_targets_gui::show_organizer_workspace(self, ctx),
            AppTab::SortSmart => smart_organizer_gui::show_smart_workspace(self, ctx),
        }
        self.collect_folder_pick_animation(ctx);
        self.show_analysis_errors_modal(ctx);
        self.show_general_settings(ctx);
        self.show_about_modal(ctx, now);
        // Подсказки никогда не открываются автоматически при запуске:
        // оверлей показывается только после нажатия кнопки в настройках.
        if self.onboarding.is_active() {
            onboarding_gui::show_onboarding(ctx, &mut self.onboarding);
        }
        self.advance_animations(now);
        self.persist_config();
        self.paint_scan_transition(ctx, now);
        self.paint_tab_transition(ctx, now);
        self.paint_system_cut(ctx, now);
        organizer_targets_gui::paint_cut(ctx, self);
        self.paint_folder_pick_animation(ctx);
        if !self.startup_splash.is_done() {
            self.paint_startup_splash(ctx, now);
        }
        paint_window_frame(
            ctx,
            window_is_maximized,
            self.config.animations != AnimationMode::Off,
        );
        self.show_scan_toast(ctx, now);
        if self.has_active_animation(now) {
            // Активные фазы анимируются на каждом кадре (обычно 60 FPS).
            ctx.request_repaint();
        }
        if self.ambient_active() {
            // Ambient-фон ожидания обновляется 60 раз в секунду.
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        // Лёгкий секундный тик: позволяет заметить сворачивание окна и
        // перевести его в трей даже без пользовательских событий.
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Непрозрачная тёмная подложка: рабочий стол не просвечивает сквозь шапку.
        [11.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, 1.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.sync_tab_configs();
        let _ = config::save(&self.config);
    }
}

/// Общий исполнитель удаления для всех вкладок. В план попадают только
/// снимки `FileInfo` и индексы отмеченных файлов; UI-модели могут быть любыми.
fn run_delete_plan(
    plans: Vec<(Vec<FileInfo>, HashSet<usize>)>,
    mode: RemovalMode,
    progress: &Progress,
) -> DeleteReport {
    let mut stats = DeleteStats::default();
    let mut removed = HashSet::new();
    let mut messages = Vec::new();
    'groups: for (group_index, (files, selected)) in plans.iter().enumerate() {
        if selected.is_empty() {
            continue;
        }
        if selected.len() >= files.len() {
            stats.record_skipped_group();
            messages.push(format!(
                "Группа {}: нельзя удалить все копии — минимум одна должна остаться.",
                group_index + 1
            ));
            continue;
        }
        let mut survivors_valid = true;
        for (file_index, info) in files.iter().enumerate() {
            if selected.contains(&file_index) {
                continue;
            }
            if let Err(error) = validate_unchanged(info) {
                survivors_valid = false;
                stats.record_skipped_group();
                messages.push(format!(
                    "Группа {}: оставляемый файл {} — {error}; группа пропущена.",
                    group_index + 1,
                    info.path.display()
                ));
                break;
            }
        }
        if !survivors_valid {
            continue;
        }
        let mut indices: Vec<usize> = selected.iter().copied().collect();
        indices.sort_unstable();
        for file_index in indices {
            let Some(info) = files.get(file_index) else {
                continue;
            };
            match remove_scanned_file_detailed(info, mode, false) {
                Ok(outcome) => {
                    stats.record(outcome);
                    progress.add_file();
                    progress.add_bytes(info.size);
                    removed.insert(info.path.clone());
                }
                Err(failure) => {
                    stats.record_failure();
                    progress.add_file();
                    messages.push(format!("{}: {}", info.path.display(), failure.message));
                    if failure.kind == RemovalFailureKind::RecycleBinBlocked {
                        messages.push(
                            "Удаление остановлено: корзина не принимает файлы. Проверьте остальные сообщения и свободное место."
                                .into(),
                        );
                        break 'groups;
                    }
                }
            }
        }
    }
    DeleteReport {
        removed,
        stats,
        messages,
    }
}

fn normalize_config(config: &mut AppConfig) {
    normalize_folders(&mut config.folders);
    if !config.min_size_mb.is_finite() || config.min_size_mb < 0.0 {
        config.min_size_mb = 1.0;
    }
    config.similarity_threshold = config.similarity_threshold.clamp(1, 32);
    if !config.duration_tolerance.is_finite() {
        config.duration_tolerance = 1.5;
    }
    config.duration_tolerance = config.duration_tolerance.clamp(0.2, 5.0);
    config
        .extensions
        .retain(|extension| crate::cli::is_supported_video_extension(extension));
    media_gui::normalize_media_config(&mut config.photo, MediaKind::Photo);
    media_gui::normalize_media_config(&mut config.music, MediaKind::Music);
    media_gui::normalize_media_config(&mut config.documents, MediaKind::Documents);
    config.smart_organizer.min_files_threshold = config.smart_organizer.min_files_threshold.max(1);
    config.smart_organizer.cooldown_minutes = config.smart_organizer.cooldown_minutes.min(100_000);
    config.tools.space_threshold_mb = if config.tools.space_threshold_mb.is_finite() {
        config.tools.space_threshold_mb.clamp(0.0, 1_000_000.0)
    } else {
        100.0
    };
}

fn normalize_folders(folders: &mut Vec<PathBuf>) {
    let mut normalized: Vec<PathBuf> = Vec::new();
    for folder in folders.drain(..) {
        let absolute = std::path::absolute(&folder).unwrap_or(folder);
        if !normalized
            .iter()
            .any(|existing| same_path(existing, &absolute))
        {
            normalized.push(absolute);
        }
    }
    normalized.sort_by_key(|path| path_key(path));
    let mut kept: Vec<PathBuf> = Vec::new();
    for folder in normalized {
        let key = path_key(&folder);
        let covered = kept.iter().any(|parent| {
            let parent_key = path_key(parent);
            key == parent_key
                || key
                    .strip_prefix(&parent_key)
                    .is_some_and(|tail| tail.starts_with('\\'))
        });
        if !covered {
            kept.push(folder);
        }
    }
    *folders = kept;
}

fn path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = absolute.to_string_lossy().replace('/', "\\").to_lowercase();
    while key.len() > 2 && key.ends_with('\\') {
        key.pop();
    }
    key
}

fn same_path(left: &Path, right: &Path) -> bool {
    path_key(left) == path_key(right)
}

fn path_inside_folder(path: &Path, folder: &Path) -> bool {
    let file_key = path_key(path);
    let folder_key = path_key(folder);
    file_key == folder_key
        || file_key
            .strip_prefix(&folder_key)
            .is_some_and(|tail| tail.starts_with('\\'))
}

fn drive_label(path: &Path) -> String {
    path.display().to_string()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Бейдж физической жёсткой ссылки. Читает только sidecar-кэш, заполненный
/// фоновым сканированием, поэтому не выполняет файловый I/O при отрисовке.
pub(super) fn hardlink_badge(ui: &mut Ui, path: &Path) {
    if cached_hard_link_flag(path) {
        ui.label(
            RichText::new("[ЖЁСТКАЯ ССЫЛКА]")
                .size(12.0)
                .color(ACCENT_BRIGHT),
        )
        .on_hover_text(
            "Несколько имён указывают на одни данные. Место освободится только после удаления всех ссылок.",
        );
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.1} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.1} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn format_bitrate(bits_per_second: u64) -> String {
    if bits_per_second >= 1_000_000 {
        format!("{:.2} Мбит/с", bits_per_second as f64 / 1_000_000.0)
    } else if bits_per_second >= 1_000 {
        format!("{:.0} кбит/с", bits_per_second as f64 / 1_000.0)
    } else if bits_per_second > 0 {
        format!("{bits_per_second} бит/с")
    } else {
        "—".to_string()
    }
}

fn format_timestamp(time: std::time::SystemTime) -> String {
    let local: chrono::DateTime<chrono::Local> = time.into();
    local.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Наличие сохранённого снимка для вкладок ФОТО/МУЗЫКА.
fn tab_cache_present(config: &TabConfig) -> bool {
    if config.mode != SearchMode::Exact || config.folders.len() != 1 {
        return false;
    }
    let mut extensions = config.extensions.clone();
    extensions.sort();
    extensions.dedup();
    session::state_path_for_with_hidden(
        &config.folders[0],
        min_size_bytes(config.min_size_kb / 1024.0),
        &extensions,
        &config.exclusions,
        config.mode.as_cache_key(),
        config.include_hidden,
    )
    .is_some_and(|path| path.exists())
}

fn send_scan_notification(body: String, toast: bool) {
    std::thread::spawn(move || {
        if toast {
            let _ = notify_rust::Notification::new()
                .appname("VOID_CLEANER")
                .summary("VOID_CLEANER — сканирование завершено")
                .body(&body)
                .timeout(notify_rust::Timeout::Milliseconds(10_000))
                .show();
        }
    });
}

fn open_in_player(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if (result as isize) > 32 {
            Ok(())
        } else {
            Err(format!("не удалось открыть файл (код {})", result as isize))
        }
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("не удалось открыть файл: {error}"))
    }
}

fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("не удалось открыть проводник: {error}"))
    }
    #[cfg(not(windows))]
    {
        open_in_player(path.parent().unwrap_or(path))
    }
}

/// Стилизованное чёрно-красное контекстное меню файла.
/// Возвращает `true`, если пользователь попросил переключить отметку.
fn file_context_menu(ui: &mut Ui, path: &Path, marked: bool, can_toggle: bool) -> bool {
    ui.style_mut().spacing.button_padding = vec2(10.0, 6.0);
    ui.style_mut().spacing.item_spacing = vec2(8.0, 3.0);
    ui.set_min_width(304.0);
    let mut toggle = false;
    let item = |text: &str| RichText::new(text).size(14.0).color(TEXT);
    if ui.add(egui::Button::new(item("▶ Открыть файл"))).clicked() {
        if let Err(error) = open_in_player(path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    if ui
        .add(egui::Button::new(item(
            "📂 Показать в папке (подсветить файл)",
        )))
        .clicked()
    {
        if let Err(error) = reveal_in_explorer(path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    ui.separator();
    if ui
        .add(egui::Button::new(item("📋 Копировать полный путь")))
        .clicked()
    {
        ui.ctx().copy_text(path.display().to_string());
        ui.close_menu();
    }
    if ui
        .add(egui::Button::new(item("📝 Копировать имя файла")))
        .clicked()
    {
        ui.ctx().copy_text(file_name(path));
        ui.close_menu();
    }
    ui.separator();
    let toggle_label = RichText::new("✓ Отметить / Снять отметку")
        .size(14.0)
        .color(if can_toggle { ACCENT_BRIGHT } else { MUTED });
    let toggle_button = ui
        .add_enabled(can_toggle, egui::Button::new(toggle_label))
        .on_hover_text(if can_toggle {
            if marked {
                "Снять отметку"
            } else {
                "Отметить файл"
            }
        } else {
            "Последнюю оставшуюся копию удалить нельзя"
        });
    if toggle_button.clicked() {
        toggle = true;
        ui.close_menu();
    }
    toggle
}

fn draw_hrule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, CARD_BORDER);
}

/// Запрошена ли отмена задачи флагом из состояния вкладки.
fn cancel_flag_set(flag: &Option<Arc<AtomicBool>>) -> bool {
    flag.as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn step_badge(ui: &mut Ui, number: usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(23.0, 23.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(32, 17, 22));
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, Color32::from_rgb(105, 28, 36)),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        number.to_string(),
        FontId::proportional(13.5),
        Color32::from_rgb(236, 92, 104),
    );
}

fn settings_section_heading(ui: &mut Ui, index: &str, title: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(index)
                .size(12.0)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        ui.label(RichText::new(title).size(13.5).color(TEXT).strong());
    });
}

fn general_choice_card(
    ui: &mut Ui,
    selected: bool,
    title: &str,
    note: &str,
    enabled: bool,
) -> bool {
    let width = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 50.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if selected {
        Color32::from_rgb(27, 14, 18)
    } else if hovered {
        Color32::from_rgb(23, 22, 29)
    } else {
        Color32::from_rgb(16, 16, 21)
    };
    let border = if selected {
        Color32::from_rgb(184, 42, 52)
    } else if hovered {
        Color32::from_rgb(128, 54, 64)
    } else {
        Color32::from_rgb(41, 41, 51)
    };
    let radius = CornerRadius::same(4);
    let painter = ui.painter();
    let accent = if enabled {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(96, 39, 46)
    };
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let radio_center = pos2(rect.left() + 18.0, rect.center().y);
    painter.circle_stroke(
        radio_center,
        6.0,
        Stroke::new(
            1.2_f32,
            if selected {
                accent
            } else {
                Color32::from_rgb(92, 92, 106)
            },
        ),
    );
    if selected {
        painter.circle_filled(radio_center, 3.2, accent);
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 7.0),
            pos2(rect.left() + 3.0, rect.bottom() - 7.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), accent);
    }
    painter.text(
        pos2(rect.left() + 36.0, rect.top() + 16.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        if !enabled {
            MUTED
        } else if selected {
            WHITE
        } else {
            TEXT
        },
    );
    painter.text(
        pos2(rect.left() + 36.0, rect.top() + 34.0),
        Align2::LEFT_CENTER,
        note,
        FontId::proportional(12.0),
        if !enabled {
            Color32::from_rgb(104, 104, 116)
        } else if selected {
            Color32::from_rgb(193, 164, 170)
        } else {
            MUTED
        },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    enabled && response.clicked()
}

fn blend_color(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * amount).round() as u8;
    Color32::from_rgb(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
    )
}

/// Линейная интерполяция скаляра для скользящих подчёркиваний вкладок.
fn lerp(from: f32, to: f32, amount: f32) -> f32 {
    from + (to - from) * amount.clamp(0.0, 1.0)
}

/// Иконка-маркер секции в заголовке карточки конфигурации.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardIcon {
    Sources,
    Exclusions,
    Filters,
}

/// Декоративный вертикальный блик: цвет сверху с альфой → прозрачный низ.
/// Используется как «стеклянный» градиент на карточках, плитках и кнопках.
fn top_sheen_shape(rect: Rect, inset_x: f32, color: Color32, stop: f32) -> Shape {
    let top = rect.top() + 1.0;
    let left = rect.left() + inset_x;
    let right = (rect.right() - inset_x).max(left + 1.0);
    let bottom = top + ((rect.height() - 2.0) * stop).max(2.0);
    let mut mesh = egui::epaint::Mesh::default();
    mesh.colored_vertex(pos2(left, top), color);
    mesh.colored_vertex(pos2(right, top), color);
    mesh.colored_vertex(pos2(left, bottom), fx::fade(color, 0.0));
    mesh.colored_vertex(pos2(right, bottom), fx::fade(color, 0.0));
    mesh.add_triangle(0, 2, 1);
    mesh.add_triangle(1, 2, 3);
    Shape::mesh(mesh)
}

/// Векторные мини-иконки секций: накопитель, перечёркнутый щит, ползунки.
fn paint_card_icon(painter: &egui::Painter, rect: Rect, icon: Option<CardIcon>) {
    let center = rect.center();
    let steel = Color32::from_rgb(190, 198, 214);
    let slate = Color32::from_rgb(128, 132, 150);
    match icon {
        Some(CardIcon::Sources) => {
            let body = Rect::from_min_max(
                pos2(rect.left() + 0.5, rect.top() + 2.2),
                pos2(rect.right() - 0.5, rect.top() + 9.6),
            );
            painter.rect_filled(body, CornerRadius::same(2), fx::fade(steel, 0.14));
            painter.rect_stroke(
                body,
                CornerRadius::same(2),
                Stroke::new(1.0_f32, steel),
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(
                pos2(rect.right() - 3.4, rect.top() + 6.0),
                1.0,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(rect.left() + 2.0, rect.bottom() - 1.4),
                    pos2(rect.right() - 2.0, rect.bottom() - 1.4),
                ],
                Stroke::new(1.3_f32, steel),
            );
        }
        Some(CardIcon::Exclusions) => {
            paint_shield_icon(painter, rect, Color32::from_rgb(190, 98, 108));
        }
        Some(CardIcon::Filters) => {
            for (index, knob) in [0.30_f32, 0.68, 0.44].into_iter().enumerate() {
                let y = rect.top() + 2.6 + index as f32 * 4.3;
                painter.line_segment(
                    [pos2(rect.left() + 0.5, y), pos2(rect.right() - 0.5, y)],
                    Stroke::new(1.0_f32, fx::fade(slate, 0.85)),
                );
                painter.circle_filled(pos2(rect.left() + rect.width() * knob, y), 1.7, steel);
            }
        }
        None => {
            painter.add(Shape::convex_polygon(
                vec![
                    center + vec2(0.0, -3.4),
                    center + vec2(3.0, 0.0),
                    center + vec2(0.0, 3.4),
                    center + vec2(-3.0, 0.0),
                ],
                fx::blood(0.85),
                Stroke::NONE,
            ));
        }
    }
}

/// Общая геометрия скроллбаров: плавающие, без сдвига ширины контента.
fn configure_scroll_style(style: &mut egui::Style) {
    let scroll = &mut style.spacing.scroll;
    scroll.floating = true;
    scroll.bar_width = 5.0;
    scroll.bar_inner_margin = 2.0;
    scroll.bar_outer_margin = 3.0;
    scroll.handle_min_length = 30.0;
    scroll.dormant_handle_opacity = 0.55;
    scroll.active_handle_opacity = 0.85;
    scroll.interact_handle_opacity = 1.0;
}

/// Узкий тёмный скроллбар: тёмный сланец и приглушённый багровый hover,
/// без белых вспышек при перетаскивании.
fn style_thin_scroll(ui: &mut Ui) {
    let style = ui.style_mut();
    configure_scroll_style(style);
    let slate = Color32::from_rgb(42, 44, 56);
    let hovered = Color32::from_rgb(74, 28, 36);
    let active = Color32::from_rgb(126, 32, 42);
    style.visuals.widgets.inactive.bg_fill = slate;
    style.visuals.widgets.inactive.weak_bg_fill = slate;
    style.visuals.widgets.hovered.bg_fill = hovered;
    style.visuals.widgets.hovered.weak_bg_fill = hovered;
    style.visuals.widgets.active.bg_fill = active;
    style.visuals.widgets.active.weak_bg_fill = active;
    style.visuals.extreme_bg_color = Color32::from_rgb(15, 15, 19);
}

/// Возвращает контенту scroll-области штатные цвета виджетов: ползунок
/// скроллбара использует внешний Ui, а поля ввода внутри — уже этот.
fn restore_content_visuals(ui: &mut Ui) {
    let style = ui.style_mut();
    style.visuals.extreme_bg_color = Color32::from_rgb(8, 8, 10);
    style.visuals.widgets.inactive.bg_fill = CARD_ALT;
    style.visuals.widgets.inactive.weak_bg_fill = CARD_ALT;
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 24, 29);
    style.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(50, 24, 28);
    style.visuals.widgets.active.bg_fill = ACCENT;
    style.visuals.widgets.active.weak_bg_fill = ACCENT;
}

/// Каркас левой панели: закреплённая шапка, прокручиваемое тело с тонким
/// скроллбаром и жёстко закреплённый снизу футер (кнопка сканирования).
fn settings_shell(
    ui: &mut Ui,
    _title: &str,
    subtitle: &str,
    scroll_id: &str,
    add_body: impl FnOnce(&mut Ui),
    add_footer: impl FnOnce(&mut Ui),
) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        ui.add_space(7.0);
        // Справа всегда зарезервировано ровно 26 px под красную шестерёнку,
        // поэтому подпись никогда не залезает под неё и не переносится.
        let text_w = (ui.available_width() - 30.0).max(80.0);
        let subtitle = subtitle.replace("  //  ", " // ");
        ui.allocate_ui_with_layout(vec2(text_w, 34.0), Layout::top_down(Align::LEFT), |ui| {
            ui.set_width(text_w);
            ui.set_max_width(text_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            ui.add(
                egui::Label::new(
                    RichText::new("КОНФИГУРАЦИЯ")
                        .size(14.5)
                        .color(WHITE)
                        .strong(),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(RichText::new(subtitle).size(9.5).color(MUTED))
                    .wrap_mode(egui::TextWrapMode::Truncate)
                    .truncate(),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (ornament, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
            ui.painter().text(
                ornament.center(),
                Align2::CENTER_CENTER,
                "⚙",
                FontId::proportional(15.0),
                fx::blood(0.90),
            );
        });
    });
    ui.add_space(8.0);
    let (rule, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    let rule_painter = ui.painter();
    rule_painter.rect_filled(rule, CornerRadius::ZERO, Color32::from_rgb(33, 33, 41));
    let accent_rule = Rect::from_min_size(rule.min, vec2(rule.width() * 0.42, 1.0));
    rule_painter.rect_filled(accent_rule, CornerRadius::ZERO, fx::blood(0.9));
    ui.add_space(8.0);

    // Раскладка снизу вверх: сначала футер у нижней кромки, затем скролл
    // на всю оставшуюся высоту. Кнопка не может перекрыть или обрезать поля.
    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::LEFT), |ui| {
        add_footer(ui);
        ui.add_space(8.0);
        let scroll_size = ui.available_size();
        ui.allocate_ui_with_layout(scroll_size, Layout::top_down(Align::LEFT), |ui| {
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt(scroll_id)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .auto_shrink([false, false])
                .max_height(ui.available_height())
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(0.0, 10.0);
                    add_body(ui);
                    ui.add_space(2.0);
                });
        });
    });
}

/// Вспомогательная кнопка «Добавить папку» / «Исключить папку»: компактная,
/// с векторным плюсом и стальным (или бордовым) hover-акцентом.
fn soft_add_button(ui: &mut Ui, label: &str, burgundy: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(4);
    let (fill, border, text_color, icon_color) = if burgundy {
        if hovered {
            (
                Color32::from_rgb(42, 18, 25),
                Color32::from_rgb(164, 64, 76),
                Color32::from_rgb(250, 222, 226),
                Color32::from_rgb(232, 112, 124),
            )
        } else {
            (
                Color32::from_rgb(19, 17, 22),
                Color32::from_rgb(54, 38, 46),
                Color32::from_rgb(186, 150, 158),
                Color32::from_rgb(168, 100, 112),
            )
        }
    } else if hovered {
        (
            Color32::from_rgb(27, 33, 43),
            Color32::from_rgb(108, 132, 160),
            WHITE,
            Color32::from_rgb(196, 216, 238),
        )
    } else {
        (
            Color32::from_rgb(19, 21, 27),
            Color32::from_rgb(50, 58, 72),
            Color32::from_rgb(184, 196, 212),
            Color32::from_rgb(156, 176, 200),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::proportional(12.0), text_color);
    let total = galley.size().x + 14.0;
    let start_x = rect.center().x - total * 0.5;
    let center_y = rect.center().y;
    let plus = pos2(start_x + 4.0, center_y);
    painter.line_segment(
        [plus + vec2(-4.0, 0.0), plus + vec2(4.0, 0.0)],
        Stroke::new(1.4_f32, icon_color),
    );
    painter.line_segment(
        [plus + vec2(0.0, -4.0), plus + vec2(0.0, 4.0)],
        Stroke::new(1.4_f32, icon_color),
    );
    painter.galley(
        pos2(start_x + 14.0, center_y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Компактный чип-пресет: скруглённый переключатель с hover-подсветкой.
fn preset_chip(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font.clone(),
        if active { WHITE } else { TEXT },
    );
    let width = galley.size().x + 21.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, 23.0), Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(3);
    let painter = ui.painter();
    let (fill, border, text_color, marker) = if active {
        (
            Color32::from_rgb(58, 18, 24),
            ACCENT_BRIGHT,
            WHITE,
            ACCENT_BRIGHT,
        )
    } else if hovered {
        (
            Color32::from_rgb(37, 24, 30),
            Color32::from_rgb(168, 66, 78),
            WHITE,
            ACCENT,
        )
    } else {
        (
            Color32::from_rgb(21, 21, 27),
            Color32::from_rgb(47, 47, 59),
            Color32::from_rgb(164, 164, 178),
            Color32::from_rgb(72, 72, 86),
        )
    };
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    // Маленькие «скобки» по краям — фирменный тактический акцент.
    for x in [rect.left() + 4.5, rect.right() - 4.5] {
        painter.line_segment(
            [pos2(x, rect.top() + 6.5), pos2(x, rect.bottom() - 6.5)],
            Stroke::new(1.0_f32, marker),
        );
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Чипы-пресеты минимального размера. Возвращает true, если значение изменилось.
fn min_size_chips(ui: &mut Ui, value: &mut f64, presets: &[(&str, f64)]) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
        for &(label, preset) in presets {
            let active = (*value - preset).abs() < 0.01;
            if preset_chip(ui, label, active).clicked() {
                *value = preset;
                changed = true;
            }
        }
    });
    changed
}

/// Чипы-пресеты расширений. Возвращает текст для поля ввода при выборе.
fn extension_chips(
    ui: &mut Ui,
    config_extensions: &[String],
    presets: &[(&str, &'static str, &'static [&'static str])],
) -> Option<&'static str> {
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
        for &(label, text, list) in presets {
            let active = if list.is_empty() {
                config_extensions.is_empty()
            } else {
                config_extensions.len() == list.len()
                    && config_extensions
                        .iter()
                        .all(|ext| list.contains(&ext.as_str()))
            };
            if preset_chip(ui, label, active).clicked() {
                chosen = Some(text);
            }
        }
    });
    chosen
}

/// Строка «подпись слева — поле ввода справа» для фильтров.
fn filter_field_label(ui: &mut Ui, label: &str, add_field: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .size(11.5)
                .color(Color32::from_rgb(142, 142, 158))
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_field(ui);
        });
    });
}

fn config_card<R>(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    config_card_icon(ui, None, title, add_contents)
}

/// Делит заголовок секции на название и счётчик в скобках.
fn section_title_parts(title: &str) -> (&str, Option<&str>) {
    for (open, close) in [('(', ')'), ('[', ']')] {
        if title.ends_with(close) {
            if let Some(index) = title.rfind(open) {
                if index > 0 {
                    return (title[..index].trim_end(), Some(&title[index..]));
                }
            }
        }
    }
    (title, None)
}

/// Самостоятельная плашка заголовка секции для собственных панелей разделов
/// (например, системного монитора): те же цвета и геометрия, что у карточек.
pub(super) fn section_plate(ui: &mut Ui, title: &str) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    let (label, counter) = section_title_parts(title);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(24, 24, 31));
    painter.rect_filled(
        Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
        CornerRadius::ZERO,
        ACCENT_BRIGHT,
    );
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom() - 0.5),
            pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
    );
    let font = FontId::proportional(14.5);
    let galley = painter.layout_no_wrap(label.to_owned(), font.clone(), INSPECTOR_VALUE);
    let x = rect.left() + 12.0;
    let y = rect.center().y - galley.size().y / 2.0;
    let text_width = galley.size().x;
    painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
    if let Some(counter) = counter {
        let counter_galley = painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
        painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
    }
    rect
}

/// Контрастная структурная плашка заголовка секции: фон `#18181F`,
/// левая полоса `#E50914` 3 px, нижняя граница `#262630`, без полной рамки.
/// Тело секции лежит под плашкой в общей подложке.
fn config_accordion_icon(
    ui: &mut Ui,
    icon: Option<CardIcon>,
    title: &str,
    state_id: &str,
    default_collapsed: bool,
    add_contents: impl FnOnce(&mut Ui),
) {
    let id = egui::Id::new(("vd_config_accordion", state_id));
    let mut collapsed = ui
        .ctx()
        .data_mut(|data| data.get_temp::<bool>(id))
        .unwrap_or(default_collapsed);
    Frame::new().inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let (head, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
        let hovered = response.hovered();
        if response.clicked() {
            collapsed = !collapsed;
            ui.ctx().data_mut(|data| data.insert_temp(id, collapsed));
            ui.ctx().request_repaint();
        }
        let (title_text, counter) = section_title_parts(title);
        {
            let painter = ui.painter();
            painter.rect_filled(
                head,
                CornerRadius::ZERO,
                if hovered {
                    Color32::from_rgb(33, 31, 40)
                } else {
                    Color32::from_rgb(24, 24, 31)
                },
            );
            painter.rect_filled(
                Rect::from_min_size(head.min, vec2(3.0, head.height())),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(head.left(), head.bottom() - 0.5),
                    pos2(head.right(), head.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
            );
            painter.text(
                pos2(head.left() + 9.0, head.center().y),
                Align2::LEFT_CENTER,
                if collapsed { "▸" } else { "▾" },
                FontId::proportional(15.0),
                if hovered { WHITE } else { INSPECTOR_VALUE },
            );
            let icon_rect = Rect::from_min_size(
                pos2(head.left() + 25.0, head.center().y - 7.0),
                vec2(14.0, 14.0),
            );
            paint_card_icon(painter, icon_rect, icon);
            let font = FontId::proportional(14.5);
            let galley =
                painter.layout_no_wrap(title_text.to_owned(), font.clone(), INSPECTOR_VALUE);
            let x = head.left() + 45.0;
            let y = head.center().y - galley.size().y / 2.0;
            let text_width = galley.size().x;
            painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
            if let Some(counter) = counter {
                let counter_galley =
                    painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
                painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
            }
        }
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if !collapsed {
            Frame::new()
                .fill(Color32::from_rgb(16, 16, 20))
                .inner_margin(Margin {
                    left: 13,
                    right: 13,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(8.0, 5.0);
                    add_contents(ui);
                });
        }
    });
}

fn config_card_icon<R>(
    ui: &mut Ui,
    icon: Option<CardIcon>,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let frame = Frame::new().inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
        let (title_text, counter) = section_title_parts(title);
        {
            let painter = ui.painter();
            painter.rect_filled(head, CornerRadius::ZERO, Color32::from_rgb(24, 24, 31));
            painter.rect_filled(
                Rect::from_min_size(head.min, vec2(3.0, head.height())),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(head.left(), head.bottom() - 0.5),
                    pos2(head.right(), head.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
            );
            let icon_rect = Rect::from_min_size(
                pos2(head.left() + 12.0, head.center().y - 7.0),
                vec2(14.0, 14.0),
            );
            paint_card_icon(painter, icon_rect, icon);
            let font = FontId::proportional(14.5);
            let galley =
                painter.layout_no_wrap(title_text.to_owned(), font.clone(), INSPECTOR_VALUE);
            let x = head.left() + 34.0;
            let y = head.center().y - galley.size().y / 2.0;
            let text_width = galley.size().x;
            painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
            if let Some(counter) = counter {
                let counter_galley =
                    painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
                painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
            }
        }
        let body = Frame::new()
            .fill(Color32::from_rgb(16, 16, 20))
            .inner_margin(Margin {
                left: 13,
                right: 13,
                top: 8,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing = vec2(8.0, 5.0);
                add_contents(ui)
            });
        body.inner
    });
    frame.inner
}

/// Свободное и полное место тома (кэшируется на 20 секунд, чтобы не
/// опрашивать Windows API каждый кадр).
#[derive(Clone, Copy, Debug)]
struct DriveSpace {
    total: u64,
    free: u64,
}

fn drive_space_cached(path: &Path) -> Option<DriveSpace> {
    thread_local! {
        static CACHE: RefCell<HashMap<PathBuf, (Instant, Option<DriveSpace>)>> =
            RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        if let Some((at, value)) = cache.borrow().get(path) {
            if at.elapsed() < Duration::from_secs(20) {
                return *value;
            }
        }
        let value = query_drive_space(path);
        cache
            .borrow_mut()
            .insert(path.to_path_buf(), (Instant::now(), value));
        value
    })
}

fn query_drive_space(path: &Path) -> Option<DriveSpace> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut available = 0_u64;
        let mut total = 0_u64;
        let mut free = 0_u64;
        // SAFETY: `wide` is NUL-terminated and the three out-pointers are valid
        // for the duration of the call.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                &mut total,
                &mut free,
            )
        };
        if ok != 0 && total > 0 {
            Some(DriveSpace { total, free })
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn format_capacity(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.1} ТБ", value / TIB)
    } else if value >= GIB {
        format!("{:.0} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.0} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.0} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn selected_volume_space(folders: &[PathBuf]) -> (u64, u64) {
    let mut roots: Vec<PathBuf> = Vec::new();
    for folder in folders {
        if let Some(root) = folder.ancestors().last() {
            let key = root.to_string_lossy().to_ascii_lowercase();
            if !roots
                .iter()
                .any(|known| known.to_string_lossy().to_ascii_lowercase() == key)
            {
                roots.push(root.to_path_buf());
            }
        }
    }
    let mut total = 0_u64;
    let mut free = 0_u64;
    for root in roots {
        if let Some(space) = drive_space_cached(&root) {
            total += space.total;
            free += space.free;
        }
    }
    (total, free)
}

/// Корень существующего диска для начальной папки системного диалога.
fn drive_root_for_dialog(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let root = std::path::absolute(path)
        .ok()?
        .ancestors()
        .last()?
        .to_path_buf();
    root.is_dir().then_some(root)
}

/// Приоритет корня: последний клик по диску → выбранные диски → прочие пути.
fn folder_dialog_root(
    selected_drives: &[PathBuf],
    last_active_drive: Option<&Path>,
    existing_paths: &[PathBuf],
) -> Option<PathBuf> {
    last_active_drive
        .and_then(drive_root_for_dialog)
        .or_else(|| {
            selected_drives
                .iter()
                .find_map(|path| drive_root_for_dialog(path))
        })
        .or_else(|| {
            existing_paths
                .iter()
                .find_map(|path| drive_root_for_dialog(path))
        })
}

/// Единая точка выбора папки для всех вкладок: диалог стартует с корня
/// активного/выбранного диска, а не с «Документов».
pub fn pick_folder_for_drive(
    title: &str,
    selected_drives: &[PathBuf],
    last_active_drive: Option<&Path>,
    existing_paths: &[PathBuf],
) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(root) = folder_dialog_root(selected_drives, last_active_drive, existing_paths) {
        dialog = dialog.set_directory(root);
    }
    dialog.pick_folder()
}

/// Сообщает приложению о выборе папки — оверлей подхватит событие в конце
/// текущего кадра и покажет анимацию в центре рабочей области.
pub(super) fn announce_folder_picked(ctx: &egui::Context, folder: &Path) {
    // Отсчёт стартует именно здесь: функция вызывается уже после того, как
    // pick_folder() вернул Some(path), никогда до открытия модального диалога.
    let started = Instant::now();
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::new(FOLDER_PICK_EVENT_ID),
            Some((folder.to_path_buf(), started)),
        );
    });
}

/// Источники для фонового скана: если есть хотя бы одна выбранная вручную
/// папка, сканируются ТОЛЬКО они — выбранные диски не добавляются.
pub(super) fn effective_scan_roots(folders: &[PathBuf]) -> Vec<PathBuf> {
    let custom: Vec<PathBuf> = folders
        .iter()
        .filter(|folder| !config::is_drive_root(folder))
        .cloned()
        .collect();
    if custom.is_empty() {
        folders.to_vec()
    } else {
        custom
    }
}

/// Сетка накопителей 2×N: полноценные плитки с иконкой, заполненностью и
/// сегментированной шкалой. Клик включает/выключает диск в источниках.
fn drive_chip_grid(
    ui: &mut Ui,
    salt: &str,
    drives: &[PathBuf],
    folders: &mut Vec<PathBuf>,
    last_clicked_drive: &mut Option<PathBuf>,
) -> bool {
    let mut changed = false;
    let gap = 8.0;
    let width = ((ui.available_width() - gap) / 2.0).floor().max(96.0);
    egui::Grid::new((salt, "drive_grid"))
        .num_columns(2)
        .spacing(vec2(gap, gap))
        .show(ui, |ui| {
            for (index, drive) in drives.iter().enumerate() {
                let selected = folders.iter().any(|folder| same_path(folder, drive));
                let response = drive_tile(ui, egui::Id::new((salt, index)), drive, selected, width);
                if response.clicked() {
                    *last_clicked_drive = Some(drive.clone());
                    // Клик по диску всегда снимает все добавленные вручную
                    // папки: режимы «диски» и «папка» взаимоисключающи.
                    folders.retain(|folder| config::is_drive_root(folder));
                    if selected {
                        folders.retain(|folder| !same_path(folder, drive));
                    } else if !folders.iter().any(|folder| same_path(folder, drive)) {
                        folders.push(drive.clone());
                    }
                    changed = true;
                }
                if index % 2 == 1 {
                    ui.end_row();
                }
            }
            if drives.len() % 2 == 1 {
                ui.end_row();
            }
        });
    changed
}

/// Полный блок выбора источников, повторяющий карточку «ИСТОЧНИКИ» из
/// вкладки «Видео»: сетка дисков 2×N с кликом по всей плитке, строки
/// добавленных вручную папок и кнопка «ДОБАВИТЬ ПАПКУ».
/// Возвращает `true`, если состав источников был изменён.
pub(super) fn source_picker_block(
    ui: &mut Ui,
    salt: &str,
    drives: &[PathBuf],
    folders: &mut Vec<PathBuf>,
    dialog_title: &str,
    enabled: bool,
    last_clicked_drive: &mut Option<PathBuf>,
) -> bool {
    let mut changed = false;
    ui.add_enabled_ui(enabled, |ui| {
        changed |= drive_chip_grid(ui, salt, drives, folders, last_clicked_drive);
        if soft_add_button(ui, "ДОБАВИТЬ ПАПКУ", false).clicked() {
            if let Some(folder) = pick_folder_for_drive(
                dialog_title,
                folders.as_slice(),
                last_clicked_drive.as_deref(),
                folders.as_slice(),
            ) {
                // Выбранная папка становится единственным источником: все
                // плитки дисков и прежние источники снимаются, чтобы скан шёл
                // строго по этой папке, а её чип гарантированно был виден.
                folders.clear();
                folders.push(folder.clone());
                changed = true;
                announce_folder_picked(ui.ctx(), &folder);
            }
        }
        // Чипы выбранных вручную папок — сразу под кнопкой добавления.
        let extras: Vec<PathBuf> = folders
            .iter()
            .filter(|folder| !config::is_drive_root(folder))
            .cloned()
            .collect();
        let mut remove_folder: Option<PathBuf> = None;
        for (index, folder) in extras.iter().enumerate() {
            if folder_row(
                ui,
                (salt, "source_folder", index),
                folder,
                "Убрать папку из источников",
            ) {
                remove_folder = Some(folder.clone());
            }
        }
        if let Some(folder) = remove_folder {
            folders.retain(|item| !same_path(item, &folder));
            changed = true;
        }
    });
    if changed {
        normalize_folders(folders);
    }
    changed
}

/// Свободно / всего в гигабайтах: «9.0 / 238 ГБ».
fn format_free_of_total(space: DriveSpace) -> String {
    let gib = 1024.0_f64 * 1024.0 * 1024.0;
    let free = space.free as f64 / gib;
    let total = space.total as f64 / gib;
    let fmt = |value: f64| {
        if value >= 100.0 {
            format!("{value:.0}")
        } else {
            format!("{value:.1}")
        }
    };
    format!("{} / {} ГБ", fmt(free), fmt(total))
}

/// Векторная иконка накопителя: SSD — чип с дорожками, HDD — пластина с
/// коромыслом; внизу лоток и красный светодиод активности.
fn paint_drive_icon(painter: &egui::Painter, rect: Rect, color: Color32, ssd: bool) {
    let body = Rect::from_min_max(
        pos2(rect.left() + 0.5, rect.top() + 1.0),
        pos2(rect.right() - 0.5, rect.top() + rect.height() * 0.70),
    );
    painter.rect_filled(body, CornerRadius::same(2), fx::fade(color, 0.13));
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.1_f32, color),
        egui::StrokeKind::Inside,
    );
    let center = body.center();
    if ssd {
        let chip = Rect::from_center_size(center + vec2(-1.5, 0.0), vec2(6.5, 5.0));
        painter.rect_stroke(
            chip,
            CornerRadius::same(1),
            Stroke::new(1.0_f32, fx::fade(color, 0.9)),
            egui::StrokeKind::Inside,
        );
        for dy in [-1.4_f32, 1.4] {
            painter.line_segment(
                [
                    pos2(chip.right() + 0.8, center.y + dy),
                    pos2(chip.right() + 3.0, center.y + dy),
                ],
                Stroke::new(0.9_f32, fx::fade(color, 0.8)),
            );
        }
    } else {
        let platter = center + vec2(-1.0, 0.0);
        painter.circle_stroke(
            platter,
            (body.height() * 0.28).max(2.5),
            Stroke::new(1.0_f32, fx::fade(color, 0.9)),
        );
        painter.circle_filled(platter, 1.0, color);
        painter.line_segment(
            [
                platter,
                platter + vec2(body.width() * 0.26, -body.height() * 0.18),
            ],
            Stroke::new(1.0_f32, color),
        );
    }
    let tray_y = rect.bottom() - 1.6;
    painter.line_segment(
        [
            pos2(rect.left() + 1.5, tray_y),
            pos2(rect.right() - 1.5, tray_y),
        ],
        Stroke::new(1.2_f32, fx::fade(color, 0.8)),
    );
    painter.circle_filled(pos2(rect.right() - 4.0, tray_y - 3.2), 1.1, ACCENT_BRIGHT);
}

/// Сегментированная шкала заполненности: 22 прямоугольных сегмента с
/// зазорами; заполненные окрашены в `color` с лёгким затуханием к правому краю.
fn paint_segmented_bar(
    painter: &egui::Painter,
    track: Rect,
    used: f32,
    color: Color32,
    segments: usize,
) {
    let gap = 2.0;
    let seg_w = (track.width() - gap * (segments as f32 - 1.0)) / segments as f32;
    if seg_w <= 0.0 || track.height() <= 0.5 {
        return;
    }
    let filled = (used.clamp(0.0, 1.0) * segments as f32).round() as usize;
    let filled = if used > 0.005 { filled.max(1) } else { 0 };
    for index in 0..segments {
        let left = track.left() + index as f32 * (seg_w + gap);
        let segment =
            Rect::from_min_max(pos2(left, track.top()), pos2(left + seg_w, track.bottom()));
        let fill = if index < filled {
            let dim = 1.0 - 0.20 * (index as f32 / segments as f32);
            Color32::from_rgb(
                (color.r() as f32 * dim).round() as u8,
                (color.g() as f32 * dim).round() as u8,
                (color.b() as f32 * dim).round() as u8,
            )
        } else {
            Color32::from_rgb(37, 37, 47)
        };
        painter.rect_filled(segment, CornerRadius::same(1), fill);
    }
}

/// Плитка диска: иконка, крупная буква, процент заполнения, свободное место
/// и сегментированная шкала. Выбранный диск помечен красной полосой слева.
fn drive_tile(
    ui: &mut Ui,
    id: egui::Id,
    path: &Path,
    selected: bool,
    width: f32,
) -> egui::Response {
    const HEIGHT: f32 = 84.0;
    let (_, rect) = ui.allocate_space(vec2(width, HEIGHT));
    let response = ui.interact(rect, id, Sense::click());
    let hovered = response.hovered();
    let label = drive_label(path);
    let space = drive_space_cached(path);
    let used = space.map_or(0.0, |space| {
        if space.total > 0 {
            (1.0 - space.free as f64 / space.total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    });
    let load_color = if space.is_none() {
        Color32::from_rgb(124, 128, 142)
    } else if used > 0.90 {
        Color32::from_rgb(232, 40, 48)
    } else if used > 0.80 {
        Color32::from_rgb(232, 164, 70)
    } else if selected {
        Color32::from_rgb(206, 212, 224)
    } else {
        Color32::from_rgb(126, 134, 150)
    };
    let radius = CornerRadius::same(5);
    let painter = ui.painter().clone();
    let (base, sheen) = if selected {
        (Color32::from_rgb(24, 14, 18), Color32::from_rgb(58, 19, 25))
    } else if hovered {
        (Color32::from_rgb(20, 20, 26), Color32::from_rgb(36, 34, 44))
    } else {
        (Color32::from_rgb(17, 17, 22), Color32::from_rgb(29, 29, 37))
    };
    painter.rect_filled(rect, radius, base);
    painter.add(top_sheen_shape(rect, 4.0, sheen, 0.70));
    let border = if selected {
        fx::fade(ACCENT_BRIGHT, 0.86)
    } else if hovered {
        Color32::from_rgb(132, 62, 72)
    } else {
        Color32::from_rgb(40, 40, 51)
    };
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        // Яркая красная полоса-индикатор слева (3 px).
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 6.0),
            pos2(rect.left() + 4.0, rect.bottom() - 6.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
    }
    let icon_rect = Rect::from_min_size(
        pos2(rect.left() + 11.0, rect.top() + 11.0),
        vec2(19.0, 19.0),
    );
    let icon_color = if selected {
        Color32::from_rgb(255, 214, 218)
    } else if hovered {
        WHITE
    } else {
        Color32::from_rgb(172, 180, 196)
    };
    paint_drive_icon(&painter, icon_rect, icon_color, label.starts_with('C'));
    painter.text(
        pos2(icon_rect.right() + 6.0, rect.top() + 8.0),
        Align2::LEFT_TOP,
        &label,
        FontId::proportional(17.0),
        if selected { WHITE } else { TEXT },
    );
    let percent_text = match space {
        Some(space) if space.total > 0 => format!("{:.0}%", used * 100.0),
        _ => "—".to_string(),
    };
    painter.text(
        pos2(rect.right() - 10.0, rect.top() + 8.0),
        Align2::RIGHT_TOP,
        &percent_text,
        FontId::proportional(15.0),
        load_color,
    );
    if selected {
        let galley = painter.layout_no_wrap(
            "АКТИВЕН".to_owned(),
            FontId::proportional(9.6),
            ACCENT_BRIGHT,
        );
        let pos = pos2(rect.right() - 10.0 - galley.size().x, rect.top() + 27.0);
        painter.circle_filled(
            pos2(pos.x - 5.0, pos.y + galley.size().y * 0.5),
            1.7,
            ACCENT_BRIGHT,
        );
        painter.galley(pos, galley, ACCENT_BRIGHT);
    } else if hovered {
        painter.text(
            pos2(rect.right() - 10.0, rect.top() + 27.0),
            Align2::RIGHT_TOP,
            "ВЫБРАТЬ",
            FontId::proportional(9.6),
            Color32::from_rgb(178, 122, 130),
        );
    }
    let free_text = match space {
        Some(space) => format_free_of_total(space),
        None => "нет данных".to_string(),
    };
    painter.text(
        pos2(rect.left() + 12.0, rect.top() + 41.0),
        Align2::LEFT_TOP,
        &free_text,
        FontId::proportional(11.5),
        if selected {
            Color32::from_rgb(255, 198, 204)
        } else {
            Color32::from_rgb(162, 166, 180)
        },
    );
    // Сегментированная шкала заполненности: серая → янтарная (>80%) → красная (>90%).
    let track = Rect::from_min_max(
        pos2(rect.left() + 11.0, rect.bottom() - 16.0),
        pos2(rect.right() - 11.0, rect.bottom() - 10.0),
    );
    paint_segmented_bar(&painter, track, used, load_color, 22);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let action = if selected {
        "Исключить диск из источников"
    } else {
        "Добавить диск в источники"
    };
    let tooltip = match space {
        Some(space) => format!(
            "{label} — свободно {} из {} (занято {:.0}%). {action}",
            format_capacity(space.free),
            format_capacity(space.total),
            used * 100.0,
        ),
        None => action.to_string(),
    };
    response.on_hover_text(tooltip)
}
/// Векторная иконка папки (контур с язычком).
fn paint_folder_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let body = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 3.0),
        pos2(rect.right(), rect.bottom() - 1.0),
    );
    let tab = Rect::from_min_max(
        pos2(rect.left() + 1.0, rect.top() + 0.8),
        pos2(rect.left() + rect.width() * 0.50, rect.top() + 4.4),
    );
    painter.rect_filled(tab, CornerRadius::same(1), fx::fade(color, 0.40));
    painter.rect_filled(body, CornerRadius::same(2), fx::fade(color, 0.16));
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, color),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            pos2(body.left() + 2.5, body.top() + 3.2),
            pos2(body.right() - 2.5, body.top() + 3.2),
        ],
        Stroke::new(1.0_f32, fx::fade(color, 0.55)),
    );
}

/// Векторная иконка перечёркнутого щита для исключений.
fn paint_shield_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let (left, right) = (rect.left(), rect.right());
    let (top, bottom) = (rect.top(), rect.bottom());
    let mid = (left + right) * 0.5;
    let shoulder = top + rect.height() * 0.52;
    let shield = vec![
        pos2(mid, top),
        pos2(right, top + 2.2),
        pos2(right, shoulder),
        pos2(mid, bottom),
        pos2(left, shoulder),
        pos2(left, top + 2.2),
    ];
    painter.add(Shape::closed_line(shield, Stroke::new(1.1_f32, color)));
    // Диагональное перечёркивание с тёмным подрезом, чтобы линия читалась.
    let from = pos2(left - 1.0, top + 1.4);
    let to = pos2(right + 1.0, bottom - 0.6);
    painter.line_segment(
        [from, to],
        Stroke::new(2.8_f32, Color32::from_rgb(20, 19, 24)),
    );
    painter.line_segment([from, to], Stroke::new(1.25_f32, color));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathRowTone {
    Folder,
    Exclusion,
}

/// Строка пути в левой панели. Папки-источники — холодный стальной акцент,
/// исключения — приглушённый тёмно-бордовый с hover-подсветкой.
fn path_row_tone(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    path: &Path,
    remove_tooltip: &str,
    tone: PathRowTone,
) -> bool {
    ui.push_id(id_salt, |ui| {
        let path_text = path.display().to_string();
        let (rect, row_response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
        let hovered = ui.rect_contains_pointer(rect);
        let painter = ui.painter().clone();
        let radius = CornerRadius::same(4);
        let (fill, accent, text_color, icon_color, border) = match (tone, hovered) {
            (PathRowTone::Folder, true) => (
                Color32::from_rgb(27, 33, 43),
                Color32::from_rgb(158, 182, 208),
                Color32::from_rgb(229, 236, 246),
                Color32::from_rgb(176, 200, 226),
                Color32::from_rgb(66, 82, 102),
            ),
            (PathRowTone::Folder, false) => (
                Color32::from_rgb(20, 22, 28),
                Color32::from_rgb(112, 132, 154),
                Color32::from_rgb(196, 206, 220),
                Color32::from_rgb(156, 176, 200),
                Color32::from_rgb(42, 47, 58),
            ),
            (PathRowTone::Exclusion, true) => (
                Color32::from_rgb(38, 16, 22),
                Color32::from_rgb(196, 76, 88),
                Color32::from_rgb(246, 216, 220),
                Color32::from_rgb(208, 118, 128),
                Color32::from_rgb(98, 38, 48),
            ),
            (PathRowTone::Exclusion, false) => (
                Color32::from_rgb(20, 19, 24),
                Color32::from_rgb(108, 62, 70),
                Color32::from_rgb(152, 148, 160),
                Color32::from_rgb(152, 88, 98),
                Color32::from_rgb(43, 40, 48),
            ),
        };
        painter.rect_filled(rect, radius, fill);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let accent_bar = Rect::from_min_max(
            pos2(rect.left() + 1.5, rect.top() + 5.0),
            pos2(rect.left() + 3.5, rect.bottom() - 5.0),
        );
        painter.rect_filled(accent_bar, CornerRadius::same(1), accent);
        let icon_rect = Rect::from_min_size(
            pos2(rect.left() + 10.0, rect.center().y - 7.0),
            vec2(14.0, 14.0),
        );
        match tone {
            PathRowTone::Folder => paint_folder_icon(&painter, icon_rect, icon_color),
            PathRowTone::Exclusion => paint_shield_icon(&painter, icon_rect, icon_color),
        }
        let close_width = 24.0;
        let text_left = icon_rect.right() + 6.0;
        let text_right = (rect.right() - close_width - 5.0).max(text_left + 12.0);
        let text_painter = painter.with_clip_rect(
            Rect::from_min_max(
                pos2(text_left, rect.top() + 1.0),
                pos2(text_right, rect.bottom() - 1.0),
            )
            .intersect(ui.clip_rect()),
        );
        text_painter.text(
            pos2(text_left, rect.center().y),
            Align2::LEFT_CENTER,
            &path_text,
            FontId::proportional(12.0),
            text_color,
        );
        // Кнопка [×]: собственный hover-фон и векторный крестик.
        let close_rect = Rect::from_min_max(
            pos2(rect.right() - close_width - 2.0, rect.top() + 4.0),
            pos2(rect.right() - 3.0, rect.bottom() - 4.0),
        );
        let close_response = ui.interact(close_rect, ui.id().with("path_close"), Sense::click());
        let close_hovered = close_response.hovered();
        if close_hovered {
            let close_fill = match tone {
                PathRowTone::Folder => Color32::from_rgb(72, 42, 48),
                PathRowTone::Exclusion => Color32::from_rgb(92, 26, 36),
            };
            painter.rect_filled(close_rect, CornerRadius::same(3), close_fill);
        }
        let center = close_rect.center();
        let arm = 3.2;
        let cross_color = if close_hovered {
            WHITE
        } else {
            match tone {
                PathRowTone::Folder => Color32::from_rgb(150, 156, 172),
                PathRowTone::Exclusion => Color32::from_rgb(144, 104, 112),
            }
        };
        painter.line_segment(
            [center + vec2(-arm, -arm), center + vec2(arm, arm)],
            Stroke::new(1.3_f32, cross_color),
        );
        painter.line_segment(
            [center + vec2(arm, -arm), center + vec2(-arm, arm)],
            Stroke::new(1.3_f32, cross_color),
        );
        if close_hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let clicked = close_response.clicked();
        if hovered && !close_hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let _ = close_response.on_hover_text(remove_tooltip);
        let _ = row_response.on_hover_text(path_text);
        clicked
    })
    .inner
}

/// Строка добавленной вручную папки-источника.
fn folder_row(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    path: &Path,
    remove_tooltip: &str,
) -> bool {
    path_row_tone(ui, id_salt, path, remove_tooltip, PathRowTone::Folder)
}

/// Строка исключения: перечёркнутый щит и тёмно-бордовый hover.
fn path_row(ui: &mut Ui, id_salt: impl std::hash::Hash, path: &Path, remove_tooltip: &str) -> bool {
    path_row_tone(ui, id_salt, path, remove_tooltip, PathRowTone::Exclusion)
}
/// Острый квадратный чекбокс вместо стандартной галочки `egui`.
fn tactical_checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(vec2(ui.available_width(), 25.0), sense);
    let hovered = enabled && (response.hovered() || response.has_focus());
    let space = enabled && ui.input(|input| input.key_pressed(egui::Key::Space));
    if enabled && (response.clicked() || (response.has_focus() && space)) {
        *checked = !*checked;
        response.mark_changed();
    }
    {
        let painter = ui.painter();
        if hovered {
            painter.rect_filled(
                rect,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(255, 255, 255, 7),
            );
        }
        let box_rect =
            Rect::from_center_size(pos2(rect.left() + 11.0, rect.center().y), vec2(15.0, 15.0));
        let radius = CornerRadius::same(3);
        let fill = if !enabled {
            if *checked {
                Color32::from_rgb(82, 22, 28)
            } else {
                Color32::from_rgb(16, 16, 20)
            }
        } else if *checked {
            ACCENT
        } else if hovered {
            Color32::from_rgb(44, 20, 26)
        } else {
            Color32::from_rgb(13, 13, 17)
        };
        let stroke = if !enabled {
            Color32::from_rgb(58, 58, 68)
        } else if *checked {
            ACCENT_BRIGHT
        } else if hovered {
            ACCENT
        } else {
            Color32::from_rgb(72, 72, 86)
        };
        painter.rect_filled(box_rect, radius, fill);
        painter.rect_stroke(
            box_rect,
            radius,
            Stroke::new(1.0_f32, stroke),
            egui::StrokeKind::Inside,
        );
        if *checked {
            let center_y = box_rect.center().y;
            let left = box_rect.left();
            painter.line_segment(
                [pos2(left + 3.2, center_y), pos2(left + 6.2, center_y + 3.2)],
                Stroke::new(1.9_f32, WHITE),
            );
            painter.line_segment(
                [
                    pos2(left + 6.2, center_y + 3.2),
                    pos2(left + 11.6, center_y - 3.4),
                ],
                Stroke::new(1.9_f32, WHITE),
            );
        }
        painter.text(
            pos2(box_rect.right() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.0),
            if !enabled {
                Color32::from_rgb(104, 104, 118)
            } else if *checked || hovered {
                WHITE
            } else {
                Color32::from_rgb(156, 156, 170)
            },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Кастомный острый слайдер: ромбовидный бегунок с красной подсветкой,
/// шкалой делений и числовым значением. Возвращает true при изменении.
#[allow(clippy::too_many_arguments)]
fn tactical_slider(
    ui: &mut Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    integer: bool,
    unit: &str,
    tooltip: &str,
) -> bool {
    let min = *range.start();
    let max = *range.end();
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let id = ui.make_persistent_id(("tactical_slider", label));
    let mut response = ui.interact(rect, id, Sense::click_and_drag());
    let mut changed = false;
    let track_left = rect.left() + 7.0;
    let track_right = rect.right() - 7.0;
    let track_y = rect.top() + 29.0;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let t =
                ((pointer.x - track_left) / (track_right - track_left).max(1.0)).clamp(0.0, 1.0);
            let raw = min + t * (max - min);
            let snapped = if integer {
                raw.round()
            } else {
                (raw / step.max(1e-4)).round() * step
            };
            let snapped = snapped.clamp(min, max);
            if (snapped - *value).abs() > 1e-4 {
                *value = snapped;
                changed = true;
            }
        }
    }
    if response.has_focus() {
        let delta = ui.input(|input| {
            if input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp) {
                step
            } else if input.key_pressed(egui::Key::ArrowLeft)
                || input.key_pressed(egui::Key::ArrowDown)
            {
                -step
            } else {
                0.0
            }
        });
        if delta != 0.0 {
            let next = (*value + delta).clamp(min, max);
            if (next - *value).abs() > 1e-5 {
                *value = next;
                changed = true;
            }
        }
    }
    let hovered = response.hovered() || response.dragged() || response.has_focus();
    let fraction = if (max - min).abs() > f32::EPSILON {
        ((*value - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let handle_x = track_left + (track_right - track_left) * fraction;
    {
        let painter = ui.painter();
        painter.text(
            pos2(rect.left() + 1.0, rect.top() + 8.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            if hovered { TEXT } else { MUTED },
        );
        let readout = if integer {
            format!("{:.0} {unit}", *value)
        } else {
            format!("{:.1} {unit}", *value)
        };
        painter.text(
            pos2(rect.right() - 1.0, rect.top() + 8.0),
            Align2::RIGHT_CENTER,
            readout,
            FontId::proportional(12.8),
            if hovered { WHITE } else { TEXT },
        );
        let base = Rect::from_min_max(
            pos2(track_left, track_y - 1.0),
            pos2(track_right, track_y + 1.0),
        );
        painter.rect_filled(base, CornerRadius::ZERO, Color32::from_rgb(38, 38, 47));
        painter.rect_filled(
            Rect::from_min_max(base.min, pos2(handle_x.max(track_left), base.max.y)),
            CornerRadius::ZERO,
            Color32::from_rgb(142, 24, 32),
        );
        let tail_start = (handle_x - 18.0).max(track_left);
        if handle_x > tail_start {
            painter.line_segment(
                [pos2(tail_start, track_y), pos2(handle_x, track_y)],
                Stroke::new(2.0_f32, ACCENT_BRIGHT),
            );
        }
        for index in 0..=8 {
            let x = track_left + (track_right - track_left) * index as f32 / 8.0;
            let major = index % 2 == 0;
            painter.line_segment(
                [
                    pos2(x, track_y + 4.0),
                    pos2(x, track_y + if major { 8.0 } else { 6.0 }),
                ],
                Stroke::new(
                    1.0_f32,
                    if major {
                        Color32::from_rgb(72, 72, 86)
                    } else {
                        Color32::from_rgb(44, 44, 54)
                    },
                ),
            );
        }
        if hovered {
            painter.circle_filled(pos2(handle_x, track_y), 15.0, fx::blood(0.10));
            painter.circle_filled(pos2(handle_x, track_y), 9.5, fx::blood(0.16));
        }
        let radius = 6.5;
        painter.add(Shape::convex_polygon(
            vec![
                pos2(handle_x, track_y - radius),
                pos2(handle_x + radius * 0.74, track_y),
                pos2(handle_x, track_y + radius),
                pos2(handle_x - radius * 0.74, track_y),
            ],
            if hovered {
                ACCENT_BRIGHT
            } else {
                Color32::from_rgb(204, 32, 44)
            },
            Stroke::new(
                1.2_f32,
                if hovered {
                    WHITE
                } else {
                    Color32::from_rgb(255, 150, 156)
                },
            ),
        ));
        painter.circle_filled(
            pos2(handle_x, track_y),
            1.2,
            Color32::from_rgb(255, 225, 228),
        );
    }
    if changed {
        response.mark_changed();
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let response = response.on_hover_text(tooltip);
    response.changed()
}

/// Карточка алгоритма поиска. Активная получает градиентную заливку,
/// красную полосу-индикатор, светящуюся рамку и метку «АКТИВЕН».
fn mode_choice(
    ui: &mut Ui,
    current: &mut SearchMode,
    mode: SearchMode,
    title: &str,
    description: &str,
) {
    let selected = *current == mode;
    let painter = ui.painter().clone();
    let bg_idx = painter.add(Shape::Noop);
    let sheen_idx = painter.add(Shape::Noop);
    let frame = Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin {
            left: 14,
            right: 9,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(5.0, 2.0);
            ui.horizontal(|ui| {
                let (mark, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                let center = mark.center();
                if selected {
                    ui.painter().add(Shape::convex_polygon(
                        vec![
                            pos2(center.x, center.y - 5.5),
                            pos2(center.x + 5.5, center.y),
                            pos2(center.x, center.y + 5.5),
                            pos2(center.x - 5.5, center.y),
                        ],
                        ACCENT_BRIGHT,
                        Stroke::NONE,
                    ));
                    ui.painter().add(Shape::convex_polygon(
                        vec![
                            pos2(center.x, center.y - 2.2),
                            pos2(center.x + 2.2, center.y),
                            pos2(center.x, center.y + 2.2),
                            pos2(center.x - 2.2, center.y),
                        ],
                        Color32::from_rgb(30, 10, 14),
                        Stroke::NONE,
                    ));
                } else {
                    ui.painter().circle_stroke(
                        center,
                        4.2,
                        Stroke::new(1.0_f32, Color32::from_rgb(84, 84, 98)),
                    );
                }
                ui.label(
                    RichText::new(title)
                        .size(12.8)
                        .color(if selected { WHITE } else { TEXT })
                        .strong(),
                );
                if selected {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("АКТИВЕН")
                                .size(9.6)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                    });
                }
            });
            ui.label(RichText::new(description).size(11.5).color(if selected {
                Color32::from_rgb(198, 168, 174)
            } else {
                MUTED
            }));
        });
    let rect = frame.response.rect;
    let response = frame.response.interact(Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(5);
    let base = if selected {
        Color32::from_rgb(27, 14, 18)
    } else if hovered {
        Color32::from_rgb(23, 22, 29)
    } else {
        Color32::from_rgb(16, 16, 21)
    };
    let sheen = if selected {
        Color32::from_rgb(74, 22, 29)
    } else if hovered {
        Color32::from_rgb(34, 30, 41)
    } else {
        Color32::from_rgb(29, 29, 37)
    };
    painter.set(bg_idx, Shape::rect_filled(rect, radius, base));
    painter.set(sheen_idx, top_sheen_shape(rect, 4.0, sheen, 0.72));
    let border = if selected {
        fx::fade(ACCENT_BRIGHT, 0.92)
    } else if hovered {
        Color32::from_rgb(150, 62, 72)
    } else {
        Color32::from_rgb(41, 41, 51)
    };
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 5.0),
            pos2(rect.left() + 4.0, rect.bottom() - 5.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        painter.line_segment(
            [
                pos2(rect.left() + 12.0, rect.top() + 1.5),
                pos2(rect.right() - 12.0, rect.top() + 1.5),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 180, 188, 48)),
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked() {
        *current = mode;
    }
}
#[derive(Clone, Copy)]
enum AboutLinkIcon {
    GitHub,
    Telegram,
}

/// Кнопка-ссылка в модалке «О ПРОЕКТЕ»: тёмная поверхность, алый контур,
/// бегущий блик раз в 3.2 с и кастомная векторная иконка слева от подписи.
fn paint_about_link(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    label: &str,
    icon: AboutLinkIcon,
    now: f64,
    opacity: f32,
) -> egui::Response {
    let response = ui.interact(rect, id, Sense::click());
    let hovered = response.hovered();
    let s = (rect.height() / 38.0).max(0.01);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let radius = CornerRadius::same(5);
    let fill = if hovered {
        Color32::from_rgb(46, 18, 25)
    } else {
        Color32::from_rgb(17, 17, 22)
    };
    painter.rect_filled(rect, radius, fx::fade(fill, opacity));

    let phase = (now as f32 / ABOUT_SHIMMER_SECONDS).rem_euclid(1.0);
    let sweep = rect.left() - 46.0 * s + (rect.width() + 92.0 * s) * phase;
    // Строгий внутренний клип: блик не выходит за рамку кнопки.
    let glint_painter = painter.with_clip_rect(rect.shrink(1.0 * s));
    let sheen_top = rect.top() + 3.0 * s;
    let sheen_bottom = rect.bottom() - 3.0 * s;
    let slant = 16.0 * s;
    let band_half = 3.0 * s;
    // Мягкий диагональный блик: 9 узких полос с затуханием к краям.
    // Наклон делает смазку непринуждённой, а не «суровой вертикальной
    // полосой»; пиковая непрозрачность — не выше 34.
    for band in 0..9 {
        let offset = (band as f32 - 4.0) * band_half * 2.0;
        let strength = 1.0 - (band as f32 - 4.0).abs() / 5.0;
        let alpha = (strength.max(0.0) * 34.0 * opacity).round() as u8;
        if alpha == 0 {
            continue;
        }
        let x = sweep + offset;
        glint_painter.add(Shape::convex_polygon(
            vec![
                pos2(x - band_half - slant * 0.5, sheen_top),
                pos2(x + band_half - slant * 0.5, sheen_top),
                pos2(x + band_half + slant * 0.5, sheen_bottom),
                pos2(x - band_half + slant * 0.5, sheen_bottom),
            ],
            Color32::from_rgba_unmultiplied(250, 44, 62, alpha),
            Stroke::NONE,
        ));
    }

    let border = if hovered {
        Color32::from_rgb(250, 44, 62)
    } else {
        Color32::from_rgb(104, 24, 34)
    };
    let border_width = if hovered { 1.4 } else { 1.0 } * s;
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(border_width, fx::fade(border, opacity)),
        egui::StrokeKind::Inside,
    );
    let glint_half = 22.0 * s;
    let glint_left = (sweep - glint_half).max(rect.left() + 4.0 * s);
    let glint_right = (sweep + glint_half).min(rect.right() - 4.0 * s);
    if glint_right > glint_left {
        let glint_stroke = Stroke::new(
            1.4_f32 * s,
            Color32::from_rgba_unmultiplied(250, 44, 62, (165.0 * opacity).round() as u8),
        );
        painter.line_segment(
            [
                pos2(glint_left, rect.top() + 0.7 * s),
                pos2(glint_right, rect.top() + 0.7 * s),
            ],
            glint_stroke,
        );
        painter.line_segment(
            [
                pos2(glint_left, rect.bottom() - 0.7 * s),
                pos2(glint_right, rect.bottom() - 0.7 * s),
            ],
            glint_stroke,
        );
    }

    let text_color = fx::fade(
        if hovered {
            Color32::from_rgb(255, 246, 246)
        } else {
            Color32::from_rgb(226, 222, 228)
        },
        opacity,
    );
    let galley =
        painter.layout_no_wrap(label.to_owned(), FontId::proportional(13.0 * s), text_color);
    let icon_size = 18.0 * s;
    let gap = 8.0 * s;
    let total = icon_size + gap + galley.size().x;
    let start = rect.center().x - total / 2.0;
    let icon_rect = Rect::from_min_size(
        pos2(start, rect.center().y - icon_size / 2.0),
        vec2(icon_size, icon_size),
    );
    paint_about_icon(painter, icon_rect, icon, text_color);
    painter.galley(
        pos2(
            start + icon_size + gap,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
    response
}

fn paint_about_icon(painter: &egui::Painter, rect: Rect, icon: AboutLinkIcon, color: Color32) {
    let c = rect.center();
    let u = rect.width() / 18.0;
    match icon {
        AboutLinkIcon::GitHub => {
            // Узнаваемый силуэт Octocat: круговая голова, кошачьи уши, плечи и хвост.
            for sign in [-1.0_f32, 1.0] {
                painter.add(Shape::convex_polygon(
                    vec![
                        c + vec2(sign * 6.2 * u, -3.2 * u),
                        c + vec2(sign * 6.8 * u, -9.0 * u),
                        c + vec2(sign * 1.8 * u, -6.3 * u),
                    ],
                    color,
                    Stroke::NONE,
                ));
            }
            painter.circle_filled(c + vec2(0.0, -2.0 * u), 6.2 * u, color);
            painter.add(Shape::convex_polygon(
                vec![
                    c + vec2(-5.6 * u, 8.8 * u),
                    c + vec2(-4.0 * u, 3.0 * u),
                    c + vec2(4.0 * u, 3.0 * u),
                    c + vec2(5.6 * u, 8.8 * u),
                ],
                color,
                Stroke::NONE,
            ));
            painter.add(Shape::line(
                vec![
                    c + vec2(4.4 * u, 7.0 * u),
                    c + vec2(8.2 * u, 7.8 * u),
                    c + vec2(8.4 * u, 4.4 * u),
                    c + vec2(6.2 * u, 3.3 * u),
                ],
                Stroke::new(1.7 * u, color),
            ));
        }
        AboutLinkIcon::Telegram => {
            // Двухтоновый бумажный самолётик: верхнее крыло, нижняя складка и хвост.
            let tip = c + vec2(8.7 * u, -7.7 * u);
            let left = c + vec2(-8.7 * u, 0.6 * u);
            let crease = c + vec2(-1.8 * u, 3.1 * u);
            let lower = c + vec2(-0.6 * u, 8.6 * u);
            painter.add(Shape::convex_polygon(
                vec![left, tip, crease],
                color,
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![crease, tip, lower],
                fx::fade(color, 0.64),
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![left, crease, c + vec2(-2.4 * u, 6.4 * u)],
                fx::fade(color, 0.82),
                Stroke::NONE,
            ));
        }
    }
}

fn outline_button(ui: &mut Ui, label: &str) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), TEXT);
    let width = (galley.size().x + 22.0).max(44.0);
    outline_button_tone(ui, label, Some(width), false)
}

fn outline_button_full(ui: &mut Ui, label: &str) -> egui::Response {
    outline_button_tone(ui, label, None, false)
}

/// Плоская кнопка с тонкой рамкой, срезом угла и красным откликом.
fn outline_button_tone(
    ui: &mut Ui,
    label: &str,
    width: Option<f32>,
    accent: bool,
) -> egui::Response {
    let full_width = width.is_none();
    let width = width.unwrap_or(ui.available_width());
    let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let hovered = response.hovered();
    let (fill, stroke, color) = if accent {
        (Color32::from_rgb(126, 18, 27), ACCENT_BRIGHT, WHITE)
    } else if hovered {
        (Color32::from_rgb(48, 21, 26), ACCENT_BRIGHT, WHITE)
    } else {
        (Color32::from_rgb(21, 21, 26), BORDER, TEXT)
    };
    let cut = 4.0;
    let points = vec![
        pos2(rect.left(), rect.top()),
        pos2(rect.right() - cut, rect.top()),
        pos2(rect.right(), rect.top() + cut),
        pos2(rect.right(), rect.bottom()),
        pos2(rect.left(), rect.bottom()),
    ];
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), color);
    let text_pos = if full_width {
        rect.center() - galley.size() / 2.0
    } else {
        pos2(rect.left() + 9.0, rect.center().y - galley.size().y / 2.0)
    };
    {
        let painter = ui.painter();
        painter.add(Shape::convex_polygon(
            points,
            fill,
            Stroke::new(1.0_f32, stroke),
        ));
        painter.line_segment(
            [
                pos2(rect.left() + 5.0, rect.top() + 8.0),
                pos2(rect.left() + 5.0, rect.bottom() - 8.0),
            ],
            Stroke::new(
                1.5_f32,
                if accent || hovered {
                    ACCENT_BRIGHT
                } else {
                    Color32::from_rgb(69, 69, 82)
                },
            ),
        );
        painter.galley(text_pos, galley, color);
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn cut_button(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    cut_button_sized(ui, label, None, fill, text_color, accent, enabled)
}

fn cut_button_full(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    let width = ui.available_width();
    cut_button_sized(ui, label, Some(width), fill, text_color, accent, enabled)
}

fn cut_button_sized(
    ui: &mut Ui,
    label: &str,
    width: Option<f32>,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    let font = FontId::proportional(14.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let size = vec2(width.unwrap_or(galley.size().x + 34.0), 40.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && response.hovered();
    let fill = if enabled {
        if hovered {
            if accent {
                ACCENT_BRIGHT
            } else {
                Color32::from_rgb(48, 24, 28)
            }
        } else {
            fill
        }
    } else {
        CARD_ALT
    };
    let stroke = if enabled {
        Stroke::new(1.0_f32, if hovered { WHITE } else { ACCENT_BRIGHT })
    } else {
        Stroke::new(1.0_f32, BORDER)
    };
    let text = if enabled { text_color } else { MUTED };
    let left = rect.left();
    let top = rect.top();
    let right = rect.right();
    let bottom = rect.bottom();
    let points = vec![
        pos2(left + 8.0, top),
        pos2(right, top),
        pos2(right, bottom - 8.0),
        pos2(right - 8.0, bottom),
        pos2(left, bottom),
        pos2(left, top + 8.0),
    ];
    let painter = ui.painter();
    painter.add(Shape::convex_polygon(points, fill, stroke));
    if enabled {
        // Декоративные косые насечки у левого края кнопки.
        for index in 0..3 {
            let x = left + 14.0 + index as f32 * 4.0;
            painter.line_segment(
                [pos2(x, top + 27.0), pos2(x + 3.0, top + 23.0)],
                Stroke::new(1.0_f32, fx::blood(0.7)),
            );
        }
    }
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    if enabled && hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Кнопка копирования пути с визуальным откликом «СКОПИРОВАНО ✓».
fn path_copy_button(ui: &mut Ui, app: &mut VideoDupesApp, path: &Path) -> bool {
    let path_text = path.display().to_string();
    let now = ui.input(|input| input.time);
    let same_path = app
        .copy_feedback
        .as_ref()
        .is_some_and(|(text, _)| *text == path_text);
    let copied = same_path
        && app
            .copy_feedback
            .as_ref()
            .is_some_and(|(_, until)| now < *until);
    if same_path {
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }
    let label = if copied {
        "СКОПИРОВАНО  ✓"
    } else {
        "КОПИРОВАТЬ ПУТЬ"
    };
    let response = outline_button_tone(ui, label, None, copied);
    if response.clicked() {
        ui.ctx().copy_text(path_text.clone());
        app.copy_feedback = Some((path_text, now + 1.8));
        app.set_status("Путь скопирован в буфер обмена.", false);
        ui.ctx().request_repaint();
    }
    response.clicked()
}

fn key_value_table(ui: &mut Ui, id_salt: impl std::hash::Hash, rows: &[(&str, String)]) {
    ui.push_id(id_salt, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let width = ui.available_width().max(40.0);
        let mut outer: Option<Rect> = None;
        for (index, (label, value)) in rows.iter().enumerate() {
            let odd = index % 2 == 1;
            let frame = Frame::new()
                .fill(if odd { ROW_ALT } else { TACTICAL_FILL })
                .inner_margin(Margin {
                    left: 12,
                    right: 9,
                    top: 0,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_min_width((width - 21.0).max(20.0));
                    ui.set_min_height(25.0);
                    ui.horizontal(|ui| {
                        let key_width = ((width - 21.0) * 0.40).clamp(74.0, 140.0);
                        ui.allocate_ui_with_layout(
                            vec2(key_width, 25.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(*label)
                                            .size(11.5)
                                            .color(INSPECTOR_LABEL)
                                            .strong(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(*label);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(value)
                                        .size(12.0)
                                        .color(INSPECTOR_VALUE)
                                        .strong(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(value);
                        });
                    });
                });
            let rect = frame.response.rect;
            outer = Some(match outer {
                Some(existing) => existing.union(rect),
                None => rect,
            });
            let painter = ui.painter();
            painter.line_segment(
                [
                    pos2(rect.left(), rect.bottom()),
                    pos2(rect.right(), rect.bottom()),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(26, 26, 32)),
            );
            painter.line_segment(
                [
                    pos2(rect.left() + 1.5, rect.center().y - 6.0),
                    pos2(rect.left() + 1.5, rect.center().y + 6.0),
                ],
                Stroke::new(
                    2.0_f32,
                    if odd {
                        ACCENT
                    } else {
                        Color32::from_rgb(58, 58, 70)
                    },
                ),
            );
        }
        if let Some(rect) = outer {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, CARD_BORDER),
                egui::StrokeKind::Inside,
            );
        }
    });
}

/// Укладывает строку в заданную ширину: если текст не помещается, он
/// обрезается с многоточием. Так длинные значения (режим/глубина) никогда
/// не наезжают на левую подпись.
fn fitted_galley(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= max_width || text.is_empty() {
        return full;
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate = format!("{}…", chars.iter().collect::<String>());
        let galley = painter.layout_no_wrap(candidate, font.clone(), color);
        if galley.size().x <= max_width {
            return galley;
        }
    }
    painter.layout_no_wrap("…".to_owned(), font, color)
}

fn telemetry_row(ui: &mut Ui, label: &str, value: &str, accent: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 21.0), Sense::hover());
    let painter = ui.painter().clone();
    let value_color = if accent {
        ACCENT_BRIGHT
    } else {
        INSPECTOR_VALUE
    };
    let label_color = INSPECTOR_LABEL;
    let full_width = rect.width().max(40.0);
    let max_value_width = (full_width * 0.56).clamp(32.0, (full_width - 28.0).max(32.0));
    let value_galley = fitted_galley(
        &painter,
        value,
        FontId::proportional(12.0),
        value_color,
        max_value_width,
    );
    let max_label_width = (full_width - value_galley.size().x - 10.0).max(16.0);
    let label_galley = fitted_galley(
        &painter,
        label,
        FontId::proportional(11.5),
        label_color,
        max_label_width,
    );
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom() - 0.5),
            pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(27, 27, 34)),
    );
    painter.galley(
        pos2(
            rect.left() + 1.0,
            rect.center().y - label_galley.size().y * 0.5,
        ),
        label_galley,
        label_color,
    );
    painter.galley(
        pos2(
            rect.right() - 1.0 - value_galley.size().x,
            rect.center().y - value_galley.size().y * 0.5,
        ),
        value_galley,
        value_color,
    );
}

fn algorithm_help(kind: MediaKind, mode: SearchMode) -> (&'static str, &'static str) {
    match (kind, mode) {
        (MediaKind::Video, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные видеофайлы.",
        ),
        (MediaKind::Video, SearchMode::Similar) => (
            "dHash 64 бита по четырём кадрам (Media Foundation).",
            "Пережатые копии группируются, если расстояние не выше порога Хэмминга.",
        ),
        (MediaKind::Photo, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные изображения.",
        ),
        (MediaKind::Photo, SearchMode::Similar) => (
            "dHash 64 бита по уменьшенной копии изображения.",
            "Ресайзы и пережатия группируются, если расстояние не выше порога.",
        ),
        (MediaKind::Music, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные аудиофайлы.",
        ),
        (MediaKind::Music, SearchMode::Similar) => (
            "Lofty: исполнитель + название либо имя файла и длительность.",
            "Версии одного трека группируются в пределах допуска длительности.",
        ),
        (MediaKind::Documents, _) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные документы, архивы и установщики.",
        ),
    }
}

fn paint_hotkey_hints(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    let painter = ui.painter();
    let key_font = FontId::proportional(10.5);
    let caption_font = FontId::proportional(10.0);
    let key_fill = Color32::from_rgb(28, 28, 36);
    let key_border = Color32::from_rgb(52, 52, 66);
    let key_text = Color32::from_rgb(226, 226, 230);
    let y = rect.center().y;
    let mut x = rect.left() + 1.0;
    for (key, caption) in [
        ("[↑/↓]", "Выбор"),
        ("[Пробел]", "Отметить"),
        ("[Enter]", "Открыть"),
    ] {
        let key_galley = painter.layout_no_wrap(key.to_owned(), key_font.clone(), key_text);
        let key_rect =
            Rect::from_min_size(pos2(x, y - 9.0), vec2(key_galley.size().x + 12.0, 18.0));
        painter.rect_filled(key_rect, CornerRadius::same(4), key_fill);
        painter.rect_stroke(
            key_rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, key_border),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            key_rect.center() - key_galley.size() / 2.0,
            key_galley,
            key_text,
        );
        x = key_rect.right() + 4.0;
        let caption_galley =
            painter.layout_no_wrap(caption.to_owned(), caption_font.clone(), INSPECTOR_LABEL);
        let caption_width = caption_galley.size().x;
        if x + caption_width <= rect.right() + 1.0 {
            painter.galley(
                pos2(x, y - caption_galley.size().y / 2.0),
                caption_galley,
                INSPECTOR_LABEL,
            );
        }
        x += caption_width + 8.0;
    }
}

/// Верхняя половина пустого INSPECTOR: видоискатель с пентаграммой,
/// координатной сеткой, бегущими телеметрическими метками и пульсацией.
fn paint_empty_monitor(ui: &mut Ui, mode_label: &str, cache_present: bool, is_scanning: bool) {
    // Габариты видоискателя жёстко зафиксированы общими константами, а не
    // зависят от вкладки: переключение разделов не должно менять размер радара.
    let width = ui.available_width().max(120.0);
    let height = MONITOR_CARD_HEIGHT;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let time = ui.input(|input| input.time) as f32;
    let (spin, activity) = fx::radar_motion(ui.ctx(), is_scanning);
    let pulse = 0.5 + 0.5 * (time * (2.25 + 2.10 * activity)).sin();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(9, 9, 13));
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );

    // Координатная сетка: тонкие линии и более яркие линии каждые 4 шага.
    let step = 22.0_f32;
    let mut index = 0;
    let mut x = rect.left() + step;
    while x < rect.right() - 1.0 {
        let major = index % 4 == 3;
        painter.line_segment(
            [pos2(x, rect.top()), pos2(x, rect.bottom())],
            Stroke::new(
                1.0_f32,
                if major {
                    Color32::from_rgb(34, 25, 31)
                } else {
                    Color32::from_rgb(21, 22, 28)
                },
            ),
        );
        x += step;
        index += 1;
    }
    let mut index = 0;
    let mut y = rect.top() + step;
    while y < rect.bottom() - 1.0 {
        let major = index % 4 == 3;
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(
                1.0_f32,
                if major {
                    Color32::from_rgb(34, 25, 31)
                } else {
                    Color32::from_rgb(21, 22, 28)
                },
            ),
        );
        y += step;
        index += 1;
    }

    let center = rect.center();
    // Внешнее кольцо всегда ровно 84 px от центра — одинаково на всех вкладках.
    let reticle = MONITOR_RADAR_RADIUS / 1.28;
    let at = |radius: f32, angle: f32| center + vec2(angle.cos() * radius, angle.sin() * radius);

    // Направляющие видоискателя.
    let guide = Stroke::new(1.0_f32, Color32::from_rgb(58, 32, 38));
    painter.line_segment(
        [
            pos2(center.x, rect.top() + 26.0),
            pos2(center.x, rect.bottom() - 28.0),
        ],
        guide,
    );
    painter.line_segment(
        [
            pos2(rect.left() + 14.0, center.y),
            pos2(rect.right() - 14.0, center.y),
        ],
        guide,
    );

    // Внешняя шкала: 36 делений; при сканировании вращается вместе с радаром.
    for tick in 0..36 {
        let angle = time * 0.14 + spin + tick as f32 * std::f32::consts::TAU / 36.0;
        let major = tick % 3 == 0;
        painter.line_segment(
            [
                at(reticle * 1.17, angle),
                at(reticle * if major { 1.27 } else { 1.22 }, angle),
            ],
            Stroke::new(
                if major { 1.3_f32 } else { 1.0_f32 },
                fx::blood(if major { 0.75 } else { 0.36 }),
            ),
        );
    }
    for (scale, alpha, width) in [(1.28_f32, 0.28_f32, 1.0_f32), (1.18, 0.52, 1.2)] {
        painter.circle_stroke(
            center,
            reticle * scale,
            Stroke::new(width, fx::blood(alpha)),
        );
    }

    // Концентрические дуги, вращающиеся навстречу друг другу.
    for (scale, segments, span, spin, width, alpha) in [
        (
            1.06_f32,
            8_usize,
            0.24_f32,
            time * 0.52 + spin,
            1.5_f32,
            0.58_f32,
        ),
        (0.88, 6, 0.32, -time * 0.78 - spin, 2.0, 0.48),
    ] {
        for segment in 0..segments {
            let angle = spin + segment as f32 * std::f32::consts::TAU / segments as f32;
            painter.line_segment(
                [
                    at(reticle * scale, angle - span * 0.5),
                    at(reticle * scale, angle + span * 0.5),
                ],
                Stroke::new(width, fx::blood(alpha * (0.65 + 0.35 * pulse))),
            );
        }
    }
    if activity > 0.01 {
        for (trail, alpha) in [(0.22_f32, 0.16_f32), (0.11, 0.30), (0.0, 0.62)] {
            let angle = spin - trail;
            painter.line_segment(
                [center, at(reticle * 1.28, angle)],
                Stroke::new(1.4_f32, fx::blood(alpha * activity)),
            );
        }
    }

    // Фоновая пульсация центра и пентаграмма.
    for (scale, alpha) in [(0.62_f32, 0.055_f32), (0.38, 0.09), (0.19, 0.16)] {
        painter.circle_filled(
            center,
            reticle * scale * (0.74 + 0.26 * pulse),
            fx::blood(alpha * (0.42 + 0.58 * pulse)),
        );
    }
    let sigil_color = blend_color(
        Color32::from_rgb(106, 28, 36),
        Color32::from_rgb(226, 38, 51),
        (0.20 + 0.55 * pulse + 0.18 * activity).min(0.95),
    );
    let sigil_side = reticle / 0.46;
    paint_pentagram_rotating(
        &painter,
        Rect::from_center_size(center, vec2(sigil_side, sigil_side)),
        sigil_color,
        spin,
    );
    painter.circle_filled(
        center,
        2.4 + 1.2 * pulse,
        blend_color(
            fx::blood(0.85),
            Color32::from_rgb(255, 218, 222),
            pulse * 0.75,
        ),
    );

    paint_viewfinder_corners(&painter, rect.shrink(7.0), ACCENT_BRIGHT, 14.0, 1.6);

    // Живые угловые телеметрические метки.
    let mono = FontId::monospace(10.0);
    let telemetry_color = INSPECTOR_LABEL;
    let cache_color = if cache_present {
        ACCENT_BRIGHT
    } else {
        INSPECTOR_LABEL
    };
    let cache_galley = painter.layout_no_wrap(
        if cache_present {
            "КЭШ: ГОТОВ".to_owned()
        } else {
            "КЭШ: ПУСТ".to_owned()
        },
        mono.clone(),
        cache_color,
    );
    painter.galley(
        pos2(
            rect.right() - 15.0 - cache_galley.size().x,
            rect.top() + 14.0,
        ),
        cache_galley.clone(),
        cache_color,
    );
    // Левый режим обрезается многоточием до ширины, свободной от правого
    // статуса кэша: подписи никогда не пересекаются.
    let mode_max_width = (rect.width() - 30.0 - cache_galley.size().x - 10.0).max(32.0);
    let mode_galley = fitted_galley(
        &painter,
        &format!("РЕЖИМ: {mode_label}"),
        mono.clone(),
        telemetry_color,
        mode_max_width,
    );
    painter.galley(
        pos2(rect.left() + 15.0, rect.top() + 14.0),
        mode_galley,
        telemetry_color,
    );
    let blink = 0.42 + 0.58 * (time * 2.6).sin().max(0.0);
    painter.circle_filled(
        pos2(rect.left() + 20.0, rect.bottom() - 22.0),
        2.2,
        fx::blood(blink),
    );
    painter.text(
        pos2(rect.left() + 27.0, rect.bottom() - 22.0),
        Align2::LEFT_CENTER,
        "ПОТОКИ: ГОТОВЫ",
        mono.clone(),
        telemetry_color,
    );
    painter.text(
        pos2(rect.right() - 15.0, rect.bottom() - 22.0),
        Align2::RIGHT_CENTER,
        if is_scanning {
            "СКАНИРОВАНИЕ"
        } else {
            "ОЖИДАНИЕ"
        },
        mono,
        if is_scanning {
            ACCENT_BRIGHT
        } else {
            INSPECTOR_LABEL
        },
    );
}

/// Единая верхняя часть правого «ИНСПЕКТОРА»: строка заголовка высотой 24 px
/// со статусом, заголовок «СИСТЕМНЫЙ МОНИТОР» и карточка радара фиксированного
/// размера. При выбранной строке (`radar = None`) вызывающая сторона рисует
/// детали сразу под заголовком — геометрия шапки при этом не меняется.
pub(super) fn render_inspector_top_radar(
    ui: &mut Ui,
    badge: &str,
    selected: bool,
    radar: Option<(&str, bool, bool)>,
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), INSPECTOR_HEADER_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_height(INSPECTOR_HEADER_HEIGHT);
                ui.set_max_height(INSPECTOR_HEADER_HEIGHT);
                ui.label(RichText::new("ИНСПЕКТОР").size(12.8).color(WHITE).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // Текстовые «●/○» из бейджей вкладок не рендерим: вместо
                    // них ниже рисуется векторная точка (глиф «○» мог
                    // выглядеть как буква «О» и ломать выравнивание).
                    let text = badge.trim_start_matches(['●', '○']).trim_start();
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .size(10.5)
                                .color(if selected {
                                    ACCENT_BRIGHT
                                } else {
                                    INSPECTOR_LABEL
                                })
                                .strong(),
                        )
                        .truncate(),
                    );
                    // Точка 6 px строго по вертикальному центру заголовка,
                    // сразу слева от текста статуса.
                    let (dot_rect, _) = ui.allocate_exact_size(
                        vec2(14.0, INSPECTOR_HEADER_HEIGHT),
                        egui::Sense::hover(),
                    );
                    let center = dot_rect.center();
                    let painter = ui.painter();
                    if selected {
                        painter.circle_filled(
                            center,
                            5.6,
                            Color32::from_rgba_unmultiplied(229, 9, 20, 72),
                        );
                        painter.circle_filled(center, 3.0, ACCENT_BRIGHT);
                    } else {
                        painter.circle_filled(center, 3.0, Color32::from_rgb(150, 72, 84));
                    }
                });
            },
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("СИСТЕМНЫЙ МОНИТОР")
                .size(12.0)
                .color(TEXT)
                .strong(),
        );
        ui.add_space(4.0);
        if let Some((mode_label, cache_present, is_scanning)) = radar {
            paint_empty_monitor(ui, mode_label, cache_present, is_scanning);
        }
    });
}

fn empty_inspector_summary(
    ui: &mut Ui,
    kind: MediaKind,
    mode: SearchMode,
    folders: &[PathBuf],
    exclusions: usize,
    cache_present: bool,
) {
    let mode_label = match (kind, mode) {
        (MediaKind::Music, SearchMode::Similar) => "ПОХОЖИЕ / Lofty",
        (_, SearchMode::Exact) => "ТОЧНЫЕ / BLAKE3",
        (MediaKind::Video, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Photo, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Documents, SearchMode::Similar) => "ТОЧНЫЕ / BLAKE3",
    };
    let is_scanning = ui.ctx().data(|data| {
        data.get_temp::<bool>(egui::Id::new(ACTIVE_TAB_SCANNING_ID))
            .unwrap_or(false)
    });
    render_inspector_top_radar(
        ui,
        "● ФАЙЛ НЕ ВЫБРАН",
        false,
        Some((mode_label, cache_present, is_scanning)),
    );
    // Плавная пульсация центра — 20 обновлений в секунду, только пока
    // инспектор пуст; это не мешает анимациям сканирования (60 FPS).
    ui.ctx().request_repaint_after(Duration::from_millis(50));
    ui.add_space(5.0);
    ui.label(
        RichText::new(
            "Выберите файл в списке дубликатов — здесь появятся кадр, масштабная линейка и метаданные.",
        )
        .size(11.5)
        .color(INSPECTOR_LABEL),
    );
    ui.add_space(4.0);

    let (total, free) = selected_volume_space(folders);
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
    let cache_text = if cache_present {
        "ГОТОВ"
    } else {
        "ПУСТ"
    };
    config_card(
        ui,
        "ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА",
        |ui| {
            telemetry_row(ui, "ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", &total_text, false);
            telemetry_row(ui, "СВОБОДНО НА НИХ", &free_text, true);
            telemetry_row(ui, "ИСКЛЮЧЕНО ПАПОК", &exclusions.to_string(), false);
            telemetry_row(ui, "КЭШ ТЕКУЩЕЙ ВКЛАДКИ", cache_text, cache_present);
            if total > 0 {
                let fraction = (free as f64 / total as f64).clamp(0.0, 1.0) as f32;
                let (bar, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 11.0), Sense::hover());
                let track = Rect::from_min_max(
                    pos2(bar.left(), bar.center().y - 2.0),
                    pos2(bar.right(), bar.center().y + 2.0),
                );
                ui.painter()
                    .rect_filled(track, CornerRadius::ZERO, Color32::from_rgb(30, 30, 38));
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        track.min,
                        pos2(track.left() + track.width() * fraction, track.max.y),
                    ),
                    CornerRadius::ZERO,
                    ACCENT_BRIGHT,
                );
                painter_ticks(ui, track, 10);
            }
        },
    );
    ui.add_space(4.0);
    let (line_a, line_b) = algorithm_help(kind, mode);
    config_card(ui, "СПРАВКА ПО АЛГОРИТМУ", |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(
            RichText::new(line_a)
                .size(12.0)
                .color(INSPECTOR_VALUE)
                .strong(),
        );
        ui.add(egui::Label::new(RichText::new(line_b).size(11.5).color(INSPECTOR_LABEL)).wrap());
    });
}

/// Описание содержимого общего правого «ИНСПЕКТОРА» для системных и
/// сортировочных подвкладок. Детали выбранной строки рисует вызывающая
/// сторона; монитор, телеметрия и справка общие для всех вкладок.
pub(super) struct SharedInspectorSpec<'a> {
    pub badge: &'a str,
    pub selected: bool,
    pub monitor_mode: &'a str,
    pub cache_present: bool,
    pub is_scanning: bool,
    pub scroll_id: &'a str,
    pub telemetry: &'a [(&'a str, String, bool)],
    pub help_title: &'a str,
    pub help_body: &'a str,
}

/// Общая правая панель «ИНСПЕКТОР»: заголовок со статусом, «СИСТЕМНЫЙ
/// МОНИТОР» с анимированной пентаграммой или деталями выбранной строки,
/// «ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА» и «СПРАВКА ПО АЛГОРИТМУ».
pub(super) fn shared_inspector_panel(
    ui: &mut Ui,
    width: f32,
    spec: &SharedInspectorSpec<'_>,
    draw_selected: impl FnOnce(&mut Ui),
) {
    let inner_w = (width - 24.0)
        .min((ui.available_width() - 24.0).max(120.0))
        .max(120.0);
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(10, 10))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt(spec.scroll_id)
                .scroll_bar_visibility(
                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                )
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
                    let radar = (!spec.selected).then_some((
                        spec.monitor_mode,
                        spec.cache_present,
                        spec.is_scanning,
                    ));
                    render_inspector_top_radar(ui, spec.badge, spec.selected, radar);
                    if spec.selected {
                        draw_selected(ui);
                    } else {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Кликните по строке — здесь появятся полный путь, размер и назначение.",
                            )
                            .size(11.5)
                            .color(INSPECTOR_LABEL),
                        );
                    }
                    ui.add_space(4.0);
                    config_card(ui, "ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА", |ui| {
                        for (label, value, accent) in spec.telemetry {
                            telemetry_row(ui, label, value, *accent);
                        }
                    });
                    ui.add_space(4.0);
                    config_card(ui, "СПРАВКА ПО АЛГОРИТМУ", |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new(spec.help_title)
                                .size(12.0)
                                .color(INSPECTOR_VALUE)
                                .strong(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(spec.help_body)
                                    .size(11.5)
                                    .color(INSPECTOR_LABEL),
                            )
                            .wrap(),
                        );
                    });
                });
        });
}

/// Карточка «ПОРЯДОК ДЕЙСТВИЙ // 3 ШАГА»: нумерованные шаги с пояснениями.
pub(super) fn order_steps_card(ui: &mut Ui, title: &str, steps: &[(&str, &str)]) {
    config_card(ui, title, |ui| {
        // Горизонтальная сетка из трёх колонок, как в «ПОИСК ДУБЛИКАТОВ → ВИДЕО»:
        // одинаковые по ширине шаги со стрелками между ними.
        let inner_width = ui.available_width().max(180.0);
        let gap = 6.0_f32;
        let arrow_width = 16.0_f32;
        let arrows = steps.len().saturating_sub(1) as f32;
        let step_width = ((inner_width - arrows * (arrow_width + gap * 2.0))
            / steps.len().max(1) as f32)
            .max(84.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(gap, 0.0);
            for (index, (head, body)) in steps.iter().enumerate() {
                ui.vertical(|ui| {
                    ui.set_width(step_width);
                    ui.set_min_width(step_width);
                    let (badge, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                    ui.painter().rect_filled(
                        badge,
                        CornerRadius::same(2),
                        Color32::from_rgb(64, 14, 20),
                    );
                    ui.painter().text(
                        badge.center(),
                        Align2::CENTER_CENTER,
                        format!("{}", index + 1),
                        FontId::proportional(12.5),
                        ACCENT_BRIGHT,
                    );
                    ui.add_space(5.0);
                    ui.label(RichText::new(*head).size(12.0).color(WHITE).strong());
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(RichText::new(*body).size(11.0).color(MUTED)).wrap());
                });
                if index + 1 < steps.len() {
                    ui.label(RichText::new("→").size(14.0).color(ACCENT_BRIGHT).strong());
                }
            }
        });
    });
}

/// Содержимое выбранной строки для общего правого «ИНСПЕКТОРА».
pub(super) struct InspectorDetails {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<(String, String)>,
}

pub(super) fn draw_inspector_details(ui: &mut Ui, details: &InspectorDetails) {
    ui.add(
        egui::Label::new(
            RichText::new(&details.title)
                .size(13.0)
                .color(WHITE)
                .strong(),
        )
        .truncate(),
    )
    .on_hover_text(&details.title);
    if !details.subtitle.is_empty() {
        ui.add(egui::Label::new(RichText::new(&details.subtitle).size(11.5).color(MUTED)).wrap());
    }
    ui.add_space(3.0);
    for (label, value) in &details.rows {
        ui.label(
            RichText::new(label)
                .size(10.5)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        ui.add(egui::Label::new(RichText::new(value).size(11.5).color(TEXT)).wrap());
        ui.add_space(2.0);
    }
}

fn painter_ticks(ui: &mut Ui, track: Rect, divisions: usize) {
    for tick in 0..=divisions {
        let tx = track.left() + track.width() * tick as f32 / divisions.max(1) as f32;
        ui.painter().line_segment(
            [pos2(tx, track.top() - 2.0), pos2(tx, track.top() - 1.0)],
            Stroke::new(1.0_f32, Color32::from_rgb(74, 74, 88)),
        );
    }
}

fn paint_viewfinder_corners(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    length: f32,
    width: f32,
) {
    let stroke = Stroke::new(width, color);
    let left = rect.left();
    let right = rect.right();
    let top = rect.top();
    let bottom = rect.bottom();
    painter.line_segment([pos2(left, top), pos2(left + length, top)], stroke);
    painter.line_segment([pos2(left, top), pos2(left, top + length)], stroke);
    painter.line_segment([pos2(right, top), pos2(right - length, top)], stroke);
    painter.line_segment([pos2(right, top), pos2(right, top + length)], stroke);
    painter.line_segment([pos2(left, bottom), pos2(left + length, bottom)], stroke);
    painter.line_segment([pos2(left, bottom), pos2(left, bottom - length)], stroke);
    painter.line_segment([pos2(right, bottom), pos2(right - length, bottom)], stroke);
    painter.line_segment([pos2(right, bottom), pos2(right, bottom - length)], stroke);
}

fn paint_pentagram(painter: &egui::Painter, rect: Rect, color: Color32) {
    paint_pentagram_rotating(painter, rect, color, 0.0);
}

/// Пентаграмма с поворотом внутренней звезды; внешнее кольцо остаётся статичным.
fn paint_pentagram_rotating(painter: &egui::Painter, rect: Rect, color: Color32, angle: f32) {
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.46;
    painter.circle_stroke(
        center,
        radius,
        Stroke::new((radius * 0.055).clamp(1.0, 2.2), color),
    );
    let mut points = Vec::with_capacity(5);
    for index in 0..5 {
        let theta =
            -std::f32::consts::FRAC_PI_2 + index as f32 * std::f32::consts::TAU / 5.0 + angle;
        points.push(center + vec2(theta.cos() * radius, theta.sin() * radius));
    }
    for pair in [[0, 2], [2, 4], [4, 1], [1, 3], [3, 0]] {
        painter.line_segment(
            [points[pair[0]], points[pair[1]]],
            Stroke::new((radius * 0.05).clamp(1.0, 2.0), color),
        );
    }
    painter.circle_filled(center, (radius * 0.055).max(1.0), color);
}

/// Запускает не более двух фоновых генераторов миниатюр строк на вкладку.
fn pump_row_thumb_queue(
    ctx: &egui::Context,
    tx: &Sender<UiMessage>,
    tab: MediaKind,
    cache: &mut RowThumbCache,
) {
    while cache.in_flight < ROW_THUMB_WORKERS {
        let Some(path) = cache.queue.pop_front() else {
            break;
        };
        if !cache.queued.contains(&path) {
            continue;
        }
        cache.in_flight += 1;
        let tx = tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = crate::winmedia::row_thumbnail(&path, ROW_THUMB_WIDTH, ROW_THUMB_HEIGHT)
                .map(|preview| RowThumbImage {
                    width: preview.width,
                    height: preview.height,
                    rgba: preview.rgba,
                });
            let _ = tx.send(UiMessage::RowThumbReady { tab, path, result });
            ctx.request_repaint();
        });
    }
}

fn paint_row_thumb_placeholder(painter: &egui::Painter, rect: Rect) {
    let dim = Color32::from_rgb(42, 42, 50);
    let line = Stroke::new(1.0_f32, dim);
    painter.rect_stroke(
        rect.shrink(1.0),
        CornerRadius::same(1),
        line,
        egui::StrokeKind::Inside,
    );
    let left = rect.left() + rect.width() * 0.22;
    let right = rect.right() - rect.width() * 0.22;
    let bottom = rect.bottom() - rect.height() * 0.28;
    let top = rect.top() + rect.height() * 0.34;
    let middle = rect.center().x;
    painter.line_segment([pos2(left, bottom), pos2(middle - 3.0, top + 6.0)], line);
    painter.line_segment(
        [
            pos2(middle - 3.0, top + 6.0),
            pos2(middle + 2.0, bottom - 4.0),
        ],
        line,
    );
    painter.line_segment(
        [pos2(middle + 2.0, bottom - 4.0), pos2(right, top + 5.0)],
        line,
    );
    painter.line_segment([pos2(right, top + 5.0), pos2(right, bottom)], line);
    painter.line_segment([pos2(left, bottom), pos2(right, bottom)], line);
    painter.circle_stroke(pos2(left + 5.0, top + 2.0), 2.0, line);
}

/// Место миниатюры 64×48 в строке файла. Запрос ставится в очередь только
/// для строк, пересекающих текущую область прокрутки (viewport кадра).
pub(super) fn row_thumbnail_widget(
    ui: &mut Ui,
    cache: &mut RowThumbCache,
    path: &Path,
    visible: bool,
) {
    let (rect, _) = ui.allocate_exact_size(
        vec2(ROW_THUMB_WIDTH as f32, ROW_THUMB_HEIGHT as f32),
        Sense::hover(),
    );
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(18, 18, 22));
    if visible {
        let pending_before = cache.queue.len();
        cache.ensure(path);
        if cache.queue.len() > pending_before {
            ui.ctx().request_repaint();
        }
    }
    let texture = match cache.entries.get(path) {
        Some(RowThumbState::Ready(texture)) => Some(texture.id()),
        _ => None,
    };
    if let Some(texture) = texture {
        ui.painter().image(
            texture,
            rect.shrink(1.0),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        paint_row_thumb_placeholder(ui.painter(), rect);
    }
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 62)),
        egui::StrokeKind::Inside,
    );
}

fn paint_file_shield(painter: &egui::Painter, rect: Rect, color: Color32) {
    let point = |x: f32, y: f32| {
        pos2(
            rect.left() + rect.width() * x,
            rect.top() + rect.height() * y,
        )
    };
    let contour = vec![
        point(0.50, 0.04),
        point(0.92, 0.19),
        point(0.88, 0.58),
        point(0.72, 0.84),
        point(0.50, 0.97),
        point(0.28, 0.84),
        point(0.12, 0.58),
        point(0.08, 0.19),
    ];
    painter.add(Shape::closed_line(contour, Stroke::new(1.25_f32, color)));
    painter.circle_filled(point(0.50, 0.30), 1.3, color);
    painter.line_segment(
        [point(0.50, 0.30), point(0.50, 0.62)],
        Stroke::new(1.25_f32, color),
    );
}

/// Чекбокс строки файла. Для защищённой последней копии рисуется щит 14×14
/// цвета `#666670`; отмеченный чекбокс подсвечивается `#E50914`.
pub(super) fn file_row_checkbox(
    ui: &mut Ui,
    checked: bool,
    protected: bool,
) -> (bool, egui::Response) {
    if protected {
        let (rect, response) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
        let shield = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
        paint_file_shield(ui.painter(), shield, Color32::from_rgb(102, 102, 112));
        return (
            false,
            response.on_hover_text("Последнюю оставшуюся копию удалить нельзя"),
        );
    }
    let (rect, response) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
    let box_rect = Rect::from_center_size(rect.center(), vec2(15.0, 15.0));
    let hovered = response.hovered();
    let fill = if checked {
        ACCENT_BRIGHT
    } else if hovered {
        Color32::from_rgb(36, 23, 28)
    } else {
        CARD_ALT
    };
    let border = if checked {
        ACCENT_BRIGHT
    } else if hovered {
        ACCENT
    } else {
        BORDER
    };
    let painter = ui.painter();
    painter.rect_filled(box_rect, CornerRadius::same(2), fill);
    painter.rect_stroke(
        box_rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if checked {
        let center = box_rect.center();
        painter.add(Shape::line(
            vec![
                pos2(center.x - 3.6, center.y + 0.1),
                pos2(center.x - 1.0, center.y + 2.7),
                pos2(center.x + 4.0, center.y - 2.7),
            ],
            Stroke::new(1.8_f32, WHITE),
        ));
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (
        if response.clicked() {
            !checked
        } else {
            checked
        },
        response,
    )
}

/// Строгий вертикальный индикатор группы 3×18 px.
pub(super) fn group_accent_indicator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(3.0, 18.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, ACCENT_BRIGHT);
}

/// Кликабельная подвкладка второго уровня без выпадающих списков: активная
/// отмечается ярким текстом и тонкой красной линией снизу.
fn subtab_button(ui: &mut Ui, label: &str, selected: bool) -> egui::Response {
    let font = FontId::proportional(13.5);
    let text_color = if selected {
        INSPECTOR_VALUE
    } else {
        INSPECTOR_LABEL
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), text_color);
    let width = galley.size().x + 22.0;
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, CENTER_SUBTAB_ROW_HEIGHT), Sense::click());
    let hovered = response.hovered();
    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(58, 16, 22));
    }
    if hovered && !selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(22, 22, 28));
    }
    let painted_color = if selected || hovered {
        INSPECTOR_VALUE
    } else {
        INSPECTOR_LABEL
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, painted_color);
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        painted_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Состав второй строки навигации для выбранной главной вкладки.
fn workspace_subtabs(active: AppTab) -> &'static [(&'static str, AppTab)] {
    if active.is_duplicates() {
        &[
            ("ВИДЕО", AppTab::Video),
            ("ФОТО", AppTab::Photo),
            ("МУЗЫКА", AppTab::Music),
            ("ДОКУМЕНТЫ", AppTab::Documents),
        ]
    } else if active.is_system() {
        &[
            ("УБОРКА ХВОСТОВ", AppTab::Tails),
            ("БИТЫЕ ФАЙЛЫ", AppTab::BrokenFiles),
            ("АНАЛИЗ МЕСТА", AppTab::Space),
            ("ОЧИСТКА МУСОРА", AppTab::System),
        ]
    } else {
        &[
            ("ПО ЦЕЛЕВЫМ ПАПКАМ", AppTab::SortTargets),
            ("УМНАЯ РАСКЛАДКА", AppTab::SortSmart),
        ]
    }
}

/// Текст информационной строки для двух режимов сортировки. Для остальных
/// главных разделов подсказка не выводится.
fn sort_mode_hint(tab: AppTab) -> Option<&'static str> {
    match tab {
        AppTab::SortTargets => Some(
            "Ищет на выбранных дисках файлы, подходящие по имени и синонимам к вашим целевым папкам, и предлагает перенести их туда (доступен откат).",
        ),
        AppTab::SortSmart => Some(
            "Автоматически сортирует выбранную папку по категориям, расширениям, дате EXIF или тегам музыки. Перед переносом показывается предпросмотр, есть откат.",
        ),
        _ => None,
    }
}

/// Верхний отступ полосы подвкладок от верха CentralPanel. Один и тот же
/// для «ПОИСКА ДУБЛИКАТОВ», «ОЧИСТКИ СИСТЕМЫ» и «СОРТИРОВКИ».
const CENTER_SUBTAB_TOP_SPACER: f32 = 16.0;
/// Высота строки подвкладок (включая подчёркивание активной вкладки).
const CENTER_SUBTAB_ROW_HEIGHT: f32 = 32.0;

/// Единая верхняя полоса центральной области: подвкладки, правая кнопка
/// «📊 ДИАГРАММЫ», разделитель и подсказка режима. Вызывается первой строкой
/// CentralPanel во всех разделах, поэтому полоса всегда имеет одну и ту же
/// вертикальную и горизонтальную геометрию.
pub(crate) fn render_center_subtab_bar(app: &mut VideoDupesApp, ui: &mut Ui, ctx: &egui::Context) {
    app.show_workspace_tabs(ui, ctx);
}

/// Сводка рабочей области под строкой подвкладок: фиксированная высота,
/// эмблема режима и разделитель `#17171C`. Кнопка диаграмм живёт
/// в верхней полосе центральной панели (`show_workspace_tabs`).
pub(super) fn workspace_header(
    ui: &mut Ui,
    summary: &str,
    details: &str,
    badge: Option<&str>,
    enabled: bool,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 32.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if let Some(badge) = badge {
                ui.add_space(8.0);
                ui.label(RichText::new(badge).size(12.8).color(ACCENT_BRIGHT));
            }
            ui.add_space(10.0);
            if ui.available_width() > 0.0 {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                    ui.add(
                        egui::Label::new(
                            RichText::new(summary)
                                .size(14.0)
                                .color(if enabled { TEXT } else { MUTED })
                                .strong(),
                        )
                        .truncate(),
                    );
                    if !details.is_empty() && ui.available_width() > 24.0 {
                        ui.add(
                            egui::Label::new(RichText::new(details).size(13.5).color(MUTED))
                                .truncate(),
                        );
                    }
                });
            }
        },
    );
    let (line, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter()
        .rect_filled(line, CornerRadius::ZERO, Color32::from_rgb(23, 23, 28));
    ui.add_space(7.0);
}

/// Компактная кликабельная плашка-кнопка: открывает общее модальное окно
/// со списком непрочитанных файлов (путь + причина) и действиями.
pub(super) fn analysis_error_banner(
    ui: &mut Ui,
    failed: usize,
    errors: &[String],
    modal_open: &mut bool,
) {
    if failed == 0 && errors.is_empty() {
        return;
    }
    let count = failed.max(errors.len());
    let label = format!("⚠ Не удалось проанализировать файлов: {count} (показать список)");
    let response = ui.add_sized(
        [ui.available_width(), 30.0],
        egui::Button::new(
            RichText::new(label)
                .size(12.8)
                .color(INSPECTOR_VALUE)
                .strong(),
        )
        .fill(Color32::from_rgb(27, 17, 21))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(100, 30, 38)))
        .corner_radius(CornerRadius::same(3)),
    );
    if response
        .on_hover_text("Открыть список файлов с причиной ошибки")
        .clicked()
    {
        *modal_open = true;
    }
    ui.add_space(4.0);
}

fn looks_like_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || text.starts_with(r"\\")
}

/// Делит строку ошибки анализа на путь и причину. Поддерживает форматы
/// «путь: причина» и «путь — причина»; путь распознаётся по абсолютному виду.
fn split_analysis_error(raw: &str) -> Option<(&str, &str)> {
    let separators: Vec<usize> = raw.match_indices(": ").map(|(index, _)| index).collect();
    for &index in separators.iter().rev() {
        let candidate = &raw[..index];
        if looks_like_absolute_path(candidate) {
            return Some((candidate, raw[index + 2..].trim()));
        }
    }
    for separator in [" — ", " – "] {
        if let Some(index) = raw.rfind(separator) {
            let candidate = &raw[..index];
            if looks_like_absolute_path(candidate) {
                return Some((candidate, raw[index + separator.len()..].trim()));
            }
        }
    }
    None
}

/// Извлекает существующий путь из строки ошибки. Проверка ФС выполняется
/// только по клику пользователя, не в потоке отрисовки.
fn resolve_analysis_error_path(raw: &str) -> Option<PathBuf> {
    let separators: Vec<usize> = raw.match_indices(": ").map(|(index, _)| index).collect();
    for &index in separators.iter().rev() {
        let candidate = &raw[..index];
        if looks_like_absolute_path(candidate) && Path::new(candidate).exists() {
            return Some(PathBuf::from(candidate));
        }
    }
    for separator in [" — ", " – "] {
        if let Some(index) = raw.rfind(separator) {
            let candidate = &raw[..index];
            if looks_like_absolute_path(candidate) && Path::new(candidate).exists() {
                return Some(PathBuf::from(candidate));
            }
        }
    }
    None
}

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;

pub(super) fn scan_progress_fraction(progress: Option<&Progress>, stage: u8) -> Option<f32> {
    let progress = progress?;
    if stage <= 1 || stage == 5 {
        return None;
    }
    let total_bytes = progress.total_bytes();
    if total_bytes > 0 {
        return Some((progress.processed_bytes() as f32 / total_bytes as f32).clamp(0.0, 1.0));
    }
    let total_files = progress.total_files();
    if total_files > 0 {
        Some((progress.done_files() as f32 / total_files as f32).clamp(0.0, 1.0))
    } else {
        None
    }
}

fn format_eta(seconds: u64) -> String {
    format!("~{:02} мин {:02} сек", seconds / 60, seconds % 60)
}

/// Строка телеметрии прогресса для этапов обхода, хеширования и анализа.
pub(super) fn scan_progress_telemetry(progress: Option<&Progress>, stage: u8) -> String {
    if stage == 1 {
        let found = progress.map_or(0, Progress::found_videos);
        let bytes = progress.map_or(0, Progress::processed_bytes);
        return format!(
            "ОБХОД КАТАЛОГОВ // НАЙДЕНО: {found} файлов ({:.2} ГБ)",
            bytes as f64 / GIB_F64
        );
    }
    if !(2..=4).contains(&stage) {
        return String::from("…");
    }
    let Some(progress) = progress else {
        return String::from("…");
    };
    let percent = scan_progress_fraction(Some(progress), stage).unwrap_or(0.0) * 100.0;
    let total_bytes = progress.total_bytes();
    let volume = if total_bytes > 0 {
        format!(
            "ОБЪЁМ: {:.2} / {:.2} ГБ ({percent:.1}%)",
            progress.processed_bytes() as f64 / GIB_F64,
            total_bytes as f64 / GIB_F64
        )
    } else {
        format!("ОБЪЁМ: — / — ГБ ({percent:.1}%)")
    };
    let speed = progress.speed_bytes_per_sec();
    let speed_text = if speed > 0.5 {
        format!("{:.1} МБ/с", speed / (1024.0 * 1024.0))
    } else {
        String::from("— МБ/с")
    };
    let eta = progress
        .eta_seconds()
        .map(format_eta)
        .unwrap_or_else(|| String::from("—"));
    format!("{volume} // СКОРОСТЬ: {speed_text} // ОСТАЛОСЬ: {eta}")
}

fn paint_knife(painter: &egui::Painter, rect: Rect, color: Color32) {
    let point = |x: f32, y: f32| {
        pos2(
            rect.left() + rect.width() * x,
            rect.top() + rect.height() * y,
        )
    };
    let blade = vec![
        point(0.82, 0.06),
        point(0.94, 0.18),
        point(0.40, 0.72),
        point(0.25, 0.68),
    ];
    let handle = vec![
        point(0.24, 0.68),
        point(0.36, 0.74),
        point(0.20, 0.95),
        point(0.05, 0.86),
    ];
    let guard = vec![
        point(0.20, 0.70),
        point(0.31, 0.61),
        point(0.39, 0.69),
        point(0.29, 0.78),
    ];
    painter.add(Shape::convex_polygon(blade, color, Stroke::NONE));
    painter.add(Shape::convex_polygon(handle, color, Stroke::NONE));
    painter.add(Shape::convex_polygon(guard, color, Stroke::NONE));
}

/// Масштабная линейка по нижнему краю рамки предпросмотра.
fn paint_preview_ruler(painter: &egui::Painter, rect: Rect) {
    let inner = rect.shrink(1.5);
    if inner.width() < 60.0 {
        return;
    }
    let band = Rect::from_min_max(
        pos2(inner.left(), inner.bottom() - 24.0),
        inner.right_bottom(),
    );
    painter.rect_filled(
        band,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(8, 8, 12, 208),
    );
    painter.line_segment(
        [band.left_top(), band.right_top()],
        Stroke::new(1.0_f32, Color32::from_rgb(48, 33, 39)),
    );
    let baseline_y = band.bottom() - 8.0;
    painter.line_segment(
        [
            pos2(band.left() + 5.0, baseline_y),
            pos2(band.right() - 5.0, baseline_y),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(128, 98, 105)),
    );
    let usable = band.width() - 10.0;
    let start = band.left() + 5.0;
    let mut index = 0_usize;
    while (index as f32) * 8.0 <= usable {
        let x = start + index as f32 * 8.0;
        let major = index % 5 == 0;
        painter.line_segment(
            [
                pos2(x, baseline_y),
                pos2(x, baseline_y - if major { 6.0 } else { 3.0 }),
            ],
            Stroke::new(
                if major { 1.1_f32 } else { 0.8_f32 },
                if major {
                    Color32::from_rgb(196, 150, 158)
                } else {
                    Color32::from_rgb(110, 86, 94)
                },
            ),
        );
        index += 1;
    }
    for (fraction, label) in [
        (0.0_f32, "0"),
        (0.25, "25"),
        (0.5, "50"),
        (0.75, "75"),
        (1.0, "100"),
    ] {
        let x = start + usable * fraction;
        let anchor = if fraction <= 0.0 {
            Align2::LEFT_CENTER
        } else if fraction >= 1.0 {
            Align2::RIGHT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        painter.text(
            pos2(x, band.top() + 8.0),
            anchor,
            label,
            FontId::monospace(9.5),
            Color32::from_rgb(190, 158, 166),
        );
    }
}

/// L-образные засечки, бейдж формата/разрешения и линейка поверх кадра.
fn paint_preview_chrome(painter: &egui::Painter, rect: Rect, badge: Option<&str>) {
    let painter = painter.with_clip_rect(rect);
    paint_viewfinder_corners(&painter, rect.shrink(7.0), ACCENT_BRIGHT, 16.0, 2.0);
    paint_preview_ruler(&painter, rect);
    if let Some(badge) = badge.filter(|text| !text.is_empty()) {
        let galley = painter.layout_no_wrap(
            badge.to_owned(),
            FontId::proportional(11.5),
            Color32::from_rgb(245, 240, 242),
        );
        let inset = 9.0;
        let max_width = (rect.width() - inset * 2.0).max(40.0);
        let badge_rect = Rect::from_min_size(
            pos2(rect.left() + inset, rect.top() + inset),
            vec2((galley.size().x + 18.0).min(max_width), 21.0),
        );
        painter.rect_filled(
            badge_rect,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(9, 9, 13, 228),
        );
        painter.rect_stroke(
            badge_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, fx::blood(0.78)),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            Rect::from_min_size(badge_rect.min, vec2(3.0, badge_rect.height())),
            CornerRadius::ZERO,
            ACCENT_BRIGHT,
        );
        painter.galley(
            pos2(
                badge_rect.left() + 9.0,
                badge_rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            Color32::from_rgb(245, 240, 242),
        );
    }
}

/// Итоговый баннер после удаления: счётчик плавно накручивается от нуля.
fn draw_freed_banner(ui: &mut Ui, animation: &FreedAnimation, now: f64) {
    let elapsed = (now - animation.started).max(0.0) as f32;
    let alpha = fx::freed_banner_alpha(elapsed);
    if alpha <= 0.002 {
        return;
    }
    let counted = fx::freed_count_bytes(elapsed, animation.bytes);
    let counted_text = format_size(counted);
    let ratio = if animation.bytes > 0 {
        (counted as f64 / animation.bytes as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let details = format!(
        "ФАЙЛОВ: {}  //  В КОРЗИНУ: {}  //  БЕЗВОЗВРАТНО: {}",
        animation.files,
        format_size(animation.trashed_bytes),
        format_size(animation.freed_bytes)
    );
    let note = if animation.trashed_bytes > 0 {
        "Место из корзины освободится после её очистки."
    } else {
        "Файлы удалены безвозвратно."
    };
    ui.scope(|ui| {
        ui.set_opacity(alpha);
        Frame::new()
            .fill(Color32::from_rgb(30, 16, 20))
            .stroke(Stroke::new(1.0_f32, fx::blood(0.65)))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                    paint_knife(ui.painter(), icon_rect.shrink(2.0), ACCENT_BRIGHT);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("ОСВОБОЖДЕНО ОТ ДУБЛИКАТОВ")
                                .size(12.8)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                        ui.label(RichText::new(note).size(12.0).color(MUTED));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(&counted_text)
                                .size(27.0)
                                .color(WHITE)
                                .strong(),
                        );
                    });
                });
                ui.add(egui::Label::new(RichText::new(details).size(12.0).color(MUTED)).wrap());
                ui.add_space(4.0);
                let width = ui.available_width();
                let (bar, _) = ui.allocate_exact_size(vec2(width, 2.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::ZERO, CARD_ALT);
                ui.painter().rect_filled(
                    Rect::from_min_size(bar.min, vec2(bar.width() * ratio, 2.0)),
                    CornerRadius::ZERO,
                    ACCENT_BRIGHT,
                );
            });
    });
}

fn preview_thumb(ui: &mut Ui, state: Option<&PreviewState>, size: Vec2) {
    match state {
        Some(PreviewState::Ready { texture, .. }) => {
            let response = ui.add(egui::Image::new((texture.id(), size)).fit_to_exact_size(size));
            ui.painter().rect_stroke(
                response.rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, BORDER),
                egui::StrokeKind::Inside,
            );
        }
        _ => {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::ZERO, BG);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, BORDER),
                egui::StrokeKind::Inside,
            );
            let text = match state {
                Some(PreviewState::Failed(_)) => "НЕТ КАДРА",
                _ => "ЗАГРУЗКА…",
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                FontId::proportional(12.0),
                MUTED,
            );
        }
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let system_fonts = [
        ("segoe-ui", r"C:\Windows\Fonts\segoeui.ttf", true),
        ("segoe-ui-symbol", r"C:\Windows\Fonts\seguisym.ttf", false),
        ("segoe-ui-emoji", r"C:\Windows\Fonts\seguiemj.ttf", false),
        ("consolas", r"C:\Windows\Fonts\consola.ttf", false),
    ];
    for (name, path, first) in system_fonts {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                if let Some(list) = fonts.families.get_mut(&family) {
                    if first {
                        list.insert(0, name.to_owned());
                    } else {
                        list.push(name.to_owned());
                    }
                }
            }
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    let visuals = &mut style.visuals;
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.extreme_bg_color = Color32::from_rgb(8, 8, 10);
    visuals.faint_bg_color = CARD_ALT;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.selection.bg_fill = Color32::from_rgb(85, 22, 28);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.weak_bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.inactive.bg_fill = CARD_ALT;
    visuals.widgets.inactive.weak_bg_fill = CARD_ALT;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 24, 29);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(50, 24, 28);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::ZERO;
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.weak_bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::ZERO;
    style.spacing.item_spacing = vec2(8.0, 6.0);
    style.spacing.button_padding = vec2(10.0, 5.0);
    style.spacing.interact_size.y = 24.0;
    configure_scroll_style(&mut style);
    // Глобальная типографика: вторичные подписи не меньше 12 pt, основной
    // текст 14.5 pt, заголовки 18 pt, моноширинный 13 pt.
    style.text_styles = [
        (TextStyle::Small, FontId::proportional(13.5)),
        (TextStyle::Body, FontId::proportional(14.5)),
        (TextStyle::Button, FontId::proportional(14.5)),
        (TextStyle::Heading, FontId::proportional(18.0)),
        (TextStyle::Monospace, FontId::monospace(14.5)),
    ]
    .into();
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    use super::inspector::{CompareCard, compare_winners, comparison_card, comparison_pair};
    use super::review::draw_review_animation_card;
    use super::video_gui::group_matches_search;

    fn test_file(
        name: &str,
        size: u64,
        modified: u64,
        width: u32,
        height: u32,
        bitrate: u64,
    ) -> GuiFile {
        GuiFile {
            info: FileInfo {
                path: PathBuf::from(format!(r"C:\video\{name}")),
                size,
                modified: UNIX_EPOCH + Duration::from_secs(modified),
            },
            meta: Some(VideoMeta {
                duration_sec: 30.0,
                width,
                height,
                codec: "h264".to_string(),
                bitrate,
            }),
        }
    }

    fn test_group(kind: GroupKind, files: Vec<GuiFile>, selected: &[usize]) -> GuiGroup {
        let mut group = GuiGroup::from_files(kind, files, None);
        group.selected = selected.iter().copied().collect::<HashSet<_>>();
        group
    }

    fn similar_group(selected: &[usize]) -> GuiGroup {
        test_group(
            GroupKind::Similar,
            vec![
                test_file("low.mp4", 100, 10, 640, 360, 500_000),
                test_file("medium.mp4", 200, 20, 1280, 720, 1_500_000),
                test_file("high.mp4", 300, 30, 1920, 1080, 3_000_000),
            ],
            selected,
        )
    }

    pub(super) fn empty_test_app() -> VideoDupesApp {
        super::demo_app()
    }

    #[test]
    fn window_icon_is_decoded_from_embedded_ico() {
        let icon = window_icon().expect("embedded application icon should decode");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn similar_comparison_pairs_best_original_with_duplicate() {
        let marked = similar_group(&[2]);
        // Досматриваем отмеченный дубликат: слева — лучшая оставшаяся копия.
        assert_eq!(comparison_pair(&marked, 2), Some((1, 2)));
        // Досматриваем оригинал: он остаётся слева, справа — выбранный дубликат.
        assert_eq!(comparison_pair(&marked, 1), Some((1, 2)));
        // Досматриваем ещё одну остающуюся копию — сравниваем её с отмеченной.
        assert_eq!(comparison_pair(&marked, 0), Some((0, 2)));

        let unmarked = similar_group(&[]);
        // Без отметок оригиналом считается лучшее качество.
        assert_eq!(comparison_pair(&unmarked, 0), Some((2, 0)));
        // Если выбран сам оригинал, справа — самая слабая альтернатива.
        assert_eq!(comparison_pair(&unmarked, 2), Some((2, 0)));
    }

    #[test]
    fn exact_comparison_keeps_oldest_remaining_copy() {
        let files = vec![
            test_file("old.mp4", 100, 100, 1920, 1080, 2_000_000),
            test_file("middle.mp4", 100, 200, 1920, 1080, 2_000_000),
            test_file("new.mp4", 100, 300, 1920, 1080, 2_000_000),
        ];
        let marked = test_group(GroupKind::Exact, files.clone(), &[0]);
        assert_eq!(comparison_pair(&marked, 0), Some((1, 0)));
        assert_eq!(comparison_pair(&marked, 1), Some((1, 0)));
        let unmarked = test_group(GroupKind::Exact, files, &[]);
        assert_eq!(comparison_pair(&unmarked, 1), Some((0, 1)));
        assert_eq!(comparison_pair(&unmarked, 0), Some((0, 1)));
    }

    #[test]
    fn comparison_pairs_need_at_least_two_files() {
        let single = test_group(
            GroupKind::Similar,
            vec![test_file("only.mp4", 100, 10, 1280, 720, 1_000_000)],
            &[],
        );
        assert_eq!(comparison_pair(&single, 0), None);
        let group = similar_group(&[]);
        assert_eq!(comparison_pair(&group, 99), None);
    }

    #[test]
    fn comparison_highlights_only_strictly_higher_known_metrics() {
        let full_hd = VideoMeta {
            duration_sec: 30.0,
            width: 1920,
            height: 1080,
            codec: "h264".to_string(),
            bitrate: 4_000_000,
        };
        let hd = VideoMeta {
            width: 1280,
            height: 720,
            bitrate: 2_000_000,
            ..full_hd.clone()
        };

        let left_better = compare_winners(Some(&full_hd), 2_000, Some(&hd), 1_000);
        assert_eq!(left_better.resolution, Some(MetricSide::Left));
        assert_eq!(left_better.bitrate, Some(MetricSide::Left));
        assert_eq!(left_better.size, Some(MetricSide::Left));

        let right_better = compare_winners(Some(&hd), 500, Some(&full_hd), 1_000);
        assert_eq!(right_better.resolution, Some(MetricSide::Right));
        assert_eq!(right_better.bitrate, Some(MetricSide::Right));
        assert_eq!(right_better.size, Some(MetricSide::Right));

        let equal = compare_winners(Some(&full_hd), 2_000, Some(&full_hd), 2_000);
        assert_eq!(equal, CompareWinners::default());

        // Если метаданные ещё не загрузились, разрешение и битрейт не подсвечиваются.
        let missing = compare_winners(None, 100, Some(&full_hd), 200);
        assert_eq!(missing.resolution, None);
        assert_eq!(missing.bitrate, None);
        assert_eq!(missing.size, Some(MetricSide::Right));

        let unknown_bitrate = VideoMeta {
            bitrate: 0,
            ..hd.clone()
        };
        let unknown = compare_winners(Some(&unknown_bitrate), 100, Some(&hd), 100);
        assert_eq!(unknown.bitrate, None);
        assert_eq!(unknown.size, None);
    }

    #[test]
    fn delayed_report_finishes_only_after_review_blade_and_starts_counter() {
        let mut app = empty_test_app();
        let group = similar_group(&[0]);
        let removed_path = group.files[0].info.path.clone();
        app.result = Some(ScanModel {
            mode: SearchMode::Similar,
            groups: vec![group],
            scanned_videos: 2,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.review_open = true;
        app.deleting = true;
        app.review_finish = Some(ReviewFinishAnimation {
            started: 10.0,
            total_cards: 1,
        });

        let report = DeleteReport {
            removed: HashSet::from([removed_path.clone()]),
            stats: DeleteStats {
                deleted_files: 1,
                trashed_files: 1,
                trashed_bytes: 100,
                ..DeleteStats::default()
            },
            messages: Vec::new(),
        };
        app.tx
            .send(UiMessage::DeleteFinished(report))
            .expect("test channel is open");
        app.receive_messages(&egui::Context::default());

        // Файл уже удалён, но окно ревью ждёт завершения анимации.
        assert!(app.review_finish.is_some());
        assert!(app.review_open);
        assert!(app.deleting);
        assert!(app.pending_delete_report.is_some());
        assert!(app.freed_animation.is_none());
        assert_eq!(app.result.as_ref().unwrap().groups[0].files.len(), 3);

        app.advance_animations(10.0 + f64::from(REVIEW_FINISH_SECONDS) - 0.02);
        assert!(app.review_finish.is_some());
        assert!(app.deleting);

        let finished_at = 10.0 + f64::from(REVIEW_FINISH_SECONDS) + 0.01;
        app.advance_animations(finished_at);
        assert!(app.review_finish.is_none());
        assert!(!app.review_open);
        assert!(!app.deleting);
        assert!(app.pending_delete_report.is_none());
        let remaining = &app.result.as_ref().unwrap().groups[0];
        assert_eq!(remaining.files.len(), 2);
        assert!(
            remaining
                .files
                .iter()
                .all(|file| file.info.path != removed_path)
        );
        let freed = app.freed_animation.expect("freed counter should start");
        assert_eq!(freed.bytes, 100);
        assert_eq!(freed.started, finished_at);
        assert_eq!(freed.files, 1);
        assert_eq!(freed.trashed_bytes, 100);

        // Баннер исчезает после удержания итога.
        app.advance_animations(finished_at + f64::from(FREED_BANNER_SECONDS) + 0.01);
        assert!(app.freed_animation.is_none());
        assert!(!app.has_active_animation(finished_at + 5.0));
    }

    #[test]
    fn comparison_cards_banner_and_review_cards_render_headlessly() {
        let ctx = egui::Context::default();
        let left = test_file("original.mp4", 5_000, 10, 1920, 1080, 5_000_000);
        let right = test_file("copy.mp4", 1_000, 20, 1280, 720, 1_000_000);
        let left_meta = left.meta.as_ref();
        let right_meta = right.meta.as_ref();
        let winners = compare_winners(left_meta, left.info.size, right_meta, right.info.size);
        let banner = FreedAnimation {
            started: 0.0,
            bytes: 1_500_000,
            files: 2,
            trashed_bytes: 1_000_000,
            freed_bytes: 500_000,
        };
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1024.0, 900.0))),
            time: Some(0.6),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ctx, |ui| {
                    ui.set_width(510.0);
                    ui.columns(2, |columns| {
                        comparison_card(
                            &mut columns[0],
                            CompareCard {
                                role: "ОРИГИНАЛ",
                                status: "ОСТАЁТСЯ В ГРУППЕ",
                                status_color: MUTED,
                                file: &left,
                                meta: left_meta,
                                preview: None,
                                inspected: true,
                                winner_resolution: winners.resolution == Some(MetricSide::Left),
                                winner_bitrate: winners.bitrate == Some(MetricSide::Left),
                                winner_size: winners.size == Some(MetricSide::Left),
                            },
                        );
                        comparison_card(
                            &mut columns[1],
                            CompareCard {
                                role: "ДУБЛИКАТ",
                                status: "К УДАЛЕНИЮ",
                                status_color: ACCENT_BRIGHT,
                                file: &right,
                                meta: right_meta,
                                preview: None,
                                inspected: false,
                                winner_resolution: winners.resolution == Some(MetricSide::Right),
                                winner_bitrate: winners.bitrate == Some(MetricSide::Right),
                                winner_size: winners.size == Some(MetricSide::Right),
                            },
                        );
                    });
                    draw_freed_banner(ui, &banner, 0.6);
                    let timing = fx::review_card_timing(0.45, 0, 2);
                    draw_review_animation_card(ui, 0, GroupKind::Similar, &left, None, timing);
                });
        });
        assert!(output.shapes.len() > 50);
    }

    #[test]
    fn settings_panel_pins_footer_and_scrolls_to_bottom_checkboxes() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.drives = ["C:\\", "D:\\", "E:\\", "F:\\"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.folders = ["C:\\", "E:\\Archive", "F:\\Архив"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.exclusions = ["C:\\Windows", "E:\\cache", "F:\\temp"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.extensions = vec!["mp4".to_string(), "mkv".to_string()];
        app.extensions_input = "mp4, mkv".to_string();
        const HEIGHT: f32 = 720.0;
        let mut run = |events: Vec<egui::Event>, time: f64| -> egui::FullOutput {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1220.0, HEIGHT))),
                time: Some(time),
                events,
                ..egui::RawInput::default()
            };
            ctx.run(raw, |ctx| {
                app.show_header(ctx);
                app.show_settings(ctx);
            })
        };
        // Возвращает прямоугольник текста, реально видимый после обрезки.
        let visible_text = |output: &egui::FullOutput, needle: &str| -> Option<Rect> {
            output.shapes.iter().find_map(|clipped| {
                if let Shape::Text(text) = &clipped.shape {
                    if text.galley.text().contains(needle) {
                        let rect = Rect::from_min_size(text.pos, text.galley.size());
                        let visible = rect.intersect(clipped.clip_rect);
                        if visible.width() > 4.0 && visible.height() > 4.0 {
                            return Some(visible);
                        }
                    }
                }
                None
            })
        };
        let check_footer = |output: &egui::FullOutput, stage: &str| {
            let button = output
                .shapes
                .iter()
                .find_map(|clipped| {
                    if let Shape::Text(text) = &clipped.shape {
                        if text.galley.text().contains("ЗАПУСТИТЬ СКАНИРОВАНИЕ")
                        {
                            return Some(Rect::from_min_size(text.pos, text.galley.size()));
                        }
                    }
                    None
                })
                .unwrap_or_else(|| panic!("{stage}: кнопка запуска не найдена"));
            assert!(
                button.bottom() <= HEIGHT,
                "{stage}: кнопка запуска обрезана снизу: {button:?}"
            );
            assert!(
                button.top() > HEIGHT - 90.0,
                "{stage}: кнопка запуска не прижата к низу: {button:?}"
            );
        };

        let first = run(Vec::new(), 0.5);
        check_footer(&first, "исходный кадр");
        assert!(
            visible_text(&first, "Звуковой сигнал по завершении").is_none(),
            "при высоте 720 px нижние чекбоксы должны уходить в прокрутку"
        );

        // Колесо мыши над панелью: прокручиваем до самого низа.
        let _ = run(
            vec![
                egui::Event::PointerMoved(pos2(160.0, 400.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -4000.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.52,
        );
        let mut saw_checkbox = false;
        for step in 0..12 {
            let frame = run(Vec::new(), 0.55 + step as f64 * 0.05);
            check_footer(&frame, "после прокрутки");
            if visible_text(&frame, "Звуковой сигнал по завершении").is_some()
            {
                saw_checkbox = true;
                break;
            }
        }
        assert!(
            saw_checkbox,
            "нижний чекбокс должен достигаться прокруткой панели"
        );
    }

    #[test]
    fn full_app_frames_render_in_scanning_result_and_review_states() {
        let ctx = egui::Context::default();
        let run_frame = |app: &mut VideoDupesApp, time: f64| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                app.show_settings(ctx);
                app.show_inspector(ctx);
                app.show_center(ctx);
                app.show_bottom_bar(ctx);
                app.show_review(ctx);
                app.paint_scan_transition(ctx, time);
                app.advance_animations(time);
            });
        };

        let mut app = empty_test_app();
        // Пустое состояние.
        run_frame(&mut app, 0.1);

        // Активное сканирование с сигилом и переходом-рассечением.
        app.scanning = true;
        app.scan_intro_started = Some(0.2);
        app.scan_progress = Some(Arc::new(Progress::new(false)));
        run_frame(&mut app, 0.28);
        run_frame(&mut app, 0.7);
        app.scanning = false;
        app.scan_progress = None;

        // Результаты с пережатой парой и включённым сравнением 1:1.
        app.result = Some(ScanModel {
            mode: SearchMode::Similar,
            groups: vec![similar_group(&[0])],
            scanned_videos: 3,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.selected_file = Some((0, 0));
        app.compare_mode = true;
        run_frame(&mut app, 1.2);

        // Окно ревью в середине анимации удаления.
        app.review_open = true;
        app.deleting = true;
        app.delete_progress = Some(Arc::new(Progress::new(false)));
        app.review_finish = Some(ReviewFinishAnimation {
            started: 2.0,
            total_cards: 1,
        });
        run_frame(&mut app, 2.45);
        assert!(app.review_open, "animation has not finished yet");

        // Итоговый баннер со счётчиком.
        app.review_open = false;
        app.review_finish = None;
        app.deleting = false;
        app.delete_progress = None;
        app.freed_animation = Some(FreedAnimation {
            started: 3.0,
            bytes: 991_017,
            files: 1,
            trashed_bytes: 991_017,
            freed_bytes: 0,
        });
        run_frame(&mut app, 3.6);
        assert!(app.freed_animation.is_some());
    }

    #[test]
    fn full_app_frames_render_photo_and_music_tabs_including_review() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let run_media_frame = |app: &mut VideoDupesApp, kind: MediaKind, time: f64| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                media_gui::show_media_workspace(app, ctx, kind);
                app.paint_tab_transition(ctx, time);
            });
        };

        for kind in [MediaKind::Photo, MediaKind::Music] {
            app.active_tab = AppTab::from_media(kind);
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.scanning = true;
            state.scan_started = Some(0.2);
            state.scan_progress = Some(Arc::new(Progress::new(false)));
            run_media_frame(&mut app, kind, 0.7);

            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.scanning = false;
            state.scan_progress = None;
            let files = if kind == MediaKind::Photo {
                vec![
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\original.png"),
                            size: 500_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(100),
                        },
                        meta: Some(media_gui::MediaMeta::Photo(crate::photo::PhotoMeta {
                            width: 1920,
                            height: 1080,
                            format: "PNG".into(),
                            dhash: Some(0x1234),
                        })),
                    },
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\compressed.jpg"),
                            size: 80_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(200),
                        },
                        meta: Some(media_gui::MediaMeta::Photo(crate::photo::PhotoMeta {
                            width: 1280,
                            height: 720,
                            format: "JPG".into(),
                            dhash: Some(0x1235),
                        })),
                    },
                ]
            } else {
                vec![
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\song.flac"),
                            size: 35_000_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(100),
                        },
                        meta: Some(media_gui::MediaMeta::Music(crate::music::MusicMeta {
                            duration_sec: 180.0,
                            bitrate_kbps: 900,
                            sample_rate: 44_100,
                            channels: 2,
                            artist: "Artist".into(),
                            title: "Song".into(),
                            album: "Album".into(),
                            cover: None,
                            format: "FLAC".into(),
                        })),
                    },
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\song.mp3"),
                            size: 4_200_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(200),
                        },
                        meta: Some(media_gui::MediaMeta::Music(crate::music::MusicMeta {
                            duration_sec: 180.4,
                            bitrate_kbps: 128,
                            sample_rate: 44_100,
                            channels: 2,
                            artist: "Artist".into(),
                            title: "Song".into(),
                            album: "Album".into(),
                            cover: None,
                            format: "MP3".into(),
                        })),
                    },
                ]
            };
            let mut group = media_gui::MediaGroup::from_files(
                GroupKind::Similar,
                files,
                Some(if kind == MediaKind::Photo { 2.0 } else { 0.4 }),
            );
            group.selected.insert(1);
            state.result = Some(media_gui::MediaScanModel {
                mode: SearchMode::Similar,
                groups: vec![group],
                scanned: 2,
                failed_analysis: 0,
                analysis_errors: Vec::new(),
                notice: None,
            });
            state.selected_file = Some((0, 0));
            state.compare_mode = true;
            state.charts.toggle(0.0, false);
            state.chart_group = Some(0);
            state.chart_scroll_to = Some(0);
            run_media_frame(&mut app, kind, 1.2);
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            assert!(state.chart_scroll_to.is_none());

            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.review_open = true;
            state.deleting = true;
            state.delete_progress = Some(Arc::new(Progress::new(false)));
            state.review_finish = Some(ReviewFinishAnimation {
                started: 2.0,
                total_cards: 1,
            });
            run_media_frame(&mut app, kind, 2.45);
            let review_still_open = if kind == MediaKind::Photo {
                app.photo_tab.review_open
            } else {
                app.music_tab.review_open
            };
            assert!(
                review_still_open,
                "review animation should still be running"
            );
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.review_open = false;
            state.review_finish = None;
            state.deleting = false;
            state.delete_progress = None;
            state.freed_animation = Some(FreedAnimation {
                started: 3.0,
                bytes: 80_000,
                files: 1,
                trashed_bytes: 80_000,
                freed_bytes: 0,
            });
            run_media_frame(&mut app, kind, 3.6);
        }
        assert!(app.photo_tab.preview_queue.len() + app.music_tab.preview_queue.len() > 0);
    }

    #[test]
    fn reference_folder_preset_keeps_inside_copies_and_guards_other_groups() {
        let file_at = |path: &str, modified: u64| GuiFile {
            info: FileInfo {
                path: PathBuf::from(path),
                size: 100,
                modified: UNIX_EPOCH + Duration::from_secs(modified),
            },
            meta: None,
        };
        let groups = vec![
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![
                    file_at(r"C:\ref\a.mp4", 30),
                    file_at(r"C:\other\a.mp4", 10),
                    file_at(r"C:\ref\sub\a_copy.mp4", 20),
                ],
                None,
            ),
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![
                    file_at(r"C:\outside\b_old.mp4", 5),
                    file_at(r"C:\outside\b_new.mp4", 15),
                ],
                None,
            ),
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![file_at(r"C:\ref\c1.mp4", 1), file_at(r"C:\ref\c2.mp4", 2)],
                None,
            ),
        ];
        let mut app = empty_test_app();
        app.result = Some(ScanModel {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: 7,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });

        app.apply_reference_folder(PathBuf::from(r"C:\REF\"));
        let model = app.result.as_ref().unwrap();
        assert_eq!(model.groups[0].selected, HashSet::from([1]));
        assert_eq!(model.groups[1].selected, HashSet::from([1]));
        assert!(model.groups[2].selected.is_empty());
        assert_eq!(model.selected_count(), 2);
        assert_eq!(app.reference_folder, Some(PathBuf::from(r"C:\REF\")));

        assert!(group_matches_search(&model.groups[0], "A_COPY"));
        assert!(group_matches_search(&model.groups[0], r"c:\ref\"));
        assert!(!group_matches_search(&model.groups[1], "ref"));
    }

    #[test]
    fn system_tab_renders_cards_files_report_and_confirm_modal() {
        use crate::system::{CategoryClean, CleanReport, FileEntry, SystemScan};

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.active_tab = AppTab::System;
        let mut scan = SystemScan {
            free_bytes: 42_000_000_000,
            total_bytes: 100_000_000_000,
            ..SystemScan::default()
        };
        scan.categories[0].files = 12;
        scan.categories[0].bytes = 5_242_880;
        scan.categories[0].top_files.push(FileEntry {
            path: PathBuf::from(r"C:\Users\User\AppData\Local\Temp\big_old.tmp"),
            bytes: 4_000_000,
        });
        scan.categories[2].files = 3;
        scan.categories[2].bytes = 1_048_576;
        app.system.expanded[0] = true;
        system_gui::handle_scan_finished(&mut app, scan);
        let mut report = CleanReport {
            freed_bytes: 6_291_456,
            freed_files: 15,
            skipped_locked: 2,
            ..CleanReport::default()
        };
        report.per_category[0] = CategoryClean {
            freed_bytes: 6_291_456,
            freed_files: 15,
            skipped_locked: 2,
            skipped_other: 0,
        };
        app.system.last_report = Some(report);
        app.system.confirm_open = true;
        app.system_cut_started = Some(0.0);
        app.system_cut_seed = fx::next_cut_seed();
        app.system.charts.toggle(0.0, false);

        for time in [0.05, 0.35, 0.80] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                system_gui::show_system_workspace(&mut app, ctx);
                app.paint_system_cut(ctx, time);
            });
        }
        assert_eq!(app.active_tab, AppTab::System);
        assert!(!app.system.is_busy());
        assert!(!app.has_active_animation(5.0));
    }

    #[test]
    fn video_and_sort_chart_panels_render_open_with_filters_and_scroll() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let groups = vec![
            test_group(
                GroupKind::Exact,
                vec![
                    test_file("alpha.mp4", 9_000, 10, 1920, 1080, 1_000_000),
                    test_file("alpha copy.mp4", 9_000, 20, 1920, 1080, 1_000_000),
                    test_file("alpha copy 2.mp4", 9_000, 30, 1920, 1080, 1_000_000),
                ],
                &[],
            ),
            test_group(
                GroupKind::Exact,
                vec![
                    test_file("beta.mkv", 2_000, 10, 1280, 720, 500_000),
                    test_file("beta copy.mkv", 2_000, 20, 1280, 720, 500_000),
                ],
                &[],
            ),
        ];
        app.result = Some(ScanModel {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: 5,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.video_charts.toggle(0.0, false);
        app.video_chart_group = Some(1);
        app.video_chart_extension = Some("mkv".into());
        app.video_chart_scroll_to = Some(1);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(0.5),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw.clone(), |ctx| {
            app.show_header(ctx);
            app.show_center(ctx);
        });
        assert!(output.shapes.len() > 100);
        assert!(app.video_chart_scroll_to.is_none());
        assert!(app.result.is_some());

        use crate::organizer_targets::{Candidate, OrganizerTarget};
        let mut sort_app = empty_test_app();
        sort_app.organizer.targets = vec![
            OrganizerTarget {
                path: PathBuf::from(r"C:\Sorted\Video"),
                custom_keywords: Vec::new(),
            },
            OrganizerTarget {
                path: PathBuf::from(r"C:\Sorted\Music"),
                custom_keywords: Vec::new(),
            },
        ];
        sort_app.organizer.candidates = vec![
            Candidate {
                path: PathBuf::from(r"C:\Incoming\clip.mp4"),
                name: "clip.mp4".into(),
                size: 50_000,
                kind: MediaKind::Video,
                keyword: "video".into(),
                matched_targets: vec![0],
            },
            Candidate {
                path: PathBuf::from(r"C:\Incoming\song.mp3"),
                name: "song.mp3".into(),
                size: 8_000,
                kind: MediaKind::Music,
                keyword: "music".into(),
                matched_targets: vec![1],
            },
        ];
        sort_app.organizer.assignments = vec![Some(0), Some(1)];
        sort_app.organizer.approved = vec![true, true];
        sort_app.organizer.apply_keyword_edits();
        sort_app.organizer.charts.toggle(0.0, false);
        sort_app.organizer.target_filter = Some(1);
        let output = ctx.run(raw, |ctx| {
            sort_app.show_header(ctx);
            organizer_targets_gui::show_organizer_workspace(&mut sort_app, ctx);
        });
        assert!(output.shapes.len() > 100);
        assert_eq!(sort_app.organizer.target_filter, Some(1));
        assert_eq!(sort_app.organizer.candidates.len(), 2);
    }

    #[test]
    fn smart_sort_dry_run_tree_and_vacuum_banner_render() {
        use crate::smart_organizer::{ScanDepth, SmartItem, SmartMode, SmartPlan};

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.smart_organizer.mode = SmartMode::SemanticCategories;
        app.smart_organizer.depth = ScanDepth::Vacuum;
        app.smart_organizer.plan = Some(SmartPlan {
            depth: ScanDepth::Vacuum,
            grouping: SmartMode::SemanticCategories,
            skipped_protected: 2,
            items: vec![
                SmartItem {
                    root: PathBuf::from(r"C:\In"),
                    category: "Изображения".into(),
                    bundle: Some(1),
                    selected: true,
                    source: PathBuf::from(r"C:\In\a.jpg"),
                    destination: PathBuf::from(r"C:\In\Изображения\a.jpg"),
                    size: 10,
                    is_dir: false,
                    duplicate_of: None,
                },
                SmartItem {
                    root: PathBuf::from(r"C:\In"),
                    category: "Документы".into(),
                    bundle: None,
                    selected: true,
                    source: PathBuf::from(r"C:\In\doc.pdf"),
                    destination: PathBuf::from(r"C:\In\Документы\doc.pdf"),
                    size: 20,
                    is_dir: false,
                    duplicate_of: Some(PathBuf::from(r"C:\In\Документы\doc.pdf")),
                },
            ],
            ..SmartPlan::default()
        });
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(0.5),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw, |ctx| {
            app.show_header(ctx);
            smart_organizer_gui::show_smart_workspace(&mut app, ctx);
        });
        assert!(output.shapes.len() > 100);
        // «Пылесос» требует отдельного подтверждения.
        assert!(!app.smart_organizer.vacuum_ack);
        assert_eq!(app.smart_organizer.plan.as_ref().unwrap().items.len(), 2);
    }

    #[test]
    fn about_modal_renders_typography_and_links_then_closes_to_idle() {
        fn collect_text(shape: &egui::Shape, output: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => output.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, output);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let raw = |time: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(time),
            ..egui::RawInput::default()
        };
        let _ = ctx.run(raw(1.0), |ctx| {
            app.set_about_open(ctx, 1.0, true);
        });
        // Первый кадр Area — измерительный (sizing pass), второй уже рисует.
        let _ = ctx.run(raw(1.05), |ctx| {
            app.show_about_modal(ctx, 1.05);
        });
        let output = ctx.run(raw(1.09), |ctx| {
            app.show_about_modal(ctx, 1.09);
        });
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        for needle in [
            "VOID_CLEANER // О ПРОЕКТЕ",
            "Задумка и проектировка: pittbur",
            "«Разработано по брейндед системе",
            "в обнимку с ИИ-ассистентами.»",
            "Портативная утилита · Без записи в реестр · Удаление только в Корзину",
            "GitHub",
            "Telegram",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(needle)),
                "modal text missing: {needle}; rendered: {texts:?}"
            );
        }
        let _ = ctx.run(raw(1.12), |ctx| {
            app.show_about_modal(ctx, 1.12);
            app.set_about_open(ctx, 1.12, false);
        });
        let output = ctx.run(raw(1.4), |ctx| {
            app.show_about_modal(ctx, 1.4);
        });
        let mut closed_texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut closed_texts);
        }
        assert!(!closed_texts.iter().any(|text| text.contains("О ПРОЕКТЕ")));
        assert_eq!(app.about_visibility, 0.0);
        assert!(app.about_animation.is_none());
        assert!(!app.has_active_animation(1.4));
    }

    #[test]
    fn header_status_and_settings_stay_inside_standard_and_min_width() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.active_tab = AppTab::SortSmart;
        app.last_sort_tab = AppTab::SortSmart;
        for (width, busy) in [(1540.0_f32, false), (1220.0, false), (1220.0, true)] {
            app.smart_organizer.scanning = busy;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 900.0))),
                time: Some(0.5),
                ..egui::RawInput::default()
            };
            let output = ctx.run(raw, |ctx| app.show_header(ctx));
            let mut right = 0.0_f32;
            for clipped in &output.shapes {
                let bounds = clipped.shape.visual_bounding_rect();
                if bounds.max.y < 100.0 {
                    right = right.max(bounds.max.x);
                }
            }
            assert!(
                right <= width + 0.5,
                "шапка обрезана справа при ширине {width} (busy={busy}): {right} > {width}"
            );
            assert!(
                right >= width - 24.0,
                "правый блок шапки не найден: {right}"
            );
        }
        app.smart_organizer.scanning = false;
    }

    #[test]
    fn header_drag_area_does_not_block_main_tab_clicks() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.last_sys_tab = AppTab::System;
        let raw = |events: Vec<egui::Event>, time: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1540.0, 900.0))),
            time: Some(time),
            events,
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw(Vec::new(), 0.5), |ctx| app.show_header(ctx));
        let tab_center = output
            .shapes
            .iter()
            .find_map(|clipped| {
                if let Shape::Text(text) = &clipped.shape {
                    if text.galley.text() == "ОЧИСТКА СИСТЕМЫ" && text.pos.y < 100.0 {
                        return Some(Rect::from_min_size(text.pos, text.galley.size()).center());
                    }
                }
                None
            })
            .expect("главная вкладка должна быть отрисована");
        let _ = ctx.run(
            raw(vec![egui::Event::PointerMoved(tab_center)], 0.6),
            |ctx| {
                app.show_header(ctx);
            },
        );
        let click = |pressed| egui::Event::PointerButton {
            pos: tab_center,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = ctx.run(raw(vec![click(true), click(false)], 0.7), |ctx| {
            app.show_header(ctx);
        });
        assert_eq!(app.active_tab, AppTab::System);
    }

    #[test]
    fn folder_dialog_root_uses_existing_drive_root_in_priority_order() {
        let dir = std::env::temp_dir().join(format!("vd_picker_root_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let expected = std::path::absolute(&dir)
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        let missing = dir.join("does-not-exist");

        assert_eq!(
            folder_dialog_root(std::slice::from_ref(&missing), Some(&dir), &[]),
            Some(expected.clone())
        );
        assert_eq!(
            folder_dialog_root(&[missing.clone(), dir.clone()], None, &[]),
            Some(expected.clone())
        );
        assert_eq!(
            folder_dialog_root(
                std::slice::from_ref(&missing),
                None,
                std::slice::from_ref(&dir),
            ),
            Some(expected.clone())
        );
        assert_eq!(folder_dialog_root(&[missing], None, &[]), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_video_sources_warn_instead_of_starting_scan() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.config.folders.clear();

        app.start_scan(&ctx);

        assert!(!app.scanning, "пустой список источников не запускает обход");
        assert!(app.scan_progress.is_none());
        let status = app.status.as_ref().expect("должно быть предупреждение");
        assert!(status.error);
        assert_eq!(
            status.text,
            "Выберите хотя бы один диск или папку в блоке „Источники“ слева"
        );
    }
}
