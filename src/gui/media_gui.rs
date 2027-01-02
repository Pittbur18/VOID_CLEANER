//! Вкладки «ФОТО» и «МУЗЫКА»: независимое состояние, настройки, инспектор,
//! сравнение 1:1, модальное ревью и безопасное удаление.

use super::video_gui::{fast_scan_mode_selector, show_scan_diagnostics_card};
use super::*;
use crate::cli::min_size_bytes;
use crate::duplicates::{HashStats, reclaimable_bytes_for_selection};
use crate::music::{self, MusicMeta, MusicOutcome};
use crate::photo::{self, PhotoMeta, PhotoOutcome};
use crate::scan::{ScanDiagnostics, scan_directory_with_exclusions_for_and_hidden};

const MEDIA_PREVIEW_WIDTH: u32 = 480;
const MEDIA_PREVIEW_HEIGHT: u32 = 320;
const MUSIC_PREVIEW_SIDE: u32 = 440;

/// Метаданные файла на вкладках «ФОТО» и «МУЗЫКА».
#[derive(Debug, Clone)]
pub(super) enum MediaMeta {
    Photo(PhotoMeta),
    Music(MusicMeta),
    Document,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum QualityKey {
    Photo(u64, u64),
    Music(u8, u32, u32, u64),
}

#[derive(Debug, Clone)]
pub(super) struct MediaFile {
    pub(super) info: FileInfo,
    pub(super) meta: Option<MediaMeta>,
}

impl MediaFile {
    fn quality_key(&self) -> Option<QualityKey> {
        match self.meta.as_ref()? {
            MediaMeta::Photo(meta) => {
                let key = meta.quality_key(self.info.size);
                Some(QualityKey::Photo(key.0, key.1))
            }
            MediaMeta::Music(meta) => {
                let key = meta.quality_key(self.info.size);
                Some(QualityKey::Music(key.0, key.1, key.2, key.3))
            }
            MediaMeta::Document => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct MediaGroup {
    pub(super) kind: GroupKind,
    pub(super) files: Vec<MediaFile>,
    pub(super) selected: HashSet<usize>,
    pub(super) oldest: usize,
    pub(super) newest: usize,
    pub(super) best_name: usize,
    pub(super) best_quality: Option<usize>,
    /// dHash-расстояние (бит) для фото или разница длительности (сек) для музыки.
    pub(super) max_distance: Option<f64>,
    potential_reclaim: u64,
}

impl MediaGroup {
    pub(super) fn from_files(
        kind: GroupKind,
        files: Vec<MediaFile>,
        max_distance: Option<f64>,
    ) -> Self {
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
                .filter_map(|(index, file)| file.quality_key().map(|key| (index, key)))
                .max_by(|(left_index, left_key), (right_index, right_key)| {
                    left_key
                        .cmp(right_key)
                        .then_with(|| right_index.cmp(left_index))
                })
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

#[derive(Debug, Clone)]
pub(super) struct MediaScanModel {
    pub(super) mode: SearchMode,
    pub(super) groups: Vec<MediaGroup>,
    pub(super) scanned: u64,
    pub(super) failed_analysis: usize,
    pub(super) analysis_errors: Vec<String>,
    pub(super) notice: Option<String>,
}

impl MediaScanModel {
    fn from_exact(
        _kind: MediaKind,
        groups: Vec<DuplicateGroup>,
        scan: ScanStats,
        notice: Option<String>,
    ) -> Self {
        let groups = groups
            .into_iter()
            .map(|group| {
                let files = group
                    .files
                    .into_iter()
                    .map(|info| MediaFile { info, meta: None })
                    .collect();
                MediaGroup::from_files(GroupKind::Exact, files, None)
            })
            .collect();
        Self {
            mode: SearchMode::Exact,
            groups,
            scanned: scan.scanned_videos,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice,
        }
    }

    fn from_photos(outcome: PhotoOutcome, scan: ScanStats) -> Self {
        let groups = outcome
            .groups
            .into_iter()
            .map(|group| {
                let max_distance = Some(f64::from(group.max_distance));
                let files = group
                    .files
                    .into_iter()
                    .map(|candidate| MediaFile {
                        info: candidate.file,
                        meta: Some(MediaMeta::Photo(candidate.meta)),
                    })
                    .collect();
                MediaGroup::from_files(GroupKind::Similar, files, max_distance)
            })
            .collect();
        Self {
            mode: SearchMode::Similar,
            groups,
            scanned: scan.scanned_videos,
            failed_analysis: outcome.failed,
            analysis_errors: outcome.errors,
            notice: None,
        }
    }

    fn from_music(outcome: MusicOutcome, scan: ScanStats) -> Self {
        let groups = outcome
            .groups
            .into_iter()
            .map(|group| {
                let max_distance = Some(group.max_distance);
                let files = group
                    .files
                    .into_iter()
                    .map(|candidate| MediaFile {
                        info: candidate.file,
                        meta: Some(MediaMeta::Music(candidate.meta)),
                    })
                    .collect();
                MediaGroup::from_files(GroupKind::Similar, files, max_distance)
            })
            .collect();
        Self {
            mode: SearchMode::Similar,
            groups,
            scanned: scan.scanned_videos,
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
        self.groups.iter().map(MediaGroup::selected_bytes).sum()
    }

    fn reclaimable_bytes(&self) -> u64 {
        self.groups.iter().map(MediaGroup::potential_reclaim).sum()
    }
}

fn media_group_matches_extension(group: &MediaGroup, extension: &str) -> bool {
    group.files.iter().any(|file| {
        file.info
            .path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(extension))
    })
}

#[derive(Debug, Clone)]
pub(super) struct MediaPreviewImage {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rgba: Vec<u8>,
    pub(super) meta: MediaMeta,
}

pub(super) enum MediaPreviewState {
    Loading,
    Ready {
        texture: egui::TextureHandle,
        meta: Option<MediaMeta>,
    },
    Failed(String),
}

pub(super) struct MediaPreviewJob {
    pub(super) kind: MediaKind,
    pub(super) path: PathBuf,
    pub(super) thumbnail: bool,
}

pub(super) struct MediaTabState {
    pub(super) kind: MediaKind,
    pub(super) config: TabConfig,
    pub(super) extensions_input: String,
    pub(super) extensions_error: Option<String>,
    pub(super) result: Option<MediaScanModel>,
    pub(super) scanning: bool,
    pub(super) scan_started: Option<f64>,
    pub(super) scan_progress: Option<Arc<Progress>>,
    pub(super) next_scan_id: u64,
    pub(super) active_scan_id: u64,
    pub(super) selected_file: Option<(usize, usize)>,
    pub(super) groups_shown: usize,
    pub(super) previews: HashMap<PathBuf, MediaPreviewState>,
    pub(super) thumbs: HashMap<PathBuf, MediaPreviewState>,
    pub(super) row_thumbs: RowThumbCache,
    pub(super) preview_queue: VecDeque<MediaPreviewJob>,
    pub(super) analysis_errors_open: bool,
    pub(super) review_open: bool,
    pub(super) compare_mode: bool,
    pub(super) review_finish: Option<ReviewFinishAnimation>,
    pub(super) pending_delete_report: Option<DeleteReport>,
    pub(super) freed_animation: Option<FreedAnimation>,
    pub(super) removal_choice: RemovalChoice,
    pub(super) deleting: bool,
    pub(super) delete_progress: Option<Arc<Progress>>,
    pub(super) status: Option<StatusMessage>,
    pub(super) last_delete_messages: Vec<String>,
    pub(super) charts: charts::ChartsState,
    pub(super) chart_group: Option<usize>,
    pub(super) chart_extension: Option<String>,
    pub(super) chart_scroll_to: Option<usize>,
}

impl MediaTabState {
    pub(super) fn new(kind: MediaKind, config: TabConfig) -> Self {
        Self {
            kind,
            extensions_input: config.extensions.join(", "),
            config,
            extensions_error: None,
            result: None,
            scanning: false,
            scan_started: None,
            scan_progress: None,
            next_scan_id: 0,
            active_scan_id: 0,
            selected_file: None,
            groups_shown: 40,
            previews: HashMap::new(),
            thumbs: HashMap::new(),
            row_thumbs: RowThumbCache::default(),
            preview_queue: VecDeque::new(),
            analysis_errors_open: false,
            review_open: false,
            compare_mode: true,
            review_finish: None,
            pending_delete_report: None,
            freed_animation: None,
            removal_choice: RemovalChoice::Trash,
            deleting: false,
            delete_progress: None,
            status: None,
            last_delete_messages: Vec::new(),
            charts: charts::ChartsState::default(),
            chart_group: None,
            chart_extension: None,
            chart_scroll_to: None,
        }
    }

    fn placeholder(kind: MediaKind) -> Self {
        Self::new(kind, TabConfig::default())
    }

    pub(super) fn is_animating(&self, now: f64) -> bool {
        self.scanning
            || self.deleting
            || self.review_finish.is_some()
            || self.freed_animation.is_some()
            || self
                .scan_started
                .is_some_and(|started| (now - started) < f64::from(SCAN_INTRO_SECONDS))
    }
}

impl VideoDupesApp {
    fn media_state_mut(&mut self, kind: MediaKind) -> Option<&mut MediaTabState> {
        match kind {
            MediaKind::Photo => Some(&mut self.photo_tab),
            MediaKind::Music => Some(&mut self.music_tab),
            MediaKind::Documents => Some(&mut self.docs_tab),
            MediaKind::Video => None,
        }
    }

    fn take_media_tab(&mut self, kind: MediaKind) -> MediaTabState {
        std::mem::replace(
            self.media_state_mut(kind)
                .expect("вкладка ФОТО/МУЗЫКА существует"),
            MediaTabState::placeholder(kind),
        )
    }

    /// Берёт состояние вкладки для отрисовки так, чтобы кнопка «ДИАГРАММЫ»,
    /// рисуемая внутри `CentralPanel` через `app`, работала с тем же
    /// `ChartsState`, а не с временной заглушкой. Заглушка получает реальный
    /// график, а сразу после отрисовки полосы подвкладок состояние
    /// возвращается в `state` через `std::mem::swap`.
    fn take_media_tab_for_render(&mut self, kind: MediaKind) -> MediaTabState {
        let slot = self
            .media_state_mut(kind)
            .expect("вкладка ФОТО/МУЗЫКА существует");
        let mut placeholder = MediaTabState::placeholder(kind);
        placeholder.charts = std::mem::take(&mut slot.charts);
        std::mem::replace(slot, placeholder)
    }

    fn put_media_tab(&mut self, state: MediaTabState) {
        let kind = state.kind;
        if let Some(slot) = self.media_state_mut(kind) {
            *slot = state;
        }
    }

    /// Запускает сканирование вкладки ФОТО/МУЗЫКА/ДОКУМЕНТЫ, беря её состояние
    /// из приложения. Используется только вне отрисовки вкладки — например,
    /// из отложенного запуска после ответа в предупреждении о скрытых файлах.
    fn start_media_scan_for_kind(&mut self, kind: MediaKind, ctx: &egui::Context) {
        let mut state = self.take_media_tab(kind);
        start_media_scan(self, &mut state, ctx);
        self.put_media_tab(state);
    }

    /// Запускает задания превью активных фото- и музыкальных вкладок в общем
    /// пуле (не более `PREVIEW_WORKERS` одновременных задач на всё окно).
    pub(super) fn pump_media_previews(&mut self, ctx: &egui::Context) {
        loop {
            if self.preview_in_flight >= PREVIEW_WORKERS {
                break;
            }
            let job = self
                .photo_tab
                .preview_queue
                .pop_front()
                .or_else(|| self.music_tab.preview_queue.pop_front());
            let Some(job) = job else {
                break;
            };
            self.preview_in_flight += 1;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = load_media_preview(job.kind, &job.path, job.thumbnail);
                let _ = tx.send(UiMessage::MediaPreviewReady {
                    tab: job.kind,
                    path: job.path,
                    thumbnail: job.thumbnail,
                    result,
                });
                ctx.request_repaint();
            });
        }
    }
}

fn parse_media_extensions(text: &str, kind: MediaKind) -> Result<Vec<String>, String> {
    let mut extensions = Vec::new();
    for raw in text
        .split(|character: char| character == ',' || character == ';' || character.is_whitespace())
    {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let extension = raw.trim_start_matches('.').to_ascii_lowercase();
        if !kind.supports_extension(&extension) {
            return Err(format!(
                "неподдерживаемое расширение «{raw}» для вкладки {}; доступны: {}",
                kind.label(),
                kind.extensions().join(", ")
            ));
        }
        if !extensions.iter().any(|known| known == &extension) {
            extensions.push(extension);
        }
    }
    Ok(extensions)
}

pub(super) fn normalize_media_config(config: &mut TabConfig, kind: MediaKind) {
    normalize_folders(&mut config.folders);
    if !config.min_size_kb.is_finite() || config.min_size_kb < 0.0 {
        config.min_size_kb = match kind {
            MediaKind::Music => 100.0,
            MediaKind::Documents => 1.0,
            _ => 10.0,
        };
    }
    if kind == MediaKind::Documents {
        // «Документы и архивы» работают только через точный конвейер BLAKE3.
        config.mode = SearchMode::Exact;
    }
    config.similarity_threshold = config.similarity_threshold.min(32);
    if !config.duration_tolerance_sec.is_finite() {
        config.duration_tolerance_sec = 2.0;
    }
    config.duration_tolerance_sec = config.duration_tolerance_sec.clamp(0.2, 5.0);
    config
        .extensions
        .retain(|extension| kind.supports_extension(extension));
}

fn set_media_status(state: &mut MediaTabState, text: impl Into<String>, error: bool) {
    state.status = Some(StatusMessage {
        text: text.into(),
        error,
    });
}

fn media_preview_size(kind: MediaKind, thumbnail: bool) -> (u32, u32) {
    if thumbnail {
        (THUMB_WIDTH, THUMB_HEIGHT)
    } else {
        match kind {
            MediaKind::Music => (MUSIC_PREVIEW_SIDE, MUSIC_PREVIEW_SIDE),
            _ => (MEDIA_PREVIEW_WIDTH, MEDIA_PREVIEW_HEIGHT),
        }
    }
}

fn load_media_preview(
    kind: MediaKind,
    path: &Path,
    thumbnail: bool,
) -> Result<MediaPreviewImage, String> {
    let (width, height) = media_preview_size(kind, thumbnail);
    match kind {
        MediaKind::Photo => {
            let preview = photo::load_photo_preview(path, width, height)?;
            Ok(MediaPreviewImage {
                width: preview.width,
                height: preview.height,
                rgba: preview.rgba,
                meta: MediaMeta::Photo(preview.meta),
            })
        }
        MediaKind::Music => {
            let preview = music::load_music_preview(path, width, height)?;
            Ok(MediaPreviewImage {
                width: preview.width,
                height: preview.height,
                rgba: preview.rgba,
                meta: MediaMeta::Music(preview.meta),
            })
        }
        MediaKind::Video => Err("видео использует отдельный конвейер превью".to_string()),
        MediaKind::Documents => Ok(document_placeholder(width, height)),
    }
}

/// Нейтральная тёмная карточка для документов, архивов и установщиков.
fn document_placeholder(width: u32, height: u32) -> MediaPreviewImage {
    let mut rgba = vec![0_u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            let red_bar = x < width / 9;
            let intensity = 14 + (x * 10 / width.max(1)) as u8;
            rgba[index] = if red_bar { 70 } else { intensity };
            rgba[index + 1] = if red_bar { 12 } else { intensity };
            rgba[index + 2] = if red_bar { 18 } else { intensity + 4 };
            rgba[index + 3] = 255;
        }
    }
    MediaPreviewImage {
        width,
        height,
        rgba,
        meta: MediaMeta::Document,
    }
}

fn ensure_media_preview(state: &mut MediaTabState, path: &Path, thumbnail: bool) {
    let target = if thumbnail {
        &mut state.thumbs
    } else {
        &mut state.previews
    };
    if target.contains_key(path) {
        return;
    }
    target.insert(path.to_path_buf(), MediaPreviewState::Loading);
    state.preview_queue.push_back(MediaPreviewJob {
        kind: state.kind,
        path: path.to_path_buf(),
        thumbnail,
    });
}

pub(super) fn handle_preview_ready(
    app: &mut VideoDupesApp,
    tab: MediaKind,
    path: PathBuf,
    thumbnail: bool,
    result: Result<MediaPreviewImage, String>,
    ctx: &egui::Context,
) {
    let Some(state) = app.media_state_mut(tab) else {
        return;
    };
    let preview = match result {
        Ok(image) => {
            let color_image = egui::ColorImage::from_rgba_unmultiplied(
                [image.width as usize, image.height as usize],
                &image.rgba,
            );
            let name = format!(
                "media-preview:{}:{}:{}",
                tab.cache_key(),
                thumbnail,
                path.display()
            );
            let texture = ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR);
            MediaPreviewState::Ready {
                texture,
                meta: Some(image.meta),
            }
        }
        Err(error) => MediaPreviewState::Failed(error),
    };
    let target = if thumbnail {
        &mut state.thumbs
    } else {
        &mut state.previews
    };
    if target.contains_key(&path) {
        target.insert(path, preview);
    }
    ctx.request_repaint();
}

fn accumulate_media_scan_stats(total: &mut ScanStats, part: ScanStats) {
    total.video_files_found += part.video_files_found;
    total.scanned_videos += part.scanned_videos;
    total.skipped_empty += part.skipped_empty;
    total.skipped_small += part.skipped_small;
    total.metadata_errors += part.metadata_errors;
    total.walk_errors += part.walk_errors;
    total.skipped_system_dirs += part.skipped_system_dirs;
}

#[allow(clippy::too_many_arguments)]
fn run_media_scan_worker(
    kind: MediaKind,
    roots: Vec<PathBuf>,
    exclusions: Vec<PathBuf>,
    extensions: Vec<String>,
    min_bytes: u64,
    include_hidden: bool,
    fast_scan_mode: bool,
    mode: SearchMode,
    threshold: u32,
    tolerance: f64,
    progress: &Progress,
) -> Result<MediaScanModel, String> {
    let allowed_extensions: Option<HashSet<String>> = if extensions.is_empty() {
        None
    } else {
        Some(extensions.iter().cloned().collect())
    };
    let supported: fn(&str) -> bool = match kind {
        MediaKind::Photo => photo::is_photo_extension,
        MediaKind::Music => music::is_music_extension,
        MediaKind::Video => crate::cli::is_supported_video_extension,
        MediaKind::Documents => crate::media::is_document_extension,
    };

    let mut all_files = Vec::new();
    let mut scan_stats = ScanStats::default();
    let mut diagnostics = ScanDiagnostics::default();
    let mut root_errors = Vec::new();
    let mut successful_roots = 0_usize;
    for folder in &roots {
        if progress.is_cancelled() {
            return Err("Операция отменена".into());
        }
        match scan_directory_with_exclusions_for_and_hidden(
            folder,
            allowed_extensions.as_ref(),
            min_bytes,
            &exclusions,
            include_hidden,
            progress,
            supported,
        ) {
            Ok(outcome) => {
                accumulate_media_scan_stats(&mut scan_stats, outcome.stats);
                diagnostics.accumulate(outcome.diagnostics);
                all_files.extend(outcome.files);
                successful_roots += 1;
            }
            Err(error) => root_errors.push(format!("{}: {error}", folder.display())),
        }
    }
    if progress.is_cancelled() {
        return Err("Операция отменена".into());
    }
    if successful_roots == 0 {
        return Err(root_errors.join("; "));
    }
    let mut notice = if root_errors.is_empty() {
        None
    } else {
        Some(format!(
            "Не удалось обойти часть целей: {}",
            root_errors.join(" | ")
        ))
    };

    if fast_scan_mode || mode == SearchMode::Exact {
        let mut hash_stats = HashStats::default();
        let groups = if fast_scan_mode {
            crate::duplicates::find_duplicate_groups_fast_with_progress(
                all_files,
                &mut hash_stats,
                progress,
            )
        } else {
            crate::duplicates::find_duplicate_groups_with_progress(
                all_files,
                &mut hash_stats,
                progress,
            )
        };
        if progress.is_cancelled() {
            return Err("Операция отменена".into());
        }
        if groups.is_empty() {
            let mut text = diagnostics.empty_result_message();
            if let Some(root_notice) = notice.take() {
                text.push(' ');
                text.push_str(&root_notice);
            }
            notice = Some(text);
        }
        return Ok(MediaScanModel::from_exact(kind, groups, scan_stats, notice));
    }

    match kind {
        MediaKind::Photo => {
            let outcome = photo::analyze_photos(all_files, progress, threshold);
            if progress.is_cancelled() {
                return Err("Операция отменена".into());
            }
            let mut model = MediaScanModel::from_photos(outcome, scan_stats);
            if model.groups.is_empty() {
                let mut text = diagnostics.empty_result_message();
                if let Some(root_notice) = notice.take() {
                    text.push(' ');
                    text.push_str(&root_notice);
                }
                model.notice = Some(text);
            } else {
                model.notice = notice.take();
            }
            Ok(model)
        }
        MediaKind::Music => {
            let outcome = music::analyze_music(all_files, progress, tolerance);
            if progress.is_cancelled() {
                return Err("Операция отменена".into());
            }
            let mut model = MediaScanModel::from_music(outcome, scan_stats);
            if model.groups.is_empty() {
                let mut text = diagnostics.empty_result_message();
                if let Some(root_notice) = notice.take() {
                    text.push(' ');
                    text.push_str(&root_notice);
                }
                model.notice = Some(text);
            } else {
                model.notice = notice.take();
            }
            Ok(model)
        }
        MediaKind::Video => Err("видео использует отдельный конвейер анализа".into()),
        MediaKind::Documents => Err("документы используют только точный конвейер BLAKE3".into()),
    }
}

/// Обрабатывает нажатие «ЗАПУСТИТЬ СКАНИРОВАНИЕ» на вкладке ФОТО/МУЗЫКА/
/// ДОКУМЕНТЫ. Состояние вкладки во время отрисовки изъято из `app`, поэтому
/// немедленный запуск обязан менять именно переданный `state`, а не слот
/// приложения (там в этот момент лежит заглушка). Отложенный запуск после
/// предупреждения о скрытых файлах, наоборот, выполняется вне отрисовки и
/// получает настоящее состояние через `start_media_scan_for_kind`.
fn request_media_scan(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    if app.pending_hidden_notice_scan.is_some() {
        return;
    }
    if state.config.include_hidden && !app.config.hidden_files_notice_acknowledged {
        let kind = state.kind;
        app.pending_hidden_notice_scan = Some(Box::new(move |app, ctx| {
            app.start_media_scan_for_kind(kind, ctx);
        }));
    } else {
        start_media_scan(app, state, ctx);
    }
}

fn start_media_scan(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    if state.scanning || state.deleting {
        return;
    }
    // Ручная папка важнее дисков: снимаем диски, чтобы normalize_folders
    // не «поглотил» выбранную папку родительским диском.
    if state
        .config
        .folders
        .iter()
        .any(|folder| !config::is_drive_root(folder))
    {
        state
            .config
            .folders
            .retain(|folder| !config::is_drive_root(folder));
    }
    normalize_media_config(&mut state.config, state.kind);
    if state.config.folders.is_empty() {
        set_media_status(
            state,
            "Выберите хотя бы один диск или папку в блоке „Источники“ слева",
            true,
        );
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if state.extensions_error.is_some() {
        set_media_status(
            state,
            "Исправьте список расширений перед сканированием.",
            true,
        );
        app.play_sound(SoundEvent::Warning);
        return;
    }
    match state.kind {
        MediaKind::Photo => app.config.photo = state.config.clone(),
        MediaKind::Music => app.config.music = state.config.clone(),
        MediaKind::Documents => app.config.documents = state.config.clone(),
        MediaKind::Video => {}
    }
    app.save_config_silently();
    state.next_scan_id = state.next_scan_id.saturating_add(1);
    state.active_scan_id = state.next_scan_id;
    let scan_id = state.active_scan_id;
    let now = ctx.input(|input| input.time);
    state.scanning = true;
    state.scan_started = (app.config.animations == AnimationMode::Full).then_some(now);
    if app.config.animations == AnimationMode::Full {
        app.tab_blade_started = Some(now);
        app.tab_cut_seed = fx::next_cut_seed();
    }
    state.review_open = false;
    state.review_finish = None;
    state.pending_delete_report = None;
    state.freed_animation = None;
    state.selected_file = None;
    state.groups_shown = 40;
    state.chart_group = None;
    state.chart_extension = None;
    state.chart_scroll_to = None;
    state.status = None;
    state.last_delete_messages.clear();
    state.previews.clear();
    state.thumbs.clear();
    state.preview_queue.clear();
    let progress = Arc::new(Progress::new(false));
    state.scan_progress = Some(progress.clone());

    let kind = state.kind;
    // В фоновый обход передаём источники именно этой вкладки (ФОТО, МУЗЫКА
    // или ДОКУМЕНТЫ): плитки дисков и добавленные папки из «Источников».
    let roots = effective_scan_roots(&state.config.folders);
    let exclusions = state.config.exclusions.clone();
    let extensions = state.config.extensions.clone();
    let min_bytes = min_size_bytes(state.config.min_size_kb / 1024.0);
    let include_hidden = state.config.include_hidden;
    let fast_scan_mode = app.config.fast_scan_mode;
    let mode = state.config.mode;
    let threshold = state.config.similarity_threshold;
    let tolerance = state.config.duration_tolerance_sec;
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome = run_media_scan_worker(
            kind,
            roots,
            exclusions,
            extensions,
            min_bytes,
            include_hidden,
            fast_scan_mode,
            mode,
            threshold,
            tolerance,
            &progress,
        );
        let cancelled = progress.is_cancelled();
        let _ = tx.send(UiMessage::MediaScanFinished {
            tab: kind,
            id: scan_id,
            outcome,
            cancelled,
        });
        ctx.request_repaint();
    });
}

pub(super) fn handle_scan_finished(
    app: &mut VideoDupesApp,
    tab: MediaKind,
    id: u64,
    outcome: Result<MediaScanModel, String>,
    cancelled: bool,
    ctx: &egui::Context,
) {
    let notify_toast = app.config.notifications_enabled;
    let Some(state) = app.media_state_mut(tab) else {
        return;
    };
    if id != state.active_scan_id {
        return;
    }
    state.scanning = false;
    state.scan_progress = None;
    let mut toast: Option<(&'static str, String)> = None;
    match outcome {
        Ok(model) => {
            let group_count = model.groups.len();
            let file_count = model.total_files();
            let reclaimable = model.reclaimable_bytes();
            let failed = model.failed_analysis;
            state.result = Some(model);
            state.selected_file = None;
            state.groups_shown = 40;
            state.chart_group = None;
            state.chart_extension = None;
            state.chart_scroll_to = None;
            state.review_open = false;
            if group_count == 0 {
                set_media_status(
                    state,
                    if failed > 0 {
                        format!(
                            "Подходящих групп не найдено; не удалось проанализировать файлов: {failed}."
                        )
                    } else {
                        "Дубликаты не найдены. Файлы не изменялись.".into()
                    },
                    failed > 0,
                );
            } else {
                set_media_status(
                    state,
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
            send_scan_notification(body, notify_toast);
            let title = match tab {
                MediaKind::Photo => "ПОИСК ФОТО ЗАВЕРШЁН",
                MediaKind::Music => "ПОИСК МУЗЫКИ ЗАВЕРШЁН",
                MediaKind::Documents => "ПОИСК ДОКУМЕНТОВ ЗАВЕРШЁН",
                MediaKind::Video => "ПОИСК ВИДЕО ЗАВЕРШЁН",
            };
            toast = Some((
                title,
                format!(
                    "Найдено: {group_count} групп · {}",
                    format_size(reclaimable)
                ),
            ));
            app.play_sound(SoundEvent::ScanComplete);
        }
        Err(error) => {
            if cancelled {
                set_media_status(state, "Сканирование отменено. Файлы не изменялись.", false);
            } else {
                set_media_status(state, format!("Ошибка сканирования: {error}"), true);
                app.play_sound(SoundEvent::Warning);
            }
        }
    }
    if let Some((title, body)) = toast {
        let target = match tab {
            MediaKind::Photo => AppTab::Photo,
            MediaKind::Music => AppTab::Music,
            MediaKind::Documents => AppTab::Documents,
            MediaKind::Video => AppTab::Video,
        };
        app.queue_scan_toast(ctx, target, title, body);
    }
    ctx.request_repaint();
}

fn selected_media_paths(state: &MediaTabState) -> Vec<PathBuf> {
    let Some(model) = state.result.as_ref() else {
        return Vec::new();
    };
    model
        .groups
        .iter()
        .flat_map(|group| {
            group
                .selected
                .iter()
                .filter_map(move |index| group.files.get(*index).map(|file| file.info.path.clone()))
        })
        .collect()
}

fn apply_media_preset(model: &mut MediaScanModel, preset: Preset) {
    for group in &mut model.groups {
        group.selected.clear();
        if matches!(preset, Preset::Clear) {
            continue;
        }
        let keeper = match preset {
            Preset::Oldest => group.oldest,
            Preset::Newest => group.newest,
            Preset::BestName => group.best_name,
            Preset::BestQuality => match group.best_quality {
                Some(index) => index,
                None => continue,
            },
            Preset::Clear => continue,
        };
        for index in 0..group.files.len() {
            if index != keeper {
                group.selected.insert(index);
            }
        }
    }
}

/// Общий безопасный исполнитель удаления для фото и музыки.
pub(super) fn run_media_delete_worker(
    groups: Vec<MediaGroup>,
    mode: RemovalMode,
    progress: &Progress,
) -> DeleteReport {
    let plans = groups
        .into_iter()
        .map(|group| {
            (
                group.files.into_iter().map(|file| file.info).collect(),
                group.selected,
            )
        })
        .collect();
    run_delete_plan(plans, mode, progress)
}

fn start_media_delete(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    let Some(model) = state.result.as_ref() else {
        return;
    };
    let total = model.selected_count();
    if total == 0 {
        state.review_open = false;
        set_media_status(state, "Не отмечено ни одного файла для удаления.", true);
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let groups = model.groups.clone();
    let total_bytes = model.selected_bytes();
    let choice = state.removal_choice;
    let kind = state.kind;
    let progress = Arc::new(Progress::new(false));
    progress.begin_stage(Stage::Removal, Some(total as u64), Some(total_bytes));
    state.delete_progress = Some(progress.clone());
    state.deleting = true;
    state.freed_animation = None;
    state.status = None;
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let report = run_media_delete_worker(groups, choice.as_mode(), &progress);
        let _ = tx.send(UiMessage::MediaDeleteFinished { tab: kind, report });
        ctx.request_repaint();
    });
}

fn finish_media_delete(
    state: &mut MediaTabState,
    report: DeleteReport,
    now: f64,
) -> Option<SoundEvent> {
    state.deleting = false;
    state.delete_progress = None;
    state.review_open = false;
    state.review_finish = None;
    state.pending_delete_report = None;
    state.selected_file = None;
    if let Some(model) = &mut state.result {
        let mut next_groups = Vec::new();
        for group in model.groups.drain(..) {
            let kind = group.kind;
            let max_distance = group.max_distance;
            let files: Vec<MediaFile> = group
                .files
                .into_iter()
                .filter(|file| !report.removed.contains(&file.info.path))
                .collect();
            if files.len() >= 2 {
                next_groups.push(MediaGroup::from_files(kind, files, max_distance));
            }
        }
        model.groups = next_groups;
        model.notice = Some(format!(
            "После удаления осталось групп: {}. Выделение сброшено — проверьте оставшиеся файлы.",
            model.groups.len()
        ));
    }
    let stats = report.stats;
    let reclaimed = stats.trashed_bytes.saturating_add(stats.freed_bytes);
    if reclaimed > 0 {
        state.freed_animation = Some(FreedAnimation {
            started: now,
            bytes: reclaimed,
            files: stats.deleted_files,
            trashed_bytes: stats.trashed_bytes,
            freed_bytes: stats.freed_bytes,
        });
    }
    let mut text = format!(
        "Удалено: {} (в корзину: {}, безвозвратно: {}); ошибок: {}; пропущено групп: {}.",
        stats.deleted_files,
        stats.trashed_files,
        stats.permanently_deleted_files,
        stats.failed_deletions,
        stats.skipped_groups
    );
    if !report.messages.is_empty() {
        text.push_str(" Первое сообщение: ");
        text.push_str(&report.messages[0]);
    }
    let error = stats.failed_deletions > 0 || stats.skipped_groups > 0;
    state.last_delete_messages = report.messages;
    set_media_status(state, text, error);
    Some(if error || stats.deleted_files == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    })
}

pub(super) fn handle_delete_finished(
    app: &mut VideoDupesApp,
    tab: MediaKind,
    report: DeleteReport,
    now: f64,
) {
    let Some(state) = app.media_state_mut(tab) else {
        return;
    };
    let sound = if state.review_finish.is_some() {
        state.pending_delete_report = Some(report);
        None
    } else {
        finish_media_delete(state, report, now)
    };
    if let Some(event) = sound {
        app.play_sound(event);
    }
}

fn advance_media_animations(state: &mut MediaTabState, now: f64) -> Option<SoundEvent> {
    let mut sound = None;
    if let Some(animation) = state.review_finish {
        if (now - animation.started) >= f64::from(REVIEW_FINISH_SECONDS) {
            state.review_finish = None;
            state.review_open = false;
            if let Some(report) = state.pending_delete_report.take() {
                sound = finish_media_delete(state, report, now);
            }
        }
    }
    if let Some(animation) = state.freed_animation {
        if (now - animation.started) >= f64::from(FREED_BANNER_SECONDS) {
            state.freed_animation = None;
        }
    }
    sound
}

/// Та же геометрическая вкладка, но с произвольной подписью (для «СИСТЕМА»).
pub(super) fn tab_button_label(
    ui: &mut Ui,
    label: &str,
    active: bool,
    hover_text: &str,
) -> egui::Response {
    // Длинные подписи (например, «СОРТИРОВКА») не должны наезжать на ромб:
    // ширину вкладки считаем по фактической ширине текста, оставляя
    // одинаковый отступ от векторного ромба слева.
    let text_width = ui.fonts(|fonts| {
        fonts
            .layout_no_wrap(label.to_owned(), FontId::proportional(14.5), Color32::WHITE)
            .size()
            .x
    });
    let width = 112.0_f32.max(text_width + 46.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, 38.0), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    let skew = 8.0;
    let points = vec![
        pos2(rect.left() + skew, rect.top()),
        pos2(rect.right(), rect.top()),
        pos2(rect.right() - skew, rect.bottom()),
        pos2(rect.left(), rect.bottom()),
    ];
    let fill = if active {
        Color32::from_rgb(44, 15, 19)
    } else if hovered {
        CARD_ALT
    } else {
        BG
    };
    let stroke_color = if active {
        ACCENT_BRIGHT
    } else if hovered {
        ACCENT
    } else {
        BORDER
    };
    painter.add(Shape::convex_polygon(
        points,
        fill,
        Stroke::new(1.0_f32, stroke_color),
    ));
    if active {
        painter.line_segment(
            [
                pos2(rect.left() + skew, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom() - 2.0),
            ],
            Stroke::new(2.0_f32, ACCENT_BRIGHT),
        );
    }
    let diamond_x = rect.left() + 24.0;
    let diamond_y = rect.center().y - 1.0;
    let color = if active {
        ACCENT_BRIGHT
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    painter.line_segment(
        [
            pos2(diamond_x - 4.0, diamond_y),
            pos2(diamond_x, diamond_y - 4.0),
        ],
        Stroke::new(1.2_f32, color),
    );
    painter.line_segment(
        [
            pos2(diamond_x, diamond_y - 4.0),
            pos2(diamond_x + 4.0, diamond_y),
        ],
        Stroke::new(1.2_f32, color),
    );
    painter.line_segment(
        [
            pos2(diamond_x + 4.0, diamond_y),
            pos2(diamond_x, diamond_y + 4.0),
        ],
        Stroke::new(1.2_f32, color),
    );
    painter.line_segment(
        [
            pos2(diamond_x, diamond_y + 4.0),
            pos2(diamond_x - 4.0, diamond_y),
        ],
        Stroke::new(1.2_f32, color),
    );
    painter.text(
        pos2(rect.center().x + 11.0, rect.center().y - 1.0),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(14.5),
        if active { WHITE } else { TEXT },
    );
    response.on_hover_text(hover_text)
}

/// Рисует активную фото- или музыкальную вкладку целиком. Состояние временно
/// извлекается из приложения, чтобы UI-замыкания могли свободно менять
/// выделение и модель, а затем возвращается на место без потери кэша.
pub(super) fn show_media_workspace(app: &mut VideoDupesApp, ctx: &egui::Context, kind: MediaKind) {
    let mut state = app.take_media_tab_for_render(kind);
    let full_animations = app.config.animations == AnimationMode::Full;
    let scan_glints = app.config.animations != AnimationMode::Off;
    if !full_animations {
        state.scan_started = None;
        state.freed_animation = None;
    }
    show_media_settings(app, &mut state, ctx);
    show_media_inspector(app, &mut state, ctx);
    show_media_center(app, &mut state, ctx, full_animations, scan_glints);
    show_media_bottom(app, &mut state, ctx);
    let now = ctx.input(|input| input.time);
    show_media_review(app, &mut state, ctx);
    let delete_sound = advance_media_animations(&mut state, now);
    if !state.preview_queue.is_empty() || app.preview_in_flight > 0 {
        ctx.request_repaint();
    }
    if state.is_animating(now) {
        ctx.request_repaint();
    }
    app.put_media_tab(state);
    if let Some(event) = delete_sound {
        app.play_sound(event);
    }
}

fn show_media_settings(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    let mut scan_clicked = false;
    let mut cancel_clicked = false;
    let kind = state.kind;
    let scanning = state.scanning;
    let deleting = state.deleting;
    let cancelled = state
        .scan_progress
        .as_ref()
        .is_some_and(|progress| progress.is_cancelled());
    // Пустой список источников не блокирует кнопку: по нажатию
    // start_media_scan покажет предупреждение и не запустит обход.
    let can_scan = !scanning && !deleting && state.extensions_error.is_none();
    let (label, enabled) = if scanning {
        if cancelled {
            ("ОСТАНОВКА СКАНИРОВАНИЯ…", false)
        } else {
            ("■ ОТМЕНИТЬ СКАНИРОВАНИЕ", true)
        }
    } else if deleting {
        ("ВЫПОЛНЯЕТСЯ УДАЛЕНИЕ…", false)
    } else {
        ("⚔ ЗАПУСТИТЬ СКАНИРОВАНИЕ", can_scan)
    };
    let subtitle = format!("{}  //  ИСТОЧНИКИ · ФИЛЬТРЫ · АЛГОРИТМ", kind.label());
    egui::SidePanel::left(format!("md_settings_{}", kind.cache_key()))
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            settings_shell(
                ui,
                "КОНФИГУРАЦИЯ",
                &subtitle,
                &format!("md_settings_scroll_{}", kind.cache_key()),
                |ui| {
                    if fast_scan_mode_selector(ui, &mut app.config.fast_scan_mode) {
                        app.config_dirty = true;
                        app.save_config_silently();
                    }
                    config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
                        let drives = app.drives.clone();
                        let salt = format!("md_drive_chips_{}", kind.cache_key());
                        if source_picker_block(
                            ui,
                            &salt,
                            &drives,
                            &mut state.config.folders,
                            &format!("Выберите папку для вкладки {}", kind.label()),
                            true,
                            &mut app.last_clicked_drive,
                        ) {
                            app.config_dirty = true;
                        }
                    });

                    let exclusions_count = state.config.exclusions.len();
                    config_accordion_icon(
                        ui,
                        Some(CardIcon::Exclusions),
                        &format!("ИСКЛЮЧЕНИЯ ({exclusions_count})"),
                        &format!("md_exclusions_{}", kind.cache_key()),
                        true,
                        |ui| {
                            let exclusions = state.config.exclusions.clone();
                            let mut remove_exclusion: Option<usize> = None;
                            if exclusions.is_empty() {
                                ui.label(
                                    RichText::new("Каталоги не исключены")
                                        .size(12.0)
                                        .color(MUTED),
                                );
                            } else {
                                egui::ScrollArea::vertical()
                                    .id_salt(format!("md_exclusions_scroll_{}", kind.cache_key()))
                                    .max_height(100.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                                        for (index, exclusion) in exclusions.iter().enumerate() {
                                            if path_row(
                                                ui,
                                                ("md_exclusion", index),
                                                exclusion,
                                                "Убрать из исключений",
                                            ) {
                                                remove_exclusion = Some(index);
                                            }
                                        }
                                    });
                            }
                            if let Some(index) = remove_exclusion {
                                if index < state.config.exclusions.len() {
                                    state.config.exclusions.remove(index);
                                    app.config_dirty = true;
                                }
                            }
                            if soft_add_button(ui, "ИСКЛЮЧИТЬ ПАПКУ", true).clicked() {
                                if let Some(folder) = pick_folder_for_drive(
                                    "Выберите папку-исключение",
                                    state.config.folders.as_slice(),
                                    app.last_clicked_drive.as_deref(),
                                    state.config.exclusions.as_slice(),
                                ) {
                                    if !state
                                        .config
                                        .exclusions
                                        .iter()
                                        .any(|item| same_path(item, &folder))
                                    {
                                        state.config.exclusions.push(folder);
                                        app.config_dirty = true;
                                    }
                                }
                            }
                        },
                    );

                    config_card_icon(ui, Some(CardIcon::Filters), "РЕЖИМ И ФИЛЬТРЫ", |ui| {
                        let previous_mode = state.config.mode;
                        mode_choice(
                            ui,
                            &mut state.config.mode,
                            SearchMode::Exact,
                            "ТОЧНЫЕ ДУБЛИКАТЫ",
                            "BLAKE3 · размер → начало + конец → полный хеш",
                        );
                        match kind {
                            MediaKind::Photo => mode_choice(
                                ui,
                                &mut state.config.mode,
                                SearchMode::Similar,
                                "ПОХОЖИЕ ФОТО",
                                "dHash 64 бита · ресайзы, пережатия, PNG ↔ JPG",
                            ),
                            MediaKind::Music => mode_choice(
                                ui,
                                &mut state.config.mode,
                                SearchMode::Similar,
                                "ПОХОЖИЕ ТРЕКИ",
                                "Lofty · Artist + Title или имя файла + длительность",
                            ),
                            MediaKind::Video | MediaKind::Documents => {}
                        }
                        if state.config.mode != previous_mode {
                            app.config_dirty = true;
                        }
                        if state.config.mode == SearchMode::Similar {
                            match kind {
                                MediaKind::Photo => {
                                    let mut threshold =
                                        state.config.similarity_threshold as f32;
                                    if tactical_slider(
                                        ui,
                                        "ПОРОГ ХЭММИНГА dHash, БИТ",
                                        &mut threshold,
                                        0.0..=32.0,
                                        1.0,
                                        true,
                                        "бит",
                                        "Фото попадают в одну группу, если расстояние dHash не больше порога.\nВстроенное декодирование image + Windows Shell (HEIC/AVIF); внешние утилиты не требуются",
                                    ) {
                                        state.config.similarity_threshold =
                                            threshold.round().clamp(0.0, 32.0) as u32;
                                        app.config_dirty = true;
                                    }
                                }
                                MediaKind::Music => {
                                    let mut tolerance =
                                        state.config.duration_tolerance_sec as f32;
                                    if tactical_slider(
                                        ui,
                                        "ДОПУСК ДЛИТЕЛЬНОСТИ, СЕК",
                                        &mut tolerance,
                                        0.2..=5.0,
                                        0.1,
                                        false,
                                        "сек",
                                        "Разница длительности между версиями одного трека.\nLofty: теги, длительность, битрейт, обложки; ffmpeg не требуется",
                                    ) {
                                        state.config.duration_tolerance_sec =
                                            (tolerance as f64 * 10.0).round() / 10.0;
                                        app.config_dirty = true;
                                    }
                                }
                                MediaKind::Video | MediaKind::Documents => {}
                            }
                        }

                        ui.add_space(3.0);
                        let mut fields_changed = false;
                        filter_field_label(ui, "МИН. РАЗМЕР", |ui| {
                            if ui
                                .add_sized(
                                    [148.0, 24.0],
                                    egui::DragValue::new(&mut state.config.min_size_kb)
                                        .speed(1.0)
                                        .range(0.0..=1_000_000.0)
                                        .suffix(" КБ"),
                                )
                                .changed()
                            {
                                fields_changed = true;
                            }
                        });
                        let min_presets: &[(&str, f64)] = match kind {
                            MediaKind::Photo => &PHOTO_MIN_PRESETS,
                            MediaKind::Music => &MUSIC_MIN_PRESETS,
                            MediaKind::Documents => &DOCUMENTS_MIN_PRESETS,
                            MediaKind::Video => &[],
                        };
                        if min_size_chips(ui, &mut state.config.min_size_kb, min_presets) {
                            fields_changed = true;
                        }
                        filter_field_label(ui, "РАСШИРЕНИЯ", |ui| {
                            let hint = match kind {
                                MediaKind::Photo => "jpg, png, webp, heic",
                                MediaKind::Music => "mp3, flac, wav, m4a",
                                MediaKind::Documents => "pdf, docx, zip, exe",
                                MediaKind::Video => "",
                            };
                            let response = ui.add_sized(
                                [148.0, 24.0],
                                egui::TextEdit::singleline(&mut state.extensions_input)
                                    .hint_text(hint),
                            );
                            if response.changed() {
                                match parse_media_extensions(&state.extensions_input, kind) {
                                    Ok(extensions) => {
                                        state.config.extensions = extensions;
                                        state.extensions_error = None;
                                        fields_changed = true;
                                    }
                                    Err(error) => state.extensions_error = Some(error),
                                }
                            }
                        });
                        let format_presets: &[(&str, &'static str, &'static [&'static str])] =
                            match kind {
                                MediaKind::Photo => &PHOTO_FORMAT_PRESETS,
                                MediaKind::Music => &MUSIC_FORMAT_PRESETS,
                                MediaKind::Documents => &DOCUMENTS_FORMAT_PRESETS,
                                MediaKind::Video => &[],
                            };
                        if let Some(text) =
                            extension_chips(ui, &state.config.extensions, format_presets)
                        {
                            state.extensions_input = text.to_string();
                            state.config.extensions = text
                                .split(',')
                                .map(str::trim)
                                .filter(|item| !item.is_empty())
                                .map(str::to_string)
                                .collect();
                            state.extensions_error = None;
                            fields_changed = true;
                        }
                        if fields_changed {
                            app.config_dirty = true;
                        }
                        ui.label(
                            RichText::new("Через запятую; пусто — все поддерживаемые форматы")
                                .size(11.5)
                                .color(Color32::from_rgb(112, 112, 128)),
                        );
                        if let Some(error) = &state.extensions_error {
                            ui.label(RichText::new(error).size(12.0).color(ACCENT_BRIGHT));
                        }
                        ui.add_space(2.0);
                        if tactical_checkbox(
                            ui,
                            &mut app.config.notifications_enabled,
                            "Уведомление Windows (Toast)",
                        )
                        .changed()
                        {
                            app.config_dirty = true;
                        }
                        if tactical_checkbox(
                            ui,
                            &mut app.config.sound_enabled,
                            "Звуковой сигнал по завершении",
                        )
                        .changed()
                        {
                            app.config_dirty = true;
                        }
                        if tactical_checkbox(
                            ui,
                            &mut state.config.include_hidden,
                            "Искать скрытые и READ-ONLY файлы",
                        )
                        .on_hover_text(
                            "Включать файлы и папки с атрибутами „Скрытый“ и „Только для чтения“ (кроме корзины и системных каталогов Windows)",
                        )
                        .changed()
                        {
                            app.config_dirty = true;
                        }
                    });
                    if let Some(error) = &app.config_error {
                        ui.label(RichText::new(error).size(12.8).color(ACCENT_BRIGHT));
                    }
                },
                |ui| {
                    if cut_button_full(ui, label, ACCENT, WHITE, true, enabled).clicked() {
                        if scanning {
                            cancel_clicked = true;
                        } else {
                            scan_clicked = true;
                        }
                    }
                },
            );
        });
    if scan_clicked {
        request_media_scan(app, state, ctx);
    }
    if cancel_clicked {
        if let Some(progress) = &state.scan_progress {
            progress.cancel();
            set_media_status(state, "Отмена сканирования…", false);
        }
    }
}
fn media_mode_label(kind: MediaKind, mode: SearchMode) -> &'static str {
    match (kind, mode) {
        (_, SearchMode::Exact) => "BLAKE3 / EXACT",
        (MediaKind::Photo, SearchMode::Similar) => "dHash / SIMILAR",
        (MediaKind::Music, SearchMode::Similar) => "META + DURATION / SIMILAR",
        (MediaKind::Video, SearchMode::Similar) => "dHash / SIMILAR",
        (MediaKind::Documents, SearchMode::Similar) => "BLAKE3 / EXACT",
    }
}

fn media_charts_title(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Video => "ВИДЕО",
        MediaKind::Photo => "ФОТО",
        MediaKind::Music => "МУЗЫКА",
        MediaKind::Documents => "ДОКУМЕНТЫ",
    }
}

/// Переносит состояние диаграмм, изменённое кнопкой в верхней полосе
/// (`app.<вкладка>.charts` — временная заглушка), в реально отрисовываемое
/// состояние вкладки. Без этого клик по «ДИАГРАММЫ» терялся при `put_media_tab`.
fn sync_media_charts(app: &mut VideoDupesApp, state: &mut MediaTabState) {
    if let Some(slot) = app.media_state_mut(state.kind) {
        std::mem::swap(&mut state.charts, &mut slot.charts);
    }
}

fn media_algorithm_label(kind: MediaKind, mode: SearchMode) -> &'static str {
    match (kind, mode) {
        (_, SearchMode::Exact) => "BLAKE3",
        (MediaKind::Photo, SearchMode::Similar) => "dHash",
        (MediaKind::Music, SearchMode::Similar) => "Lofty",
        (MediaKind::Video, SearchMode::Similar) => "dHash",
        (MediaKind::Documents, SearchMode::Similar) => "BLAKE3",
    }
}

fn show_media_center(
    app: &mut VideoDupesApp,
    state: &mut MediaTabState,
    ctx: &egui::Context,
    full_animations: bool,
    scan_glints: bool,
) {
    if state.deleting {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin {
                left: 18,
                right: 18,
                top: 0,
                bottom: 18,
            }))
            .show(ctx, |ui| {
                render_center_subtab_bar(app, ui, ctx);
                sync_media_charts(app, state);
                workspace_header(ui, "УДАЛЕНИЕ // ВЫПОЛНЯЕТСЯ", "", None, false);
                show_media_removal_ui(state, ui);
            });
        return;
    }
    if state.scanning {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin {
                left: 18,
                right: 18,
                top: 0,
                bottom: 18,
            }))
            .show(ctx, |ui| {
                render_center_subtab_bar(app, ui, ctx);
                sync_media_charts(app, state);
                workspace_header(ui, "СКАНИРОВАНИЕ // ИДЁТ ОБРАБОТКА", "", None, false);
                show_media_scanning_ui(state, ui, full_animations, scan_glints);
            });
        return;
    }
    if state.result.is_none() {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin {
                left: 18,
                right: 18,
                top: 0,
                bottom: 18,
            }))
            .show(ctx, |ui| {
                render_center_subtab_bar(app, ui, ctx);
                sync_media_charts(app, state);
                workspace_header(
                    ui,
                    "ОЖИДАНИЕ ЗАПУСКА // ВЫБЕРИТЕ ИСТОЧНИКИ СЛЕВА",
                    "",
                    None,
                    false,
                );
                if full_animations {
                    let now = ui.input(|input| input.time) as f32;
                    fx::paint_ambient_workspace(ui.painter(), ui.max_rect(), now);
                }
                let chart_now = ui.input(|input| input.time);
                let charts_visible = state.charts.factor(chart_now, full_animations) > 0.002;
                reserve_idle_charts_slot(ui, charts_visible, media_charts_title(state.kind));
                let custom_folders = custom_source_folders(&state.config.folders);
                if custom_folders.is_empty() {
                    show_media_empty_state(
                        ui,
                        state.kind,
                        false,
                        None,
                        app.steps_guide_anim_start,
                        app.config.animations == AnimationMode::Full,
                    );
                } else {
                    render_selected_folders_showcase(ui, &custom_folders, &mut app.folder_showcase);
                }
            });
        return;
    }

    let mut model = state.result.take().expect("результат проверен выше");
    let mut new_inspector = state.selected_file;
    let mut groups_shown = state.groups_shown;
    let mut chosen_preset: Option<Preset> = None;
    let delete_messages = state.last_delete_messages.clone();
    let freed_animation = state.freed_animation;
    let mut analysis_errors_open = state.analysis_errors_open;
    let kind = state.kind;
    let mut chart_group = state.chart_group;
    let mut chart_extension = state.chart_extension.clone();
    let mut chart_scroll_to = state.chart_scroll_to;
    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 18,
            right: 18,
            top: 0,
            bottom: 16,
        }))
        .show(ctx, |ui| {
            render_center_subtab_bar(app, ui, ctx);
            sync_media_charts(app, state);
            if let Some(animation) = freed_animation {
                let now = ui.input(|input| input.time);
                draw_freed_banner(ui, &animation, now);
                ui.add_space(8.0);
            }
            if model.groups.is_empty() {
                workspace_header(ui, "ДУБЛИКАТЫ НЕ НАЙДЕНЫ", "", None, false);
                let chart_now = ui.input(|input| input.time);
                let charts_visible = state.charts.factor(chart_now, full_animations) > 0.002;
                reserve_idle_charts_slot(ui, charts_visible, media_charts_title(kind));
                show_media_empty_state(
                    ui,
                    kind,
                    true,
                    model.notice.as_deref(),
                    app.steps_guide_anim_start,
                    app.config.animations == AnimationMode::Full,
                );
                analysis_error_banner(
                    ui,
                    model.failed_analysis,
                    &model.analysis_errors,
                    &mut analysis_errors_open,
                );
                return;
            }

            workspace_header(
                ui,
                &format!("НАЙДЕНО ГРУПП: {}", model.groups.len()),
                &format!(
                    "//  {}: {}  //  ФАЙЛОВ: {}  //  ПОТЕНЦИАЛ: {}",
                    kind.scanned_label(),
                    model.scanned,
                    model.total_files(),
                    format_size(model.reclaimable_bytes())
                ),
                Some(media_mode_label(kind, model.mode)),
                true,
            );
            if let Some(notice) = &model.notice {
                ui.label(RichText::new(notice).size(13.5).color(MUTED));
            }
            analysis_error_banner(
                ui,
                model.failed_analysis,
                &model.analysis_errors,
                &mut analysis_errors_open,
            );
            for message in delete_messages.iter().take(3) {
                ui.add(
                    egui::Label::new(RichText::new(message).size(12.8).color(ACCENT_BRIGHT)).wrap(),
                );
            }
            if delete_messages.len() > 3 {
                ui.label(
                    RichText::new(format!(
                        "… и ещё {} сообщений удаления.",
                        delete_messages.len() - 3
                    ))
                    .size(12.8)
                    .color(MUTED),
                );
            }
            let total_bytes: u64 = model.groups.iter().map(MediaGroup::total_bytes).sum();
            let reclaimable_bytes: u64 =
                model.groups.iter().map(MediaGroup::potential_reclaim).sum();
            let mut top_groups: Vec<charts::DuplicateGroupBar> = model
                .groups
                .iter()
                .enumerate()
                .map(|(index, group)| charts::DuplicateGroupBar {
                    original_index: index,
                    number: index + 1,
                    total_bytes: group.total_bytes(),
                    reclaim_bytes: group.potential_reclaim(),
                    files: group.files.len(),
                })
                .collect();
            top_groups.sort_by(|left, right| {
                right
                    .total_bytes
                    .cmp(&left.total_bytes)
                    .then_with(|| left.original_index.cmp(&right.original_index))
            });
            top_groups.truncate(6);
            let extension_files: Vec<(String, u64)> = model
                .groups
                .iter()
                .flat_map(|group| group.files.iter())
                .map(|file| {
                    (
                        file.info
                            .path
                            .extension()
                            .and_then(|extension| extension.to_str())
                            .unwrap_or_default()
                            .to_string(),
                        file.info.size,
                    )
                })
                .collect();
            let chart_data = charts::DuplicateChartData {
                total_bytes,
                originals_bytes: total_bytes.saturating_sub(reclaimable_bytes),
                reclaimable_bytes,
                original_files: model.groups.len(),
                duplicate_files: model.total_files().saturating_sub(model.groups.len()),
                top_groups,
                extensions: charts::extension_totals(
                    extension_files
                        .iter()
                        .map(|(extension, bytes)| (extension.as_str(), *bytes)),
                ),
            };
            let chart_now = ui.input(|input| input.time);
            let chart_visible = state.charts.factor(chart_now, full_animations) > 0.002;
            if let Some(action) = charts::duplicate_panel(
                ui,
                &state.charts,
                chart_now,
                full_animations,
                &chart_data,
                chart_group,
                chart_extension.as_deref(),
            ) {
                match action {
                    charts::DuplicateChartAction::SelectHeaviestGroup => {
                        if let Some(group) = chart_data.top_groups.first() {
                            chart_group = Some(group.original_index);
                            chart_scroll_to = Some(group.original_index);
                            chart_extension = None;
                            groups_shown = groups_shown.max(group.original_index.saturating_add(1));
                        }
                    }
                    charts::DuplicateChartAction::ClearFilters => {
                        chart_group = None;
                        chart_scroll_to = None;
                        chart_extension = None;
                    }
                    charts::DuplicateChartAction::ToggleGroup(index) => {
                        if chart_group == Some(index) {
                            chart_group = None;
                            chart_scroll_to = None;
                        } else {
                            chart_group = Some(index);
                            chart_scroll_to = Some(index);
                            chart_extension = None;
                            groups_shown = groups_shown.max(index.saturating_add(1));
                        }
                    }
                    charts::DuplicateChartAction::ToggleExtension(extension) => {
                        if chart_extension.as_deref() == Some(extension.as_str()) {
                            chart_extension = None;
                        } else {
                            chart_extension = Some(extension);
                            chart_group = None;
                            chart_scroll_to = None;
                            groups_shown = 40;
                        }
                    }
                }
            }
            if chart_visible {
                ui.add_space(7.0);
            }
            if let Some(extension) = chart_extension.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("ФИЛЬТР ФОРМАТА: .{extension}"))
                            .size(12.0)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                    if outline_button(ui, "× СБРОС").clicked() {
                        chart_extension = None;
                        groups_shown = 40;
                    }
                });
                ui.add_space(4.0);
            }
            ui.add_space(7.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("БЫСТРЫЕ ПРЕСЕТЫ:").size(12.8).color(MUTED));
                if outline_button(ui, "ОСТАВИТЬ СТАРЕЙШИЕ").clicked() {
                    chosen_preset = Some(Preset::Oldest);
                }
                if outline_button(ui, "ОСТАВИТЬ НОВЕЙШИЕ").clicked() {
                    chosen_preset = Some(Preset::Newest);
                }
                if outline_button(ui, "ОСТАВИТЬ ЛУЧШЕЕ ИМЯ").clicked() {
                    chosen_preset = Some(Preset::BestName);
                }
                if model.mode == SearchMode::Similar
                    && outline_button(ui, "ОСТАВИТЬ ЛУЧШЕЕ КАЧЕСТВО").clicked()
                {
                    chosen_preset = Some(Preset::BestQuality);
                }
                if outline_button(ui, "СНЯТЬ ВЫДЕЛЕНИЕ").clicked() {
                    chosen_preset = Some(Preset::Clear);
                }
            });
            ui.add_space(5.0);
            draw_hrule(ui);
            ui.add_space(6.0);

            let visible_groups: Vec<usize> = model
                .groups
                .iter()
                .enumerate()
                .filter(|(_, group)| {
                    chart_extension
                        .as_ref()
                        .is_none_or(|extension| media_group_matches_extension(group, extension))
                })
                .map(|(index, _)| index)
                .collect();
            let mut chart_scroll_done = false;
            egui::ScrollArea::vertical()
                .id_salt(format!("md_groups_scroll_{}", kind.cache_key()))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let total = visible_groups.len();
                    let limit = groups_shown.min(total);
                    for group_index in visible_groups.iter().copied().take(limit) {
                        let group = &mut model.groups[group_index];
                        let card_rect = draw_media_group_card(
                            ui,
                            kind,
                            group_index,
                            group,
                            &mut state.row_thumbs,
                            new_inspector,
                            &mut new_inspector,
                            chart_group == Some(group_index),
                        );
                        if chart_scroll_to == Some(group_index) {
                            ui.scroll_to_rect(card_rect, Some(Align::TOP));
                            chart_scroll_done = true;
                        }
                        ui.add_space(10.0);
                    }
                    if limit < total {
                        ui.vertical_centered(|ui| {
                            if outline_button(
                                ui,
                                &format!("ПОКАЗАТЬ ЕЩЁ {}/{} ГРУПП", limit, total),
                            )
                            .clicked()
                            {
                                groups_shown = (limit + 40).min(total);
                            }
                        });
                        ui.add_space(12.0);
                    }
                });
            if chart_scroll_done {
                chart_scroll_to = None;
            }
        });
    state.groups_shown = groups_shown;
    state.result = Some(model);
    state.chart_group = chart_group;
    state.chart_extension = chart_extension;
    state.chart_scroll_to = chart_scroll_to;
    state.analysis_errors_open = analysis_errors_open;
    if let Some(preset) = chosen_preset {
        if let Some(model) = state.result.as_mut() {
            apply_media_preset(model, preset);
        }
    }
    state.selected_file = new_inspector;
    if let Some((group_index, file_index)) = state.selected_file {
        let path = state
            .result
            .as_ref()
            .and_then(|model| model.groups.get(group_index))
            .and_then(|group| group.files.get(file_index))
            .map(|file| file.info.path.clone());
        if let Some(path) = path {
            ensure_media_preview(state, &path, false);
        }
    }
}

fn show_media_scanning_ui(state: &mut MediaTabState, ui: &mut Ui, animated: bool, glints: bool) {
    let now = ui.input(|input| input.time);
    let time = if glints { now as f32 } else { 0.0 };
    let opacity = if animated {
        state
            .scan_started
            .map_or(1.0, |started| fx::scan_intro_alpha((now - started) as f32))
    } else {
        1.0
    };
    ui.set_opacity(opacity);
    ui.vertical_centered(|ui| {
        ui.add_space(22.0);
        let side = 300.0_f32
            .min((ui.available_width() - 8.0).max(170.0))
            .min((ui.available_height() - 276.0).max(150.0));
        let (sigil_rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
        fx::paint_scan_sigil(ui.painter(), sigil_rect, time);
        ui.add_space(8.0);
        let progress = state.scan_progress.as_ref();
        let stage = progress.map_or(0, |progress| progress.stage_number());
        let width = 540.0_f32.min(ui.available_width());
        let (scale_rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
        fx::paint_progress_scale(
            ui.painter(),
            scale_rect,
            scan_progress_fraction(progress.map(Arc::as_ref), stage),
            time,
            glints,
        );
        ui.add_space(12.0);
        ui.label(
            RichText::new(format!("СКАНИРОВАНИЕ // {}", state.kind.label()))
                .size(27.0)
                .color(TEXT)
                .strong(),
        );
        let done = progress.map_or(0, |progress| progress.done_files());
        let total = progress.map_or(0, |progress| progress.total_files());
        ui.add_space(8.0);
        ui.label(
            RichText::new(media_stage_title(state.kind, stage))
                .size(15.0)
                .color(ACCENT_BRIGHT),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new(if (1..=4).contains(&stage) {
                scan_progress_telemetry(progress.map(Arc::as_ref), stage)
            } else if stage == 5 {
                format!("удалено: {done} / {total}")
            } else {
                String::from("подготовка…")
            })
            .size(14.0)
            .color(TEXT),
        );
        ui.add_space(18.0);
        let cancelled = progress.is_some_and(|progress| progress.is_cancelled());
        if cancelled {
            ui.label(
                RichText::new("ОСТАНОВКА СКАНИРОВАНИЯ…")
                    .size(13.5)
                    .color(ACCENT_BRIGHT),
            );
            ui.add_space(8.0);
        }
        ui.label(
            RichText::new("Фоновая работа не блокирует окно. Остановить задачу можно слева.")
                .size(12.8)
                .color(MUTED),
        );
        ui.add_space(12.0);
        let stop_label = if cancelled {
            "ОСТАНОВКА СКАНИРОВАНИЯ…"
        } else {
            "■ ОСТАНОВИТЬ СКАНИРОВАНИЕ"
        };
        if cut_button_sized(
            ui,
            stop_label,
            Some(320.0_f32.min(ui.available_width())),
            ACCENT,
            WHITE,
            true,
            !cancelled,
        )
        .clicked()
        {
            if let Some(progress) = &state.scan_progress {
                progress.cancel();
            }
            set_media_status(state, "Отмена сканирования…", false);
        }
    });
    ui.set_opacity(1.0);
}

fn media_stage_title(kind: MediaKind, stage: u8) -> &'static str {
    match stage {
        1 => "ОБХОД ФАЙЛОВ",
        2 => "ЧАСТИЧНЫЙ BLAKE3",
        3 => "ПОЛНЫЙ BLAKE3",
        4 => match kind {
            MediaKind::Photo => "АНАЛИЗ ИЗОБРАЖЕНИЙ  //  dHash 64-BIT",
            MediaKind::Music => "ЧТЕНИЕ ТЕГОВ  //  МЕТАДАННЫЕ + ДЛИТЕЛЬНОСТЬ",
            MediaKind::Video => "АНАЛИЗ ВИДЕО",
            MediaKind::Documents => "СВЕРКА ДОКУМЕНТОВ  //  ТОЧНЫЙ BLAKE3",
        },
        5 => "УДАЛЕНИЕ",
        _ => "ПОДГОТОВКА",
    }
}

fn show_media_removal_ui(state: &MediaTabState, ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.add_space(130.0);
        let now = ui.input(|input| input.time) as f32;
        let (icon_rect, _) = ui.allocate_exact_size(vec2(110.0, 110.0), Sense::hover());
        paint_knife(ui.painter(), icon_rect, ACCENT_BRIGHT);
        let slash = (now * 1.9).fract();
        fx::paint_blade_slash(ui.painter(), icon_rect.expand(10.0), slash, 0.65);
        ui.add_space(20.0);
        ui.label(
            RichText::new("ИДЁТ УДАЛЕНИЕ")
                .size(27.0)
                .color(TEXT)
                .strong(),
        );
        let progress = state.delete_progress.as_ref();
        let done = progress.map_or(0, |progress| progress.done_files());
        let total = progress.map_or(0, |progress| progress.total_files());
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!("ОБРАБОТАНО: {done} / {total}"))
                .size(14.0)
                .color(TEXT),
        );
        ui.add_space(16.0);
        let width = 520.0_f32.min(ui.available_width());
        let (bar_rect, _) = ui.allocate_exact_size(vec2(width, 8.0), Sense::hover());
        ui.painter()
            .rect_filled(bar_rect, CornerRadius::ZERO, CARD_ALT);
        if total > 0 {
            let fraction = (done as f32 / total as f32).clamp(0.0, 1.0);
            ui.painter().rect_filled(
                Rect::from_min_size(bar_rect.min, vec2(bar_rect.width() * fraction, 8.0)),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
        }
        ui.add_space(16.0);
        ui.label(
            RichText::new("Каждый файл перепроверяется перед удалением.")
                .size(12.8)
                .color(MUTED),
        );
    });
}

fn show_media_empty_state(
    ui: &mut Ui,
    kind: MediaKind,
    no_results: bool,
    diagnostic: Option<&str>,
    steps_guide_anim_start: Option<std::time::Instant>,
    animations_enabled: bool,
) {
    if no_results {
        ui.vertical_centered(|ui| {
            ui.add_space(90.0);
            ui.label(
                RichText::new("ДУБЛИКАТЫ НЕ НАЙДЕНЫ")
                    .size(25.0)
                    .color(TEXT)
                    .strong(),
            );
            ui.add_space(8.0);
            if let Some(diagnostic) = diagnostic {
                show_scan_diagnostics_card(ui, diagnostic);
                ui.add_space(10.0);
                ui.label(
                    RichText::new("Ни один файл не удаляется без вашего подтверждения.")
                        .size(12.8)
                        .color(MUTED),
                );
                return;
            }
            let hint = match kind {
                MediaKind::Photo => {
                    "Измените фильтры, источники или порог dHash и запустите сканирование повторно."
                }
                MediaKind::Music => {
                    "Измените фильтры, источники или допуск длительности и запустите сканирование повторно."
                }
                MediaKind::Video => {
                    "Измените фильтры, источники или режим поиска и запустите сканирование повторно."
                }
                MediaKind::Documents => {
                    "Измените фильтры или источники и запустите сканирование повторно."
                }
            };
            ui.label(RichText::new(hint).size(14.5).color(MUTED));
            ui.add_space(10.0);
            ui.label(
                RichText::new("Ни один файл не удаляется без вашего подтверждения.")
                    .size(12.8)
                    .color(MUTED),
            );
        });
        return;
    }

    let subtitle = match kind {
        MediaKind::Photo => {
            "ТОЧНЫЕ КОПИИ — ПО BLAKE3  //  ПОХОЖИЕ ФОТО — ПО dHash 64 БИТА\nВыберите источники, настройте фильтры и запустите проверку."
        }
        MediaKind::Music => {
            "ТОЧНЫЕ КОПИИ — ПО BLAKE3  //  ПОХОЖИЕ ТРЕКИ — ПО ТЕГАМ И ДЛИТЕЛЬНОСТИ\nВыберите источники, настройте фильтры и запустите проверку."
        }
        MediaKind::Documents => {
            "ТОЧНЫЕ КОПИИ ДОКУМЕНТОВ И АРХИВОВ — ПО BLAKE3\nВыберите источники, настройте фильтры и запустите проверку."
        }
        MediaKind::Video => "Выберите источники, настройте фильтры и запустите проверку.",
    };
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("СКАНИРОВАНИЕ НЕ ЗАПУЩЕНО")
                .size(25.0)
                .color(TEXT)
                .strong(),
        );
        ui.add_space(10.0);
        ui.label(RichText::new(subtitle).size(14.0).color(MUTED));
        ui.add_space(22.0);
        render_steps_guide_card(ui, steps_guide_anim_start, animations_enabled);
        ui.add_space(14.0);
        ui.label(
            RichText::new("Настройки этой вкладки независимы и сохраняются в config.json.")
                .size(12.8)
                .color(MUTED),
        );
    });
}

fn media_group_kind_label(kind: MediaKind, group_kind: GroupKind) -> &'static str {
    match (kind, group_kind) {
        (MediaKind::Photo, GroupKind::Exact) => "// ТОЧНЫЙ ДУБЛИКАТ ФОТО",
        (MediaKind::Photo, GroupKind::Similar) => "// ПОХОЖЕЕ ФОТО  /  dHash",
        (MediaKind::Music, GroupKind::Exact) => "// ТОЧНЫЙ ДУБЛИКАТ ТРЕКА",
        (MediaKind::Music, GroupKind::Similar) => "// ПОХОЖИЙ ТРЕК  /  МЕТА + ДЛИТЕЛЬНОСТЬ",
        (MediaKind::Video, GroupKind::Exact) => "// ТОЧНЫЙ ДУБЛИКАТ",
        (MediaKind::Video, GroupKind::Similar) => "// ПЕРЕЖАТАЯ КОПИЯ",
        (MediaKind::Documents, GroupKind::Exact) => "// ТОЧНЫЙ ДУБЛИКАТ ДОКУМЕНТА",
        (MediaKind::Documents, GroupKind::Similar) => "// ТОЧНЫЙ ДУБЛИКАТ ДОКУМЕНТА",
    }
}

fn media_distance_label(kind: MediaKind, distance: Option<f64>) -> Option<String> {
    distance.map(|distance| match kind {
        MediaKind::Photo => format!("// Δ ≤ {distance:.0} бит"),
        MediaKind::Music => format!("// Δ ≤ {distance:.2} с"),
        MediaKind::Video => format!("// Δ ≤ {distance:.1} бит"),
        MediaKind::Documents => format!("// Δ = {distance:.1}"),
    })
}

fn media_file_short_meta(file: &MediaFile) -> Option<String> {
    match file.meta.as_ref()? {
        MediaMeta::Photo(meta) => Some(format!("{}  //  {}", meta.resolution(), meta.format)),
        MediaMeta::Music(meta) => {
            let title = if meta.artist.is_empty() {
                meta.title.clone()
            } else if meta.title.is_empty() {
                meta.artist.clone()
            } else {
                format!("{} — {}", meta.artist, meta.title)
            };
            Some(format!(
                "{}  //  {}  //  {}",
                if title.is_empty() {
                    "—"
                } else {
                    title.as_str()
                },
                format_duration(meta.duration_sec),
                meta.bitrate_label()
            ))
        }
        MediaMeta::Document => Some("ДОКУМЕНТ".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_media_group_card(
    ui: &mut Ui,
    media_kind: MediaKind,
    group_index: usize,
    group: &mut MediaGroup,
    row_thumbs: &mut RowThumbCache,
    inspector: Option<(usize, usize)>,
    new_inspector: &mut Option<(usize, usize)>,
    highlighted: bool,
) -> Rect {
    let total_bytes = group.total_bytes();
    let file_count = group.files.len();
    let viewport = ui.clip_rect();
    let card = Frame::new()
        .fill(if highlighted {
            Color32::from_rgb(27, 17, 21)
        } else {
            CARD
        })
        .stroke(Stroke::new(
            if highlighted { 1.5_f32 } else { 1.0_f32 },
            if highlighted { ACCENT_BRIGHT } else { BORDER },
        ))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                group_accent_indicator(ui);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("ГРУППА {:02}", group_index + 1))
                                .size(14.5)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(media_group_kind_label(media_kind, group.kind))
                                .size(12.0)
                                .color(ACCENT_BRIGHT),
                        );
                        if let Some(distance) = media_distance_label(media_kind, group.max_distance)
                        {
                            ui.label(RichText::new(distance).size(12.0).color(MUTED));
                        }
                    });
                    ui.label(
                        RichText::new(format!(
                            "{} файл(ов)  //  {}  //  остаётся: {}  //  отмечено: {}",
                            file_count,
                            format_size(total_bytes),
                            file_count.saturating_sub(group.selected.len()),
                            group.selected.len()
                        ))
                        .size(12.8)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            draw_hrule(ui);
            ui.add_space(3.0);
            let count = group.files.len();
            for file_index in 0..count {
                let file = group.files[file_index].clone();
                let marked = group.selected.contains(&file_index);
                let would_be_last = !marked && group.selected.len().saturating_add(1) >= count;
                let is_inspector = inspector == Some((group_index, file_index));
                let row_top = ui.cursor().top();
                let row_probe = Rect::from_min_size(
                    pos2(ui.cursor().left(), row_top),
                    vec2(ui.available_width(), 58.0),
                );
                let row_visible = viewport.intersects(row_probe);
                let row = Frame::new()
                    .fill(if marked {
                        Color32::from_rgb(25, 17, 20)
                    } else {
                        Color32::TRANSPARENT
                    })
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (checked, _) = file_row_checkbox(ui, marked, would_be_last);
                            if checked != marked {
                                if checked {
                                    group.selected.insert(file_index);
                                } else {
                                    group.selected.remove(&file_index);
                                }
                            }
                            if media_kind == MediaKind::Photo {
                                row_thumbnail_widget(ui, row_thumbs, &file.info.path, row_visible);
                            }
                            ui.vertical(|ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let _ = ui.selectable_label(
                                        is_inspector,
                                        RichText::new(file_name(&file.info.path))
                                            .size(14.0)
                                            .color(TEXT)
                                            .strong(),
                                    );
                                    if file_index == group.oldest {
                                        ui.label(
                                            RichText::new("[СТАРЕЙШИЙ]").size(12.0).color(MUTED),
                                        );
                                    }
                                    if file_index == group.newest {
                                        ui.label(
                                            RichText::new("[НОВЕЙШИЙ]").size(12.0).color(MUTED),
                                        );
                                    }
                                    if file_index == group.best_name {
                                        ui.label(
                                            RichText::new("[ЛУЧШЕЕ ИМЯ]").size(12.0).color(MUTED),
                                        );
                                    }
                                    if group.best_quality == Some(file_index) {
                                        ui.label(
                                            RichText::new("[ЛУЧШЕЕ КАЧЕСТВО]")
                                                .size(12.0)
                                                .color(ACCENT_BRIGHT),
                                        );
                                    }
                                    hardlink_badge(ui, &file.info.path);
                                    super::video_gui::file_attribute_badges(ui, &file.info.path);
                                    if marked {
                                        ui.label(
                                            RichText::new("[В ОЧЕРЕДИ]")
                                                .size(12.0)
                                                .color(ACCENT_BRIGHT),
                                        );
                                    }
                                    if would_be_last {
                                        ui.label(
                                            RichText::new("[ПОСЛЕДНЯЯ КОПИЯ]")
                                                .size(12.0)
                                                .color(ACCENT_BRIGHT),
                                        );
                                    }
                                });
                                if let Some(summary) = media_file_short_meta(&file) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(summary).size(12.0).color(TEXT),
                                        )
                                        .truncate(),
                                    );
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            file.info
                                                .path
                                                .parent()
                                                .map(|path| path.display().to_string())
                                                .unwrap_or_default(),
                                        )
                                        .size(12.0)
                                        .color(MUTED),
                                    )
                                    .truncate(),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format_size(file.info.size))
                                        .size(13.5)
                                        .color(TEXT),
                                );
                                ui.label(
                                    RichText::new(format_timestamp(file.info.modified))
                                        .size(12.0)
                                        .color(MUTED),
                                );
                            });
                        });
                    });
                // Строка файла целиком (кроме чекбокса): двойной клик открывает
                // файл, правая кнопка показывает контекстное меню.
                let row_rect = row.response.rect;
                if marked {
                    ui.painter().rect_filled(
                        Rect::from_min_size(row_rect.min, vec2(3.0, row_rect.height())),
                        CornerRadius::ZERO,
                        ACCENT_BRIGHT,
                    );
                }
                let hit_rect =
                    Rect::from_min_max(pos2(row_rect.left() + 30.0, row_rect.top()), row_rect.max);
                let row_response = ui.interact(
                    hit_rect,
                    ui.id()
                        .with(("vd_media_file", media_kind.label(), group_index, file_index)),
                    Sense::click(),
                );
                let mut toggle = false;
                row_response.context_menu(|ui| {
                    if file_context_menu(ui, &file.info.path, marked, marked || !would_be_last) {
                        toggle = true;
                    }
                });
                if row_response.double_clicked() {
                    if let Err(error) = open_in_player(&file.info.path) {
                        eprintln!("{error}");
                    }
                }
                if row_response.clicked() {
                    *new_inspector = Some((group_index, file_index));
                }
                if toggle {
                    if marked {
                        group.selected.remove(&file_index);
                    } else {
                        group.selected.insert(file_index);
                    }
                }
            }
        });
    card.response.rect
}

fn effective_media_meta(
    file: &MediaFile,
    previews: &HashMap<PathBuf, MediaPreviewState>,
) -> Option<MediaMeta> {
    file.meta
        .clone()
        .or_else(|| match previews.get(&file.info.path) {
            Some(MediaPreviewState::Ready {
                meta: Some(meta), ..
            }) => Some(meta.clone()),
            _ => None,
        })
}

struct MediaCompareView {
    left: MediaFile,
    right: MediaFile,
    right_marked: bool,
    inspected_is_left: bool,
    inspected_is_right: bool,
}

fn media_best_keeper_index(group: &MediaGroup) -> Option<usize> {
    let mut candidates: Vec<usize> = (0..group.files.len())
        .filter(|index| !group.selected.contains(index))
        .collect();
    if candidates.is_empty() {
        candidates.extend(0..group.files.len());
    }
    candidates
        .into_iter()
        .min_by(|&left, &right| match group.kind {
            GroupKind::Similar => group.files[right]
                .quality_key()
                .cmp(&group.files[left].quality_key())
                .then_with(|| left.cmp(&right)),
            GroupKind::Exact => group.files[left]
                .info
                .modified
                .cmp(&group.files[right].info.modified)
                .then_with(|| left.cmp(&right)),
        })
}

fn media_best_other_index(group: &MediaGroup, keeper: usize) -> Option<usize> {
    let candidates = (0..group.files.len()).filter(|&index| index != keeper);
    match group.kind {
        GroupKind::Similar => candidates.min_by(|&left, &right| {
            group.files[left]
                .quality_key()
                .cmp(&group.files[right].quality_key())
                .then_with(|| left.cmp(&right))
        }),
        GroupKind::Exact => candidates.min(),
    }
}

fn media_best_marked_index(group: &MediaGroup, keeper: usize) -> Option<usize> {
    let candidates = group
        .selected
        .iter()
        .copied()
        .filter(|&index| index != keeper && index < group.files.len());
    match group.kind {
        GroupKind::Similar => candidates.min_by(|&left, &right| {
            group.files[left]
                .quality_key()
                .cmp(&group.files[right].quality_key())
                .then_with(|| left.cmp(&right))
        }),
        GroupKind::Exact => candidates.min(),
    }
}

/// Логика 1:1 та же, что и для видео: слева остающийся оригинал (для похожих —
/// лучший по качеству), справа выбранный дубликат.
fn media_comparison_pair(group: &MediaGroup, inspected: usize) -> Option<(usize, usize)> {
    if group.files.len() < 2 || inspected >= group.files.len() {
        return None;
    }
    let marked = &group.selected;
    let keeper = if !marked.is_empty() && !marked.contains(&inspected) {
        inspected
    } else {
        media_best_keeper_index(group)?
    };
    let duplicate = if inspected != keeper && (marked.is_empty() || marked.contains(&inspected)) {
        inspected
    } else if marked.is_empty() {
        media_best_other_index(group, keeper)?
    } else {
        media_best_marked_index(group, keeper)?
    };
    (duplicate != keeper).then_some((keeper, duplicate))
}

fn show_media_inspector(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    let kind = state.kind;
    let has_selection = state
        .selected_file
        .and_then(|(group_index, file_index)| {
            state
                .result
                .as_ref()?
                .groups
                .get(group_index)?
                .files
                .get(file_index)
        })
        .is_some();
    let (total, free) = selected_volume_space(&state.config.folders);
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
    let cache_present = tab_cache_present(&state.config);
    let telemetry = vec![
        ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
        ("СВОБОДНО НА НИХ", free_text, true),
        (
            "ИСКЛЮЧЕНО ПАПОК",
            state.config.exclusions.len().to_string(),
            false,
        ),
        (
            "КЭШ ТЕКУЩЕЙ ВКЛАДКИ",
            if cache_present {
                "ГОТОВ"
            } else {
                "ПУСТ"
            }
            .to_string(),
            cache_present,
        ),
    ];
    let monitor_mode = match (kind, state.config.mode) {
        (MediaKind::Music, SearchMode::Similar) => "ПОХОЖИЕ / Lofty",
        (_, SearchMode::Exact) => "ТОЧНЫЕ / BLAKE3",
        (MediaKind::Video, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Photo, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Documents, SearchMode::Similar) => "ТОЧНЫЕ / BLAKE3",
    };
    let (help_title, help_body) = algorithm_help(kind, state.config.mode);
    let spec = SharedInspectorSpec {
        badge: if has_selection {
            "● ФАЙЛ ВЫБРАН"
        } else {
            "○ ФАЙЛ НЕ ВЫБРАН"
        },
        selected: has_selection,
        monitor_mode,
        cache_present,
        is_scanning: state.scanning,
        scroll_id: "md_inspector_scroll",
        telemetry: &telemetry,
        help_title,
        help_body,
    };
    egui::SidePanel::right(format!("md_inspector_{}", kind.cache_key()))
        .exact_width(RIGHT_INSPECTOR_WIDTH)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(10, 10)),
        )
        .show(ctx, |ui| {
            shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |ui| {
                media_inspector_body(app, state, ui);
            });
        });
}

fn media_inspector_body(app: &mut VideoDupesApp, state: &mut MediaTabState, ui: &mut Ui) {
    let mut compare_mode = state.compare_mode;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ИНСПЕКТОР")
                .size(14.5)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let label = format!(
                "⇄  СРАВНЕНИЕ 1:1  ·  {}",
                if compare_mode { "ВКЛ" } else { "ВЫКЛ" }
            );
            let response = ui
                .add(
                    egui::Button::new(
                        RichText::new(label)
                            .size(12.0)
                            .color(if compare_mode { WHITE } else { TEXT })
                            .strong(),
                    )
                    .fill(if compare_mode {
                        Color32::from_rgb(55, 17, 23)
                    } else {
                        CARD_ALT
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if compare_mode { ACCENT_BRIGHT } else { BORDER },
                    ))
                    .corner_radius(CornerRadius::same(3))
                    .min_size(vec2(196.0, 26.0)),
                )
                .on_hover_text("Показать оригинал группы и выбранный дубликат бок о бок");
            if response.clicked() {
                compare_mode = !compare_mode;
            }
        });
    });
    if compare_mode != state.compare_mode {
        state.compare_mode = compare_mode;
        ui.ctx().request_repaint();
    }
    draw_hrule(ui);
    ui.add_space(5.0);
    let compare_active = state.compare_mode;
    let selected = state.selected_file.and_then(|(group_index, file_index)| {
        state.result.as_ref().and_then(|model| {
            let group = model.groups.get(group_index)?;
            let file = group.files.get(file_index)?;
            let compare = if compare_active {
                media_comparison_pair(group, file_index).map(|(left_index, right_index)| {
                    MediaCompareView {
                        left: group.files[left_index].clone(),
                        right: group.files[right_index].clone(),
                        right_marked: group.selected.contains(&right_index),
                        inspected_is_left: left_index == file_index,
                        inspected_is_right: right_index == file_index,
                    }
                })
            } else {
                None
            };
            Some((
                file_index,
                group.kind,
                group.selected.contains(&file_index),
                group.files.len(),
                file.clone(),
                compare,
            ))
        })
    });
    let Some((file_index, group_kind, is_marked, group_size, file, compare)) = selected else {
        return;
    };

    if let Some(compare) = compare {
        ensure_media_preview(state, &compare.left.info.path, false);
        ensure_media_preview(state, &compare.right.info.path, false);
        show_media_compare_view(app, state, ui, &file, group_kind, &compare);
        return;
    }

    let path = file.info.path.clone();
    ensure_media_preview(state, &path, false);
    let name = file_name(&path);
    ui.label(RichText::new(&name).size(16.0).color(TEXT).strong());
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(if is_marked {
                "● В ОЧЕРЕДИ УДАЛЕНИЯ"
            } else {
                "○ ОСТАЁТСЯ В ГРУППЕ"
            })
            .size(12.8)
            .color(if is_marked { ACCENT_BRIGHT } else { MUTED }),
        );
        ui.label(
            RichText::new(format!(
                "  //  {}/{} в группе  //  {}",
                file_index + 1,
                group_size,
                media_algorithm_label(state.kind, state.config.mode)
            ))
            .size(12.0)
            .color(MUTED),
        );
    });
    ui.horizontal_wrapped(|ui| {
        super::video_gui::file_attribute_badges(ui, &path);
    });
    ui.add_space(6.0);

    let width = ui.available_width();
    let meta = effective_media_meta(&file, &state.previews);
    let badge = media_preview_badge(state.kind, meta.as_ref());
    let preview_size = match state.kind {
        MediaKind::Music => vec2(width.min(340.0), width.min(340.0)),
        _ => vec2(width, width * 0.67),
    };
    ui.vertical_centered(|ui| {
        media_preview_thumb(
            ui,
            state.previews.get(&path),
            preview_size,
            state.kind,
            Some(&badge),
        );
    });
    if let Some(MediaPreviewState::Failed(error)) = state.previews.get(&path) {
        ui.add(egui::Label::new(RichText::new(error).size(12.0).color(ACCENT_BRIGHT)).wrap());
    }
    ui.add_space(8.0);

    let rows = media_meta_rows(state.kind, &file, meta.as_ref());
    key_value_table(
        ui,
        format!("md_inspector_meta_{}", state.kind.cache_key()),
        &rows,
    );
    ui.add_space(6.0);
    media_inspector_path_actions(app, ui, &path, state.kind, "ПОЛНЫЙ ПУТЬ");
}

fn media_meta_rows(
    kind: MediaKind,
    file: &MediaFile,
    meta: Option<&MediaMeta>,
) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    match (kind, meta) {
        (MediaKind::Photo, Some(MediaMeta::Photo(meta))) => {
            rows.push(("РАЗРЕШЕНИЕ", meta.resolution()));
            rows.push(("ФОРМАТ", meta.format.clone()));
            rows.push((
                "dHash",
                meta.dhash
                    .map(|hash| format!("{hash:016x}"))
                    .unwrap_or_else(|| "—".to_string()),
            ));
        }
        (MediaKind::Photo, _) => {
            rows.push(("РАЗРЕШЕНИЕ", "—".into()));
            rows.push((
                "ФОРМАТ",
                file.info
                    .path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_else(|| "—".into()),
            ));
        }
        (MediaKind::Music, Some(MediaMeta::Music(meta))) => {
            rows.push((
                "ИСПОЛНИТЕЛЬ",
                if meta.artist.is_empty() {
                    "—".into()
                } else {
                    meta.artist.clone()
                },
            ));
            rows.push((
                "НАЗВАНИЕ",
                if meta.title.is_empty() {
                    "—".into()
                } else {
                    meta.title.clone()
                },
            ));
            rows.push((
                "АЛЬБОМ",
                if meta.album.is_empty() {
                    "—".into()
                } else {
                    meta.album.clone()
                },
            ));
            rows.push(("ФОРМАТ", meta.format.clone()));
            rows.push(("БИТРЕЙТ", meta.bitrate_label()));
            rows.push(("ЧАСТОТА", meta.sample_rate_khz()));
            rows.push(("КАНАЛЫ", meta.channels_label()));
            rows.push(("ДЛИТЕЛЬНОСТЬ", format_duration(meta.duration_sec)));
        }
        (MediaKind::Music, _) => {
            rows.push((
                "ФОРМАТ",
                file.info
                    .path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_else(|| "—".into()),
            ));
            for label in ["БИТРЕЙТ", "ЧАСТОТА", "ДЛИТЕЛЬНОСТЬ"] {
                rows.push((label, "—".into()));
            }
        }
        (MediaKind::Documents, _) => {
            rows.push((
                "ФОРМАТ",
                file.info
                    .path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_else(|| "—".into()),
            ));
            rows.push(("ТИП", "ДОКУМЕНТ / АРХИВ".into()));
        }
        (MediaKind::Video, _) => {}
    }
    rows.push(("РАЗМЕР", format_size(file.info.size)));
    rows.push(("ДАТА ИЗМЕНЕНИЯ", format_timestamp(file.info.modified)));
    rows
}

fn media_preview_badge(kind: MediaKind, meta: Option<&MediaMeta>) -> String {
    match (kind, meta) {
        (MediaKind::Photo, Some(MediaMeta::Photo(meta))) => {
            format!("{}  //  {}", meta.resolution(), meta.format)
        }
        (MediaKind::Music, Some(MediaMeta::Music(meta))) => {
            format!("{}  //  {}", meta.format, meta.bitrate_label())
        }
        _ => match kind {
            MediaKind::Video => "ВИДЕО".to_string(),
            MediaKind::Photo => "ФОТО".to_string(),
            MediaKind::Music => "АУДИО".to_string(),
            MediaKind::Documents => "ДОКУМЕНТ".to_string(),
        },
    }
}

fn media_preview_thumb(
    ui: &mut Ui,
    state: Option<&MediaPreviewState>,
    size: Vec2,
    kind: MediaKind,
    badge: Option<&str>,
) {
    match state {
        Some(MediaPreviewState::Ready { texture, .. }) => {
            let response = ui.add(egui::Image::new((texture.id(), size)).fit_to_exact_size(size));
            ui.painter().rect_stroke(
                response.rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, BORDER),
                egui::StrokeKind::Inside,
            );
            paint_preview_chrome(ui.painter(), response.rect, badge);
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
            paint_preview_chrome(ui.painter(), rect, badge);
            if kind == MediaKind::Music {
                let side = rect.width().min(rect.height()).min(130.0) * 0.62;
                let sigil = Rect::from_center_size(rect.center(), vec2(side, side));
                paint_pentagram(ui.painter(), sigil, BORDER);
            }
            let text = match state {
                Some(MediaPreviewState::Failed(_)) => {
                    if kind == MediaKind::Music {
                        "ОБЛОЖКА НЕДОСТУПНА"
                    } else {
                        "ПРЕВЬЮ НЕДОСТУПНО"
                    }
                }
                _ => "ЗАГРУЗКА…",
            };
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(12.0),
                MUTED,
            );
        }
    }
}

fn media_metric_row(ui: &mut Ui, label: &str, value: &str, winner: bool) {
    ui.label(RichText::new(label).size(11.5).color(MUTED));
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.label(
            RichText::new(if winner {
                format!("▲ {value}")
            } else {
                value.to_string()
            })
            .size(12.8)
            .color(if winner { ACCENT_BRIGHT } else { TEXT })
            .strong(),
        );
    });
    ui.end_row();
}

struct MediaCompareCard<'a> {
    role: &'a str,
    status: &'a str,
    status_color: Color32,
    file: &'a MediaFile,
    meta: Option<&'a MediaMeta>,
    preview: Option<&'a MediaPreviewState>,
    inspected: bool,
    winner_resolution: bool,
    winner_bitrate: bool,
    winner_size: bool,
}

fn media_comparison_card(ui: &mut Ui, kind: MediaKind, card: MediaCompareCard<'_>) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(
            1.0_f32,
            if card.inspected { ACCENT } else { BORDER },
        ))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(9, 9))
        .show(ui, |ui| {
            ui.label(
                RichText::new(card.role)
                    .size(12.8)
                    .color(if card.inspected { ACCENT_BRIGHT } else { TEXT })
                    .strong(),
            );
            ui.label(
                RichText::new(card.status)
                    .size(11.5)
                    .color(card.status_color),
            );
            ui.add_space(5.0);
            let badge = media_preview_badge(kind, card.meta);
            let preview_size = vec2(ui.available_width(), 132.0);
            media_preview_thumb(ui, card.preview, preview_size, kind, Some(badge.as_str()));
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(file_name(&card.file.info.path))
                        .size(14.0)
                        .color(TEXT)
                        .strong(),
                )
                .truncate(),
            )
            .on_hover_text(file_name(&card.file.info.path));
            ui.add_space(4.0);
            egui::Grid::new(format!(
                "md_compare_{}_{}",
                card.role,
                card.file.info.path.display()
            ))
            .num_columns(2)
            .spacing([6.0, 3.0])
            .show(ui, |ui| match (kind, card.meta) {
                (MediaKind::Photo, Some(MediaMeta::Photo(meta))) => {
                    media_metric_row(ui, "РАЗРЕШЕНИЕ", &meta.resolution(), card.winner_resolution);
                    media_metric_row(ui, "ФОРМАТ", &meta.format, false);
                    media_metric_row(
                        ui,
                        "РАЗМЕР",
                        &format_size(card.file.info.size),
                        card.winner_size,
                    );
                }
                (MediaKind::Music, Some(MediaMeta::Music(meta))) => {
                    media_metric_row(ui, "БИТРЕЙТ", &meta.bitrate_label(), card.winner_bitrate);
                    media_metric_row(
                        ui,
                        "ЧАСТОТА",
                        &meta.sample_rate_khz(),
                        card.winner_resolution,
                    );
                    media_metric_row(
                        ui,
                        "ДЛИТЕЛЬНОСТЬ",
                        &format_duration(meta.duration_sec),
                        false,
                    );
                    media_metric_row(ui, "ФОРМАТ", &meta.format, false);
                    media_metric_row(
                        ui,
                        "РАЗМЕР",
                        &format_size(card.file.info.size),
                        card.winner_size,
                    );
                }
                _ => {
                    media_metric_row(ui, "МЕТАДАННЫЕ", "—", false);
                    media_metric_row(
                        ui,
                        "РАЗМЕР",
                        &format_size(card.file.info.size),
                        card.winner_size,
                    );
                    media_metric_row(
                        ui,
                        "ИЗМЕНЁН",
                        &format_timestamp(card.file.info.modified),
                        false,
                    );
                }
            });
        });
}

fn show_media_compare_view(
    app: &mut VideoDupesApp,
    state: &MediaTabState,
    ui: &mut Ui,
    inspected: &MediaFile,
    group_kind: GroupKind,
    compare: &MediaCompareView,
) {
    let left_meta = effective_media_meta(&compare.left, &state.previews);
    let right_meta = effective_media_meta(&compare.right, &state.previews);
    let (winner_resolution, winner_bitrate, winner_size) = media_compare_winners(
        left_meta.as_ref(),
        compare.left.info.size,
        right_meta.as_ref(),
        compare.right.info.size,
    );
    let duplicate_is_better =
        winner_resolution == Some(MetricSide::Right) || winner_bitrate == Some(MetricSide::Right);
    let inspected_name = file_name(&inspected.info.path);
    ui.add(
        egui::Label::new(
            RichText::new(format!("ПРОСМОТР: {inspected_name}"))
                .size(13.5)
                .color(TEXT)
                .strong(),
        )
        .truncate(),
    )
    .on_hover_text(inspected_name);
    ui.label(
        RichText::new(match group_kind {
            GroupKind::Exact => match state.kind {
                MediaKind::Photo => "1 : 1  //  ТОЧНЫЕ КОПИИ ФОТО  /  BLAKE3",
                MediaKind::Music => "1 : 1  //  ТОЧНЫЕ КОПИИ ТРЕКА  /  BLAKE3",
                MediaKind::Video => "1 : 1  //  ТОЧНЫЕ КОПИИ  /  BLAKE3",
                MediaKind::Documents => "1 : 1  //  ТОЧНЫЕ КОПИИ ДОКУМЕНТОВ  /  BLAKE3",
            },
            GroupKind::Similar => match state.kind {
                MediaKind::Photo => "1 : 1  //  ПОХОЖИЕ ФОТО  /  dHash",
                MediaKind::Music => "1 : 1  //  ВЕРСИИ ТРЕКА  /  ТЕГИ + ДЛИТЕЛЬНОСТЬ",
                MediaKind::Video => "1 : 1  //  ПЕРЕЖАТЫЕ КОПИИ  /  dHash",
                MediaKind::Documents => "1 : 1  //  ТОЧНЫЕ КОПИИ ДОКУМЕНТОВ  /  BLAKE3",
            },
        })
        .size(12.0)
        .color(MUTED),
    );
    ui.add_space(5.0);

    ui.columns(2, |columns| {
        media_comparison_card(
            &mut columns[0],
            state.kind,
            MediaCompareCard {
                role: "ОРИГИНАЛ",
                status: "ОСТАЁТСЯ В ГРУППЕ",
                status_color: MUTED,
                file: &compare.left,
                meta: left_meta.as_ref(),
                preview: state.previews.get(&compare.left.info.path),
                inspected: compare.inspected_is_left,
                winner_resolution: winner_resolution == Some(MetricSide::Left),
                winner_bitrate: winner_bitrate == Some(MetricSide::Left),
                winner_size: winner_size == Some(MetricSide::Left),
            },
        );
        media_comparison_card(
            &mut columns[1],
            state.kind,
            MediaCompareCard {
                role: "ДУБЛИКАТ",
                status: if compare.right_marked {
                    "В ОЧЕРЕДИ УДАЛЕНИЯ"
                } else if compare.inspected_is_right {
                    "ВЫБРАН"
                } else {
                    "ДРУГАЯ КОПИЯ"
                },
                status_color: if compare.right_marked {
                    ACCENT_BRIGHT
                } else {
                    MUTED
                },
                file: &compare.right,
                meta: right_meta.as_ref(),
                preview: state.previews.get(&compare.right.info.path),
                inspected: compare.inspected_is_right,
                winner_resolution: winner_resolution == Some(MetricSide::Right),
                winner_bitrate: winner_bitrate == Some(MetricSide::Right),
                winner_size: winner_size == Some(MetricSide::Right),
            },
        );
    });
    ui.add_space(6.0);
    if duplicate_is_better && compare.right_marked {
        ui.add(
            egui::Label::new(
                RichText::new(
                    "▲ ДУБЛИКАТ ИМЕЕТ БОЛЬШЕЕ РАЗРЕШЕНИЕ, БИТРЕЙТ ИЛИ ЧАСТОТУ — ПРОВЕРЬТЕ ВЫБОР ПЕРЕД УДАЛЕНИЕМ",
                )
                .size(12.0)
                .color(ACCENT_BRIGHT),
            )
            .wrap(),
        );
    }
    ui.add(
        egui::Label::new(
            RichText::new(
                "▲ — БОЛЬШИЙ ПОКАЗАТЕЛЬ. ФОТО: ПИКСЕЛИ → ОБЪЁМ. МУЗЫКА: LOSSLESS → БИТРЕЙТ → ЧАСТОТА → ОБЪЁМ.",
            )
            .size(11.5)
            .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(9.0);
    media_inspector_path_actions(app, ui, &inspected.info.path, state.kind, "ВЫБРАННЫЙ ФАЙЛ");
}

/// Возвращает (разрешение/частота, битрейт, объём) для левой и правой карточки.
fn media_compare_winners(
    left_meta: Option<&MediaMeta>,
    left_size: u64,
    right_meta: Option<&MediaMeta>,
    right_size: u64,
) -> (Option<MetricSide>, Option<MetricSide>, Option<MetricSide>) {
    let (left_resolution, right_resolution, left_bitrate, right_bitrate) =
        match (left_meta, right_meta) {
            (Some(MediaMeta::Photo(left)), Some(MediaMeta::Photo(right))) => {
                (left.pixels(), right.pixels(), 0, 0)
            }
            (Some(MediaMeta::Music(left)), Some(MediaMeta::Music(right))) => (
                u64::from(left.sample_rate),
                u64::from(right.sample_rate),
                u64::from(left.bitrate_kbps),
                u64::from(right.bitrate_kbps),
            ),
            _ => (0, 0, 0, 0),
        };
    let resolution = if left_resolution > 0 && right_resolution > 0 {
        winning_side(left_resolution, right_resolution)
    } else {
        None
    };
    let bitrate = if left_bitrate > 0 && right_bitrate > 0 {
        winning_side(left_bitrate, right_bitrate)
    } else {
        None
    };
    (resolution, bitrate, winning_side(left_size, right_size))
}

fn media_inspector_path_actions(
    app: &mut VideoDupesApp,
    ui: &mut Ui,
    path: &Path,
    kind: MediaKind,
    caption: &str,
) {
    config_card(ui, caption, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(path.display().to_string())
                    .size(12.8)
                    .color(TEXT),
            )
            .wrap(),
        );
        ui.add_space(7.0);
        path_copy_button(ui, app, path);
    });
    ui.add_space(8.0);
    let open_label = match kind {
        MediaKind::Music => "▶  ОТКРЫТЬ В ПЛЕЕРЕ",
        _ => "▶  ОТКРЫТЬ",
    };
    if outline_button_full(ui, open_label).clicked() {
        match open_in_player(path) {
            Ok(()) => {
                app.set_status(format!("Открываю: {}", path.display()), false);
            }
            Err(error) => app.set_status(error, true),
        }
    }
    if outline_button_full(ui, "⌖  ПОКАЗАТЬ В ПРОВОДНИКЕ").clicked() {
        if let Err(error) = reveal_in_explorer(path) {
            app.set_status(error, true);
        }
    }
    ui.add_space(8.0);
    if let Some(error) = app.config_error.as_ref() {
        ui.label(RichText::new(error).size(12.0).color(ACCENT_BRIGHT));
    }
}

fn show_media_bottom(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    let selected_count = state
        .result
        .as_ref()
        .map_or(0, MediaScanModel::selected_count);
    let selected_bytes = state
        .result
        .as_ref()
        .map_or(0, MediaScanModel::selected_bytes);
    let status_text = state.status.as_ref().map(|status| status.text.clone());
    let status_error = state.status.as_ref().is_some_and(|status| status.error);
    let kind = state.kind;
    let mut open_review = false;
    egui::TopBottomPanel::bottom(format!("md_bottom_{}", kind.cache_key()))
        .exact_height(68.0)
        .frame(
            Frame::new()
                .fill(CARD)
                .inner_margin(Margin::symmetric(18, 10)),
        )
        .show(ctx, |ui| {
            let full_rect = ui.max_rect();
            ui.painter().line_segment(
                [
                    pos2(full_rect.left(), full_rect.top()),
                    pos2(full_rect.right(), full_rect.top()),
                ],
                Stroke::new(1.0_f32, CARD_BORDER),
            );
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    if let Some(text) = &status_text {
                        ui.add(
                            egui::Label::new(
                                RichText::new(text).size(13.5).color(if status_error {
                                    ACCENT_BRIGHT
                                } else {
                                    MUTED
                                }),
                            )
                            .truncate(),
                        )
                        .on_hover_text(text);
                    } else {
                        ui.label(
                            RichText::new(if state.scanning {
                                "Сканирование выполняется в фоне…"
                            } else if state.deleting {
                                "Удаление выполняется в фоне…"
                            } else {
                                "Проверка не изменяет файлы. Удаление — только после подтверждения."
                            })
                            .size(13.5)
                            .color(MUTED),
                        );
                    }
                    ui.label(
                        RichText::new(format!(
                            "ОЧЕРЕДЬ УДАЛЕНИЯ: {}  //  {}",
                            selected_count,
                            format_size(selected_bytes)
                        ))
                        .size(14.0)
                        .color(if selected_count > 0 {
                            TEXT
                        } else {
                            MUTED
                        }),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_delete = selected_count > 0
                        && !state.scanning
                        && !state.deleting
                        && !state.review_open;
                    let label = format!("ОЧЕРЕДЬ УДАЛЕНИЯ ({selected_count})");
                    if cut_button(ui, &label, ACCENT, WHITE, true, can_delete).clicked() {
                        open_review = true;
                    }
                });
            });
        });
    if open_review {
        state.review_open = true;
    }
    let _ = app;
}

fn review_preview_meta(preview: Option<&MediaPreviewState>) -> Option<&MediaMeta> {
    match preview {
        Some(MediaPreviewState::Ready {
            meta: Some(meta), ..
        }) => Some(meta),
        _ => None,
    }
}

fn media_review_lines(file: &MediaFile, meta: Option<&MediaMeta>) -> (String, String) {
    let first = format_size(file.info.size);
    let second = match meta {
        Some(MediaMeta::Photo(meta)) => format!("{}  //  {}", meta.resolution(), meta.format),
        Some(MediaMeta::Music(meta)) => format!(
            "{}  //  {}  //  {}  //  {}",
            format_duration(meta.duration_sec),
            meta.format,
            meta.bitrate_label(),
            meta.sample_rate_khz()
        ),
        Some(MediaMeta::Document) | None => file
            .info
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!("формат {}", extension.to_ascii_uppercase()))
            .unwrap_or_else(|| "метаданные ещё не загружены".to_string()),
    };
    (first, second)
}

fn show_media_review(app: &mut VideoDupesApp, state: &mut MediaTabState, ctx: &egui::Context) {
    if !state.review_open {
        return;
    }
    let Some(model) = state.result.as_ref() else {
        state.review_open = false;
        return;
    };
    if model.selected_count() == 0 {
        state.review_open = false;
        set_media_status(
            state,
            "Нет отмеченных файлов — очередь удаления пуста.",
            false,
        );
        return;
    }
    let paths = selected_media_paths(state);
    for path in &paths {
        ensure_media_preview(state, path, true);
    }
    let review_animation = state.review_finish;
    let now = ctx.input(|input| input.time);
    let kind = state.kind;
    let mut model = state.result.take().expect("результат выше проверен");
    let mut close = false;
    let mut confirm = false;
    let mut choice = state.removal_choice;
    let mut staged_messages = Vec::new();
    {
        let thumbs = &state.thumbs;
        let modal = egui::Modal::new(egui::Id::new(("md_review_modal", kind.cache_key())))
            .frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, ACCENT))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .backdrop_color(Color32::from_black_alpha(210));
        let response = modal.show(ctx, |ui| {
            ui.set_width(1020.0);
            ui.set_max_height(760.0);
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                paint_knife(ui.painter(), icon_rect, ACCENT_BRIGHT);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!("ПОДТВЕРЖДЕНИЕ УДАЛЕНИЯ  //  {}", kind.label()))
                        .size(20.0)
                        .color(TEXT)
                        .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "Проверьте состав очереди. Снимите отметку с файлов, которые нужно сохранить.",
                        )
                        .size(13.5)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            draw_hrule(ui);
            ui.add_space(6.0);
            if review_animation.is_none() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("СПОСОБ:").size(12.8).color(MUTED));
                    ui.selectable_value(
                        &mut choice,
                        RemovalChoice::Trash,
                        "В КОРЗИНУ WINDOWS ($I/$R)",
                    );
                    ui.selectable_value(
                        &mut choice,
                        RemovalChoice::Permanent,
                        "УДАЛИТЬ БЕЗВОЗВРАТНО",
                    );
                });
                if choice == RemovalChoice::Permanent {
                    ui.label(
                        RichText::new(
                            "Безвозвратное удаление необратимо. В корзину вернуть файлы будет нельзя.",
                        )
                        .size(12.8)
                        .color(ACCENT_BRIGHT),
                    );
                }
            } else {
                let chosen = match choice {
                    RemovalChoice::Trash => "В КОРЗИНУ WINDOWS ($I/$R)",
                    RemovalChoice::Permanent => "УДАЛИТЬ БЕЗВОЗВРАТНО",
                };
                ui.label(
                    RichText::new(format!("СПОСОБ: {chosen}  //  выбор зафиксирован"))
                        .size(12.8)
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);

            if let Some(animation) = review_animation {
                draw_media_review_animation_list(ui, &model, animation, now, thumbs, kind);
            } else {
                egui::ScrollArea::vertical()
                    .id_salt(format!("md_review_scroll_{}", kind.cache_key()))
                    .max_height(470.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for group_index in 0..model.groups.len() {
                            if model.groups[group_index].selected.is_empty() {
                                continue;
                            }
                            let group_number = group_index + 1;
                            let total_in_group = model.groups[group_index].files.len();
                            let remaining_names: Vec<String> = model.groups[group_index]
                                .files
                                .iter()
                                .enumerate()
                                .filter(|(index, _)| {
                                    !model.groups[group_index].selected.contains(index)
                                })
                                .map(|(_, file)| file_name(&file.info.path))
                                .take(3)
                                .collect();
                            let remaining_text = if remaining_names.is_empty() {
                                "НЕ ВЫБРАНО — НЕЛЬЗЯ УДАЛИТЬ ВСЮ ГРУППУ".to_string()
                            } else {
                                remaining_names.join(", ")
                            };
                            Frame::new()
                                .fill(BG)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(CornerRadius::ZERO)
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("ГРУППА {group_number}"))
                                                .size(14.5)
                                                .color(TEXT)
                                                .strong(),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "  //  ОСТАЁТСЯ: {remaining_text}  //  файлов в группе: {total_in_group}"
                                            ))
                                            .size(12.8)
                                            .color(if remaining_names.is_empty() {
                                                ACCENT_BRIGHT
                                            } else {
                                                MUTED
                                            }),
                                        );
                                    });
                                    let mut indices: Vec<usize> = model.groups[group_index]
                                        .selected
                                        .iter()
                                        .copied()
                                        .collect();
                                    indices.sort_unstable();
                                    for file_index in indices {
                                        if !model.groups[group_index]
                                            .selected
                                            .contains(&file_index)
                                        {
                                            continue;
                                        }
                                        let Some(file) = model.groups[group_index]
                                            .files
                                            .get(file_index)
                                            .cloned()
                                        else {
                                            continue;
                                        };
                                        let path = file.info.path.clone();
                                        let mut keep_marked = true;
                                        ui.horizontal(|ui| {
                                            if ui
                                                .checkbox(
                                                    &mut keep_marked,
                                                    RichText::new("УДАЛИТЬ")
                                                        .size(12.8)
                                                        .color(ACCENT_BRIGHT),
                                                )
                                                .changed()
                                                && !keep_marked
                                            {
                                                model.groups[group_index]
                                                    .selected
                                                    .remove(&file_index);
                                                staged_messages.push(format!(
                                                    "Снята отметка: {}",
                                                    file_name(&path)
                                                ));
                                            }
                                            let preview = thumbs.get(&path);
                                            media_preview_thumb(
                                                ui,
                                                preview,
                                                vec2(THUMB_WIDTH as f32, THUMB_HEIGHT as f32),
                                                kind,
                                                None,
                                            );
                                            let meta = file
                                                .meta
                                                .as_ref()
                                                .or_else(|| review_preview_meta(preview));
                                            let (first, second) = media_review_lines(&file, meta);
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(file_name(&path))
                                                        .size(14.0)
                                                        .color(TEXT)
                                                        .strong(),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{first}  //  {second}"
                                                    ))
                                                    .size(12.8)
                                                    .color(MUTED),
                                                );
                                                if let Some(MediaMeta::Music(meta)) = meta {
                                                    let artist_title = match (
                                                        meta.artist.is_empty(),
                                                        meta.title.is_empty(),
                                                    ) {
                                                        (false, false) => {
                                                            format!("{} — {}", meta.artist, meta.title)
                                                        }
                                                        (false, true) => meta.artist.clone(),
                                                        (true, false) => meta.title.clone(),
                                                        (true, true) => "теги не указаны".into(),
                                                    };
                                                    ui.label(
                                                        RichText::new(artist_title)
                                                            .size(12.8)
                                                            .color(TEXT),
                                                    );
                                                }
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(path.display().to_string())
                                                            .size(12.0)
                                                            .color(MUTED),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        });
                                        ui.add_space(4.0);
                                    }
                                });
                            ui.add_space(8.0);
                        }
                    });
            }
            ui.add_space(4.0);
            draw_hrule(ui);
            ui.add_space(4.0);
            let selected_now = model.selected_count();
            let selected_now_bytes = model.selected_bytes();
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "ИТОГО К УДАЛЕНИЮ: {selected_now}  //  {}",
                            format_size(selected_now_bytes)
                        ))
                        .size(14.5)
                        .color(if selected_now > 0 { TEXT } else { MUTED })
                        .strong(),
                    );
                    if selected_now == 0 {
                        ui.label(
                            RichText::new(
                                "Все отметки сняты — закройте окно, чтобы ничего не удалять.",
                            )
                            .size(12.8)
                            .color(MUTED),
                        );
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(animation) = review_animation {
                        let progress = ((now - animation.started)
                            / f64::from(REVIEW_FINISH_SECONDS))
                            .clamp(0.0, 1.0);
                        ui.label(
                            RichText::new(format!(
                                "ПОДГОТОВКА УДАЛЕНИЯ  //  {:.0}%",
                                progress * 100.0
                            ))
                            .size(13.5)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                        );
                    } else {
                        if cut_button(
                            ui,
                            &format!("ПОДТВЕРДИТЬ УДАЛЕНИЕ ({selected_now})"),
                            ACCENT,
                            WHITE,
                            true,
                            selected_now > 0,
                        )
                        .clicked()
                        {
                            confirm = true;
                        }
                        if outline_button(ui, "← НАЗАД").clicked() {
                            close = true;
                        }
                    }
                });
            });
        });
        if response.should_close() && review_animation.is_none() {
            close = true;
        }
    }
    state.result = Some(model);
    state.removal_choice = choice;
    if confirm && review_animation.is_none() {
        if !staged_messages.is_empty() {
            set_media_status(state, staged_messages.join("; "), false);
        }
        if app.config.animations == AnimationMode::Full {
            let total_cards = state
                .result
                .as_ref()
                .map_or(0, MediaScanModel::selected_count);
            state.review_finish = Some(ReviewFinishAnimation {
                started: now,
                total_cards,
            });
        } else {
            state.review_open = false;
        }
        start_media_delete(app, state, ctx);
        ctx.request_repaint();
    } else if close && review_animation.is_none() {
        state.review_open = false;
    }
}

fn draw_media_review_animation_list(
    ui: &mut Ui,
    model: &MediaScanModel,
    animation: ReviewFinishAnimation,
    now: f64,
    thumbs: &HashMap<PathBuf, MediaPreviewState>,
    kind: MediaKind,
) {
    let elapsed = (now - animation.started).max(0.0) as f32;
    let total = animation.total_cards.max(1);
    let seed_bits = animation.started.to_bits();
    let ceremony_seed = (seed_bits as u32) ^ ((seed_bits >> 32) as u32).rotate_left(7);
    let mut order = 0_usize;
    egui::ScrollArea::vertical()
        .id_salt(format!("md_review_animation_scroll_{}", kind.cache_key()))
        .max_height(470.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (group_index, group) in model.groups.iter().enumerate() {
                if group.selected.is_empty() {
                    continue;
                }
                let mut indices: Vec<usize> = group
                    .selected
                    .iter()
                    .copied()
                    .filter(|&index| index < group.files.len())
                    .collect();
                indices.sort_unstable();
                for file_index in indices {
                    let file = &group.files[file_index];
                    let timing =
                        fx::review_card_timing_seeded(elapsed, order, total, ceremony_seed);
                    draw_media_review_animation_card(
                        ui,
                        group_index,
                        group.kind,
                        file,
                        thumbs.get(&file.info.path),
                        timing,
                    );
                    order += 1;
                }
            }
        });
}

fn draw_media_review_animation_card(
    ui: &mut Ui,
    group_index: usize,
    kind: GroupKind,
    file: &MediaFile,
    preview: Option<&MediaPreviewState>,
    timing: fx::ReviewCardTiming,
) {
    const BASE_HEIGHT: f32 = 92.0;
    let height = BASE_HEIGHT * (1.0 - timing.collapse);
    if height <= 1.5 || timing.fade <= 0.002 {
        return;
    }
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    // Микро-отдача строки в момент удара клинка: сдвигается только
    // отрисовка, выделенная область и вёрстка остаются прежними.
    let rect = rect.translate(fx::impact_shake(timing.local * fx::REVIEW_CARD_SECONDS));
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let fade = timing.fade;
    painter.rect_filled(
        rect,
        CornerRadius::ZERO,
        fx::fade(Color32::from_rgb(25, 20, 24), fade),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, fx::fade(BORDER, fade)),
        egui::StrokeKind::Inside,
    );
    let accent_bar = Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
    painter.rect_filled(accent_bar, CornerRadius::ZERO, fx::blood(0.90 * fade));

    let thumb_rect = Rect::from_min_size(
        pos2(rect.left() + 12.0, rect.top() + 10.0),
        vec2(128.0, 72.0),
    );
    match preview {
        Some(MediaPreviewState::Ready { texture, .. }) => {
            painter.image(
                texture.id(),
                thumb_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                fx::fade(WHITE, fade),
            );
        }
        _ => {
            painter.rect_filled(thumb_rect, CornerRadius::ZERO, fx::fade(BG, fade));
            painter.rect_stroke(
                thumb_rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, fx::fade(BORDER, fade)),
                egui::StrokeKind::Inside,
            );
            painter.text(
                thumb_rect.center(),
                Align2::CENTER_CENTER,
                "…",
                FontId::proportional(16.0),
                fx::fade(MUTED, fade),
            );
        }
    }

    let text_x = thumb_rect.right() + 14.0;
    painter.text(
        pos2(text_x, rect.top() + 11.0),
        Align2::LEFT_TOP,
        format!(
            "ГРУППА {:02}  //  {}",
            group_index + 1,
            match kind {
                GroupKind::Exact => "ТОЧНЫЙ ДУБЛИКАТ",
                GroupKind::Similar => "ПОХОЖАЯ ВЕРСИЯ",
            }
        ),
        FontId::proportional(11.5),
        fx::fade(ACCENT_BRIGHT, fade),
    );
    painter.text(
        pos2(text_x, rect.top() + 27.0),
        Align2::LEFT_TOP,
        file_name(&file.info.path),
        FontId::proportional(14.0),
        fx::fade(TEXT, fade),
    );
    let (first, second) = media_review_lines(file, file.meta.as_ref());
    painter.text(
        pos2(text_x, rect.top() + 49.0),
        Align2::LEFT_TOP,
        format!("{first}  //  {second}"),
        FontId::proportional(12.0),
        fx::fade(MUTED, fade),
    );
    // След клинка обрезается карточкой, брызги вылетают за её пределы
    // в пределах области прокрутки; разрез считается по полной высоте строки.
    let cut_rect = Rect::from_min_size(rect.min, vec2(width, BASE_HEIGHT));
    fx::paint_blade_slash_at(
        ui.painter(),
        cut_rect,
        timing.slash,
        fade,
        timing.local,
        timing.seed,
    );
    ui.add_space(8.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    fn file_info(name: &str, size: u64, modified: u64) -> FileInfo {
        FileInfo {
            path: PathBuf::from(format!(r"C:\media\{name}")),
            size,
            modified: UNIX_EPOCH + Duration::from_secs(modified),
        }
    }

    fn photo_file(name: &str, size: u64, width: u32, height: u32) -> MediaFile {
        MediaFile {
            info: file_info(name, size, 10),
            meta: Some(MediaMeta::Photo(PhotoMeta {
                width,
                height,
                format: "PNG".into(),
                dhash: Some(0),
            })),
        }
    }

    fn music_file(
        name: &str,
        size: u64,
        format: &str,
        bitrate_kbps: u32,
        sample_rate: u32,
    ) -> MediaFile {
        MediaFile {
            info: file_info(name, size, 10),
            meta: Some(MediaMeta::Music(MusicMeta {
                duration_sec: 180.0,
                bitrate_kbps,
                sample_rate,
                channels: 2,
                artist: "Artist".into(),
                title: "Song".into(),
                album: "Album".into(),
                cover: None,
                format: format.into(),
            })),
        }
    }

    #[test]
    fn media_extension_parser_is_tab_specific() {
        assert_eq!(
            parse_media_extensions(".JPG, png; webp JPG", MediaKind::Photo).unwrap(),
            ["jpg", "png", "webp"]
        );
        assert_eq!(
            parse_media_extensions("FLAC, mp3, .m4a", MediaKind::Music).unwrap(),
            ["flac", "mp3", "m4a"]
        );
        assert!(parse_media_extensions("exe", MediaKind::Photo).is_err());
        assert!(parse_media_extensions("png", MediaKind::Music).is_err());
        assert!(parse_media_extensions("mp3", MediaKind::Photo).is_err());
    }

    #[test]
    fn empty_media_sources_warn_instead_of_starting_scan() {
        let ctx = egui::Context::default();
        let mut app = super::super::demo_app();
        let mut state = MediaTabState::new(MediaKind::Photo, TabConfig::photo_defaults());
        state.config.folders.clear();

        start_media_scan(&mut app, &mut state, &ctx);

        assert!(
            !state.scanning,
            "пустой список источников не запускает обход"
        );
        assert!(state.scan_progress.is_none());
        let status = state.status.as_ref().expect("должно быть предупреждение");
        assert!(status.error);
        assert_eq!(
            status.text,
            "Выберите хотя бы один диск или папку в блоке „Источники“ слева"
        );
    }

    #[test]
    fn scan_trigger_survives_detached_tab_state_for_photo_music_documents() {
        for kind in [MediaKind::Photo, MediaKind::Music, MediaKind::Documents] {
            let dir = unique_temp_dir(&format!("scan_trigger_{}", kind.cache_key()));
            match kind {
                MediaKind::Photo => {
                    let original = dir.join("original.png");
                    image::DynamicImage::ImageRgba8(test_pattern(32, 24))
                        .save(&original)
                        .unwrap();
                    fs::copy(&original, dir.join("copy.png")).unwrap();
                }
                MediaKind::Music => {
                    let track = wav_bytes(8000, 1);
                    fs::write(dir.join("track.wav"), &track).unwrap();
                    fs::write(dir.join("track-copy.wav"), &track).unwrap();
                }
                MediaKind::Documents => {
                    fs::write(dir.join("document.txt"), b"same document").unwrap();
                    fs::write(dir.join("document-copy.txt"), b"same document").unwrap();
                }
                MediaKind::Video => unreachable!("видео проверяется отдельным конвейером"),
            }

            let ctx = egui::Context::default();
            let mut app = demo_app();
            app.config_writes_enabled = false;
            // Кадр отрисовки вкладки: состояние изъято, в слоте — заглушка.
            let mut state = app.take_media_tab(kind);
            state.config.folders = vec![dir.clone()];
            state.config.extensions.clear();
            state.config.mode = SearchMode::Exact;
            state.config.min_size_kb = 0.0;
            state.config.include_hidden = false;
            assert!(
                app.media_state_mut(kind)
                    .is_some_and(|slot| !slot.scanning && slot.scan_progress.is_none()),
                "перед кликом слот вкладки должен содержать неактивную заглушку"
            );

            request_media_scan(&mut app, &mut state, &ctx);

            assert!(
                state.scanning,
                "{}: сканирование должно начаться",
                kind.label()
            );
            assert!(state.scan_progress.is_some());
            assert_eq!(state.active_scan_id, state.next_scan_id);

            // Возврат состояния вкладки в приложение, как в конце кадра.
            app.put_media_tab(state);
            assert!(
                app.media_state_mut(kind).is_some_and(|slot| slot.scanning),
                "{}: флаг сканирования не должен теряться при возврате состояния",
                kind.label()
            );

            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let (id, outcome, cancelled) = loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "{}: фоновый обход не завершился вовремя",
                    kind.label()
                );
                match app.rx.recv_timeout(remaining) {
                    Ok(UiMessage::MediaScanFinished {
                        tab,
                        id,
                        outcome,
                        cancelled,
                    }) if tab == kind => break (id, outcome, cancelled),
                    Ok(_) => continue,
                    Err(error) => {
                        panic!("{}: нет сообщения о завершении: {error:?}", kind.label())
                    }
                }
            };
            assert!(!cancelled);
            assert_eq!(
                id,
                app.media_state_mut(kind).unwrap().active_scan_id,
                "{}: результат не должен отбрасываться как устаревший",
                kind.label()
            );
            let model = outcome.unwrap_or_else(|error| {
                panic!("{}: ошибка фонового сканирования: {error}", kind.label())
            });
            assert_eq!(
                model.groups.len(),
                1,
                "{}: временная папка должна дать одну группу дубликатов",
                kind.label()
            );
            assert_eq!(model.groups[0].files.len(), 2);

            handle_scan_finished(&mut app, kind, id, Ok(model), false, &ctx);
            assert!(
                !app.media_state_mut(kind).unwrap().scanning,
                "{}: после обработки результата сканирование должно завершиться",
                kind.label()
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn photo_similar_group_marks_best_resolution_then_size() {
        let files = vec![
            photo_file("small.jpg", 900, 1280, 720),
            photo_file("full-a.png", 4000, 1920, 1080),
            photo_file("full-b.png", 5000, 1920, 1080),
        ];
        let group = MediaGroup::from_files(GroupKind::Similar, files, Some(3.0));
        assert_eq!(group.best_quality, Some(2));
        assert_eq!(media_comparison_pair(&group, 0), Some((2, 0)));
    }

    #[test]
    fn music_similar_group_marks_lossless_even_when_lossy_is_larger() {
        let files = vec![
            music_file("song.mp3", 9000, "MP3", 320, 48_000),
            music_file("song.flac", 5000, "FLAC", 900, 44_100),
            music_file("song.m4a", 3000, "M4A", 256, 44_100),
        ];
        let mut group = MediaGroup::from_files(GroupKind::Similar, files, Some(0.5));
        assert_eq!(group.best_quality, Some(1));
        group.selected.insert(0);
        group.selected.insert(2);
        // Оригинал слева — lossless; досматриваемый слабый MP3 справа.
        assert_eq!(media_comparison_pair(&group, 0), Some((1, 0)));
    }

    #[test]
    fn exact_media_comparison_keeps_oldest_remaining_copy() {
        let mut files: Vec<MediaFile> = ["old.jpg", "mid.jpg", "new.jpg"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| MediaFile {
                info: file_info(name, 100, 100 + index as u64),
                meta: None,
            })
            .collect();
        files[0].info.path = PathBuf::from(r"C:\media\old.jpg");
        let mut group = MediaGroup::from_files(GroupKind::Exact, files, None);
        assert_eq!(group.best_quality, None);
        assert_eq!(media_comparison_pair(&group, 1), Some((0, 1)));
        group.selected.insert(0);
        assert_eq!(media_comparison_pair(&group, 0), Some((1, 0)));
    }

    #[test]
    fn media_compare_winners_do_not_compare_unknown_or_cross_type_metrics() {
        let photo = MediaMeta::Photo(PhotoMeta {
            width: 800,
            height: 600,
            format: "PNG".into(),
            dhash: Some(0),
        });
        let music = MediaMeta::Music(MusicMeta {
            duration_sec: 10.0,
            bitrate_kbps: 320,
            sample_rate: 44_100,
            channels: 2,
            artist: String::new(),
            title: String::new(),
            album: String::new(),
            cover: None,
            format: "MP3".into(),
        });
        let (resolution, bitrate, size) =
            media_compare_winners(Some(&photo), 100, Some(&music), 200);
        assert_eq!(resolution, None);
        assert_eq!(bitrate, None);
        assert_eq!(size, Some(MetricSide::Right));
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("video_dupes_{tag}_{}_{nonce}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_pattern(width: u32, height: u32) -> image::RgbaImage {
        let levels = [24_u8, 232, 36, 214, 48, 226, 30, 204, 16];
        let mut image = image::RgbaImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let column = (x as usize * 9 / width as usize).min(8);
            let row_shift = (y as u8) / 16;
            let level = levels[column].saturating_add(row_shift);
            *pixel = image::Rgba([level, level.saturating_sub(10), level, 255]);
        }
        image
    }

    fn wav_bytes(sample_rate: u32, seconds: u32) -> Vec<u8> {
        let samples = sample_rate * seconds;
        let data_size = samples * 2;
        let mut wave = Vec::with_capacity(44 + data_size as usize);
        wave.extend(b"RIFF");
        wave.extend((36 + data_size).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes()); // PCM
        wave.extend(1_u16.to_le_bytes()); // mono
        wave.extend(sample_rate.to_le_bytes());
        wave.extend((sample_rate * 2).to_le_bytes());
        wave.extend(2_u16.to_le_bytes());
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend(data_size.to_le_bytes());
        for index in 0..samples {
            let value = ((index as f32 * 0.07).sin() * 9000.0) as i16;
            wave.extend(value.to_le_bytes());
        }
        wave
    }

    #[test]
    fn photo_worker_decodes_real_png_bmp_and_groups_resized_copies() {
        let dir = unique_temp_dir("photo_similar");
        let large = dir.join("original.png");
        let small = dir.join("resized.bmp");
        image::DynamicImage::ImageRgba8(test_pattern(144, 108))
            .save(&large)
            .unwrap();
        image::DynamicImage::ImageRgba8(test_pattern(48, 36))
            .save(&small)
            .unwrap();
        let progress = Progress::disabled();
        let model = run_media_scan_worker(
            MediaKind::Photo,
            vec![dir.clone()],
            Vec::new(),
            Vec::new(),
            0,
            false,
            false,
            SearchMode::Similar,
            8,
            2.0,
            &progress,
        )
        .unwrap();
        assert_eq!(model.mode, SearchMode::Similar);
        assert_eq!(model.groups.len(), 1, "errors: {:?}", model.analysis_errors);
        let group = &model.groups[0];
        assert_eq!(group.files.len(), 2);
        assert_eq!(group.best_quality, Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_photo_and_music_workers_keep_blake3_groups_separate() {
        let photo_dir = unique_temp_dir("photo_exact");
        let png = photo_dir.join("original.png");
        image::DynamicImage::ImageRgba8(test_pattern(64, 48))
            .save(&png)
            .unwrap();
        fs::copy(&png, photo_dir.join("byte-copy.png")).unwrap();
        let progress = Progress::disabled();
        let photo_model = run_media_scan_worker(
            MediaKind::Photo,
            vec![photo_dir.clone()],
            Vec::new(),
            Vec::new(),
            0,
            false,
            false,
            SearchMode::Exact,
            8,
            2.0,
            &progress,
        )
        .unwrap();
        assert_eq!(photo_model.groups.len(), 1);
        assert_eq!(photo_model.groups[0].files.len(), 2);
        let _ = fs::remove_dir_all(&photo_dir);

        let music_dir = unique_temp_dir("music_exact");
        let wav = music_dir.join("track.wav");
        fs::write(&wav, wav_bytes(8000, 1)).unwrap();
        fs::copy(&wav, music_dir.join("track-copy.wav")).unwrap();
        fs::write(music_dir.join("other.wav"), wav_bytes(8000, 2)).unwrap();
        let music_model = run_media_scan_worker(
            MediaKind::Music,
            vec![music_dir.clone()],
            Vec::new(),
            Vec::new(),
            0,
            false,
            false,
            SearchMode::Exact,
            8,
            2.0,
            &progress,
        )
        .unwrap();
        assert_eq!(music_model.groups.len(), 1);
        assert_eq!(music_model.groups[0].files.len(), 2);
        let _ = fs::remove_dir_all(&music_dir);
    }

    #[test]
    fn music_worker_reads_wav_with_lofty_and_groups_track_number_versions() {
        let dir = unique_temp_dir("music_similar");
        fs::write(dir.join("01. Same Song.wav"), wav_bytes(8000, 2)).unwrap();
        fs::write(dir.join("Same Song.wav"), wav_bytes(8000, 2)).unwrap();
        fs::write(dir.join("Different Song.wav"), wav_bytes(8000, 2)).unwrap();
        fs::write(dir.join("Too Long.wav"), wav_bytes(8000, 5)).unwrap();
        let progress = Progress::disabled();
        let model = run_media_scan_worker(
            MediaKind::Music,
            vec![dir.clone()],
            Vec::new(),
            Vec::new(),
            0,
            false,
            false,
            SearchMode::Similar,
            8,
            0.5,
            &progress,
        )
        .unwrap();
        assert_eq!(model.mode, SearchMode::Similar);
        assert_eq!(model.groups.len(), 1, "errors: {:?}", model.analysis_errors);
        let group = &model.groups[0];
        assert_eq!(group.files.len(), 2);
        assert!(group.best_quality.is_some());
        let meta = match group.files[0].meta.as_ref().unwrap() {
            MediaMeta::Music(meta) => meta,
            _ => panic!("ожидались музыкальные метаданные"),
        };
        assert!((meta.duration_sec - 2.0).abs() < 0.05);
        assert_eq!(meta.sample_rate, 8000);
        assert_eq!(meta.channels, 1);
        assert_eq!(meta.format, "WAV");
        assert!(meta.bitrate_kbps > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_music_worker_keeps_unparseable_renamed_audio_by_blake3() {
        let dir = unique_temp_dir("music_exact_unparseable");
        let bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom\xff\xfb\x90\x64broken";
        fs::write(dir.join("renamed-original.mp3"), bytes).unwrap();
        fs::copy(
            dir.join("renamed-original.mp3"),
            dir.join("renamed-copy.mp3"),
        )
        .unwrap();
        let progress = Progress::disabled();
        let model = run_media_scan_worker(
            MediaKind::Music,
            vec![dir.clone()],
            Vec::new(),
            Vec::new(),
            0,
            false,
            false,
            SearchMode::Exact,
            8,
            2.0,
            &progress,
        )
        .unwrap();
        assert_eq!(model.mode, SearchMode::Exact);
        assert_eq!(model.failed_analysis, 0);
        assert_eq!(model.groups.len(), 1);
        assert_eq!(model.groups[0].files.len(), 2);
        assert!(model.groups[0].files.iter().all(|file| file.meta.is_none()));
        let _ = fs::remove_dir_all(&dir);
    }
}
