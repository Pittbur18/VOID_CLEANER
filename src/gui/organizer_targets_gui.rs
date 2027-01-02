//! Вкладка «СОРТИРОВКА»: целевые папки с вариациями имён, источники,
//! список кандидатов с ручным одобрением, Inspector и безопасный перенос.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use super::*;
use crate::media::MediaKind;
use crate::organizer_targets as organizer;
use crate::organizer_targets::{
    Candidate, LayoutDecision, MoveOutcome, MoveRequest, MusicLayout, OrganizerConfig,
    OrganizerLayout, OrganizerMode, OrganizerScan, OrganizerTarget, PhotoLayout, UndoOutcome,
};

pub(super) struct OrganizerTabState {
    pub targets: Vec<OrganizerTarget>,
    keyword_edits: Vec<String>,
    pub sources: Vec<PathBuf>,
    /// Видео, фото, музыка.
    pub include: [bool; 3],
    pub candidates: Vec<Candidate>,
    /// Выбранная целевая папка для каждого кандидата (None — конфликт не решён).
    pub assignments: Vec<Option<usize>>,
    pub approved: Vec<bool>,
    pub selected: Option<usize>,
    pub scanning: bool,
    pub scan_cancel: Option<Arc<AtomicBool>>,
    pub moving: bool,
    pub undo_busy: bool,
    pub scan_id: u64,
    pub previews: HashMap<PathBuf, PreviewState>,
    pub thumbs: HashMap<PathBuf, PreviewState>,
    pub preview_queue: VecDeque<PreviewJob>,
    pub last_move: Option<MoveOutcome>,
    pub cut_started: Option<f64>,
    pub cut_seed: u32,
    pub status: Option<(String, bool)>,
    pub scanned: u64,
    pub errors: u64,
    /// Был ли хотя бы один запуск поиска (нужен, чтобы не показывать пустую
    /// панель кандидатов до первого сканирования).
    pub has_scanned: bool,
    pub charts: charts::ChartsState,
    pub target_filter: Option<usize>,
    /// Целевые папки, у которых список вариаций имени раскрыт полностью.
    pub expanded_variations: HashSet<usize>,
    /// Выбранный режим раскладки (сохраняется в конфигурации).
    pub mode: OrganizerMode,
    pub photo_layout: PhotoLayout,
    pub music_layout: MusicLayout,
    /// Назначения кандидатов последнего сканирования в режимах по метаданным.
    /// Пустая карта — результаты получены прежним разбором имени.
    pub scan_layouts: HashMap<PathBuf, LayoutDecision>,
    /// Живая телеметрия текущего поиска (файлы, скорость, ETA).
    pub scan_progress: Option<Arc<organizer::ScanTelemetry>>,
    pub scan_started: Option<std::time::Instant>,
}

impl OrganizerTabState {
    pub(super) fn new(config: &OrganizerConfig) -> Self {
        Self {
            targets: config.targets.clone(),
            keyword_edits: config
                .targets
                .iter()
                .map(|target| target.custom_keywords.join(", "))
                .collect(),
            sources: config.sources.clone(),
            include: [
                config.include_video,
                config.include_photo,
                config.include_music,
            ],
            candidates: Vec::new(),
            assignments: Vec::new(),
            approved: Vec::new(),
            selected: None,
            scanning: false,
            scan_cancel: None,
            moving: false,
            undo_busy: false,
            scan_id: 0,
            previews: HashMap::new(),
            thumbs: HashMap::new(),
            preview_queue: VecDeque::new(),
            last_move: None,
            cut_started: None,
            cut_seed: 0,
            status: None,
            scanned: 0,
            errors: 0,
            has_scanned: false,
            charts: charts::ChartsState::default(),
            target_filter: None,
            expanded_variations: HashSet::new(),
            mode: config.mode,
            photo_layout: config.photo_layout,
            music_layout: config.music_layout,
            scan_layouts: HashMap::new(),
            scan_progress: None,
            scan_started: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.scanning || self.moving || self.undo_busy
    }

    pub(super) fn is_scan_cancelling(&self) -> bool {
        cancel_flag_set(&self.scan_cancel)
    }

    pub(super) fn cancel_scan(&mut self) {
        if let Some(flag) = &self.scan_cancel {
            flag.store(true, Ordering::Relaxed);
        }
        self.status = Some(("Остановка поиска…".to_string(), false));
    }

    pub fn apply_keyword_edits(&mut self) {
        self.keyword_edits.resize(self.targets.len(), String::new());
        for (index, target) in self.targets.iter_mut().enumerate() {
            let text = self.keyword_edits[index].clone();
            target.custom_keywords = text
                .split([',', ';', '\n'])
                .map(str::trim)
                .filter(|piece| !piece.is_empty())
                .map(str::to_string)
                .collect();
        }
    }

    pub fn to_config(&self) -> OrganizerConfig {
        OrganizerConfig {
            targets: self.targets.clone(),
            sources: self.sources.clone(),
            include_video: self.include[0],
            include_photo: self.include[1],
            include_music: self.include[2],
            mode: self.mode,
            photo_layout: self.photo_layout,
            music_layout: self.music_layout,
        }
    }

    fn layout(&self) -> OrganizerLayout {
        OrganizerLayout {
            mode: self.mode,
            photo: self.photo_layout,
            music: self.music_layout,
        }
    }

    /// После смены режима/шаблона старые кандидаты становятся недействительными:
    /// их назначения вычислялись по другим правилам. Журнал последнего переноса
    /// (Undo) намеренно сохраняется.
    fn reset_results_after_layout_change(&mut self) {
        self.candidates.clear();
        self.assignments.clear();
        self.approved.clear();
        self.selected = None;
        self.previews.clear();
        self.thumbs.clear();
        self.preview_queue.clear();
        self.scan_layouts.clear();
        self.target_filter = None;
        self.scanned = 0;
        self.errors = 0;
        self.status = Some((
            "Режим или шаблон сортировки изменён. Запустите «НАЙТИ СОВПАДЕНИЯ» заново.".to_string(),
            false,
        ));
    }

    fn selected_kinds(&self) -> Vec<MediaKind> {
        MediaKind::ALL
            .iter()
            .enumerate()
            .filter(|(index, _)| self.include[*index])
            .map(|(_, kind)| *kind)
            .collect()
    }

    fn add_target(&mut self, path: PathBuf) {
        let key = path.to_string_lossy().to_lowercase();
        if self
            .targets
            .iter()
            .any(|target| target.path.to_string_lossy().to_lowercase() == key)
        {
            return;
        }
        self.targets.push(OrganizerTarget {
            path,
            custom_keywords: Vec::new(),
        });
        self.keyword_edits.push(String::new());
    }

    fn remove_target(&mut self, index: usize) {
        if index >= self.targets.len() {
            return;
        }
        self.targets.remove(index);
        self.keyword_edits.remove(index);
        for assignment in &mut self.assignments {
            *assignment = match *assignment {
                Some(value) if value == index => None,
                Some(value) if value > index => Some(value - 1),
                other => other,
            };
        }
        for (position, assignment) in self.assignments.iter().enumerate() {
            if assignment.is_none() && position < self.approved.len() {
                self.approved[position] = false;
            }
        }
        self.target_filter = match self.target_filter {
            Some(value) if value == index => None,
            Some(value) if value > index => Some(value - 1),
            other => other,
        };
        self.expanded_variations = self
            .expanded_variations
            .drain()
            .filter_map(|value| match value.cmp(&index) {
                std::cmp::Ordering::Less => Some(value),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(value - 1),
            })
            .collect();
        for candidate in &mut self.candidates {
            candidate.matched_targets.retain(|target| *target != index);
            for target in &mut candidate.matched_targets {
                if *target > index {
                    *target -= 1;
                }
            }
        }
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.scanning
            || self.moving
            || self.undo_busy
            || self
                .cut_started
                .is_some_and(|started| (now - started) < f64::from(SCAN_CUT_SECONDS))
    }
}

// ---------------------------------------------------------------------------
// Фоновые операции
// ---------------------------------------------------------------------------

pub(super) fn pump_previews(app: &mut VideoDupesApp, ctx: &egui::Context) {
    while app.preview_in_flight < PREVIEW_WORKERS {
        let Some(job) = app.organizer.preview_queue.pop_front() else {
            break;
        };
        app.preview_in_flight += 1;
        let tx = app.tx.clone();
        let ctx = ctx.clone();
        let tools = app.media_tools.clone();
        std::thread::spawn(move || {
            let (width, height) = if job.thumbnail {
                (THUMB_WIDTH, THUMB_HEIGHT)
            } else {
                (similar::PREVIEW_WIDTH, similar::PREVIEW_HEIGHT)
            };
            let result = similar::load_preview_sized(tools.as_ref(), &job.path, width, height);
            let _ = tx.send(UiMessage::OrganizerPreviewReady {
                path: job.path,
                thumbnail: job.thumbnail,
                result,
            });
            ctx.request_repaint();
        });
    }
}

pub(super) fn handle_preview_ready(
    app: &mut VideoDupesApp,
    path: PathBuf,
    thumbnail: bool,
    result: Result<PreviewImage, String>,
    ctx: &egui::Context,
) {
    app.preview_in_flight = app.preview_in_flight.saturating_sub(1);
    let state = match result {
        Ok(image) => {
            let PreviewImage {
                width,
                height,
                rgba,
                meta,
            } = image;
            let image =
                egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
            let texture = ctx.load_texture(
                format!("org-preview:{}:{}", thumbnail, path.display()),
                image,
                egui::TextureOptions::LINEAR,
            );
            PreviewState::Ready { texture, meta }
        }
        Err(error) => PreviewState::Failed(error),
    };
    let target = if thumbnail {
        &mut app.organizer.thumbs
    } else {
        &mut app.organizer.previews
    };
    if target.contains_key(&path) {
        target.insert(path, state);
    }
    ctx.request_repaint();
}

fn ensure_org_preview(state: &mut OrganizerTabState, path: &Path, thumbnail: bool) {
    let target = if thumbnail {
        &mut state.thumbs
    } else {
        &mut state.previews
    };
    if target.contains_key(path) {
        return;
    }
    target.insert(path.to_path_buf(), PreviewState::Loading);
    state.preview_queue.push_back(PreviewJob {
        path: path.to_path_buf(),
        thumbnail,
    });
}

pub(super) fn handle_scan_finished(
    app: &mut VideoDupesApp,
    id: u64,
    scan: OrganizerScan,
    ctx: &egui::Context,
) {
    if id != app.organizer.scan_id {
        return;
    }
    app.organizer.scanning = false;
    app.organizer.scan_progress = None;
    app.organizer.scan_started = None;
    let cancelled = app
        .organizer
        .scan_cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled {
        app.organizer.status = Some(("Поиск совпадений отменён.".to_string(), false));
        ctx.request_repaint();
        return;
    }
    app.organizer.scanned = scan.scanned;
    app.organizer.errors = scan.errors;
    app.organizer.candidates = scan.candidates;
    app.organizer.scan_layouts = scan.layouts;
    let count = app.organizer.candidates.len();
    app.organizer.assignments = vec![None; count];
    app.organizer.approved = vec![false; count];
    app.organizer.target_filter = None;
    let mut conflicts = 0_usize;
    for (index, candidate) in app.organizer.candidates.iter().enumerate() {
        if candidate.matched_targets.len() == 1 {
            app.organizer.assignments[index] = Some(candidate.matched_targets[0]);
            app.organizer.approved[index] = true;
        } else {
            conflicts += 1;
        }
    }
    app.organizer.selected = (count > 0).then_some(0);
    for index in 0..count.min(48) {
        let path = app.organizer.candidates[index].path.clone();
        ensure_org_preview(&mut app.organizer, &path, true);
    }
    if let Some(index) = app.organizer.selected {
        let path = app.organizer.candidates[index].path.clone();
        ensure_org_preview(&mut app.organizer, &path, false);
    }
    let skipped = if scan.skipped_no_layout > 0 {
        let example = scan
            .skip_reasons
            .first()
            .map(|reason| format!(" (например, {reason})"))
            .unwrap_or_default();
        format!(
            " Пропущено без пригодных метаданных: {}{example}.",
            scan.skipped_no_layout
        )
    } else {
        String::new()
    };
    app.organizer.status = Some((
        if count == 0 {
            format!(
                "Совпадений не найдено. Просмотрено файлов: {}; ошибок обхода: {}.{skipped}",
                scan.scanned, scan.errors
            )
        } else {
            format!(
                "Найдено файлов: {count}; конфликтов: {conflicts}; просмотрено: {}; ошибок обхода: {}.{skipped}",
                scan.scanned, scan.errors
            )
        },
        scan.skipped_no_layout > 0 && count == 0,
    ));
    app.play_sound(SoundEvent::ScanComplete);
    app.queue_scan_toast(
        ctx,
        AppTab::SortTargets,
        "ПОИСК ПО ЦЕЛЕВЫМ ПАПКАМ ЗАВЕРШЁН",
        format!(
            "Кандидатов: {count} · просмотрено: {} · ошибок: {}",
            app.organizer.scanned, app.organizer.errors
        ),
    );
    ctx.request_repaint();
}

pub(super) fn handle_move_finished(
    app: &mut VideoDupesApp,
    outcome: MoveOutcome,
    ctx: &egui::Context,
) {
    app.organizer.moving = false;
    let now = ctx.input(|input| input.time);
    if app.config.animations == AnimationMode::Full {
        app.organizer.cut_started = Some(now);
        app.organizer.cut_seed = fx::next_cut_seed();
    }
    let mut done: HashSet<PathBuf> = HashSet::new();
    for record in &outcome.moved {
        done.insert(record.source.clone());
    }
    for (source, _) in &outcome.duplicates {
        done.insert(source.clone());
    }
    app.organizer
        .scan_layouts
        .retain(|path, _| !done.contains(path));
    let old_candidates = std::mem::take(&mut app.organizer.candidates);
    let old_assignments = std::mem::take(&mut app.organizer.assignments);
    let old_approved = std::mem::take(&mut app.organizer.approved);
    let mut selected_path = app.organizer.selected.and_then(|index| {
        old_candidates
            .get(index)
            .map(|candidate| candidate.path.clone())
    });
    let mut new_candidates = Vec::new();
    let mut new_assignments = Vec::new();
    let mut new_approved = Vec::new();
    for ((candidate, assignment), approved) in old_candidates
        .into_iter()
        .zip(old_assignments)
        .zip(old_approved)
    {
        if done.contains(&candidate.path) {
            continue;
        }
        new_candidates.push(candidate);
        new_assignments.push(assignment);
        new_approved.push(approved);
    }
    app.organizer.candidates = new_candidates;
    app.organizer.assignments = new_assignments;
    app.organizer.approved = new_approved;
    app.organizer.selected = selected_path
        .take()
        .and_then(|path| {
            app.organizer
                .candidates
                .iter()
                .position(|candidate| candidate.path == path)
        })
        .or_else(|| (!app.organizer.candidates.is_empty()).then_some(0));
    let errors = outcome.errors.len();
    let summary = format!(
        "Перенос завершён: перенесено {}; уже есть в папке (дубликат) — {}; переименовано — {}; ошибок — {}.",
        outcome.moved.len(),
        outcome.duplicates.len(),
        outcome.renamed,
        errors
    );
    app.organizer.status = Some((summary.clone(), errors > 0));
    app.set_status(summary, errors > 0);
    let moved_any =
        !outcome.moved.is_empty() || !outcome.duplicates.is_empty() || outcome.renamed > 0;
    app.play_sound(if errors > 0 || !moved_any {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    app.organizer.last_move = Some(outcome);
    ctx.request_repaint();
}

pub(super) fn handle_undo_finished(
    app: &mut VideoDupesApp,
    outcome: UndoOutcome,
    ctx: &egui::Context,
) {
    app.organizer.undo_busy = false;
    let failed = outcome.failed_records.len();
    let text = format!(
        "Отмена переноса: возвращено файлов — {}; не удалось вернуть — {}.",
        outcome.restored, failed
    );
    let mut clear_last = false;
    if let Some(last) = app.organizer.last_move.as_mut() {
        last.moved = outcome.failed_records;
        if last.moved.is_empty() && failed == 0 {
            clear_last = true;
        }
    }
    if clear_last {
        app.organizer.last_move = None;
    }
    if outcome.restored > 0 {
        start_scan(app, ctx);
    }
    app.organizer.status = Some((text.clone(), failed > 0));
    app.set_status(text, failed > 0);
    app.play_sound(if failed > 0 || outcome.restored == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    ctx.request_repaint();
}

fn start_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.organizer.is_busy() {
        return;
    }
    app.organizer.apply_keyword_edits();
    if app.organizer.targets.is_empty() {
        app.organizer.status = Some(("Добавьте хотя бы одну целевую папку.".to_string(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if app.organizer.sources.is_empty() {
        app.organizer.status = Some((
            "Добавьте хотя бы одну исходную папку или диск для поиска.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let kinds = app.organizer.selected_kinds();
    if kinds.is_empty() {
        app.organizer.status = Some((
            "Выберите хотя бы один тип файлов: Видео, Фото или Музыка.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    match app.organizer.mode {
        OrganizerMode::PhotoByDate if !app.organizer.include[1] => {
            app.organizer.status = Some((
                "Для сортировки фото по дате включите тип файлов «ФОТО».".to_string(),
                true,
            ));
            app.play_sound(SoundEvent::Warning);
            return;
        }
        OrganizerMode::MusicByTags if !app.organizer.include[2] => {
            app.organizer.status = Some((
                "Для сортировки музыки по тегам включите тип файлов «МУЗЫКА».".to_string(),
                true,
            ));
            app.play_sound(SoundEvent::Warning);
            return;
        }
        _ => {}
    }
    app.organizer.scan_id += 1;
    let id = app.organizer.scan_id;
    app.organizer.scanning = true;
    app.organizer.has_scanned = true;
    app.organizer.candidates.clear();
    app.organizer.assignments.clear();
    app.organizer.approved.clear();
    app.organizer.selected = None;
    app.organizer.previews.clear();
    app.organizer.thumbs.clear();
    app.organizer.preview_queue.clear();
    app.organizer.scan_layouts.clear();
    app.organizer.status = None;
    let sources = effective_scan_roots(&app.organizer.sources);
    let targets = app.organizer.targets.clone();
    let layout = app.organizer.layout();
    let cancel = Arc::new(AtomicBool::new(false));
    app.organizer.scan_cancel = Some(cancel.clone());
    let telemetry = Arc::new(organizer::ScanTelemetry::default());
    app.organizer.scan_progress = Some(telemetry.clone());
    app.organizer.scan_started = Some(std::time::Instant::now());
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let scan = organizer::scan_candidates_with_layout_progress(
            &sources, &targets, &kinds, layout, cancel, telemetry,
        );
        let _ = tx.send(UiMessage::OrganizerScanFinished {
            id,
            scan: Box::new(scan),
        });
        ctx.request_repaint();
    });
}

fn start_move(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.organizer.is_busy() {
        return;
    }
    let mut requests = Vec::new();
    let mut invalid_destinations = 0_usize;
    for index in 0..app.organizer.candidates.len() {
        if !app.organizer.approved.get(index).copied().unwrap_or(false) {
            continue;
        }
        let Some(target_index) = app.organizer.assignments.get(index).copied().flatten() else {
            continue;
        };
        let Some(target) = app.organizer.targets.get(target_index) else {
            continue;
        };
        let source = app.organizer.candidates[index].path.clone();
        // В режимах по метаданным target_dir — это цель + вычисленные подпапки,
        // а имя файла передаётся отдельно (оно уже очищено при сканировании).
        let (target_dir, target_name) =
            if let Some(decision) = app.organizer.scan_layouts.get(&source) {
                match organizer::resolve_destination(&target.path, &decision.relative) {
                    Some((directory, file_name)) => (directory, Some(file_name)),
                    None => {
                        invalid_destinations += 1;
                        continue;
                    }
                }
            } else {
                (target.path.clone(), None)
            };
        requests.push(MoveRequest {
            source,
            target_dir,
            target_name,
        });
    }
    if invalid_destinations > 0 {
        app.organizer.status = Some((
            format!(
                "Не удалось вычислить безопасное назначение для {invalid_destinations} файл(ов). Запустите поиск заново."
            ),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if requests.is_empty() {
        app.organizer.status = Some((
            "Одобрите хотя бы один файл с выбранной целевой папкой.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    app.organizer.moving = true;
    app.organizer.cut_started = None;
    app.organizer.status = Some((
        format!("Перенос одобренных файлов: {}…", requests.len()),
        false,
    ));
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome = organizer::execute_moves(&requests);
        let _ = tx.send(UiMessage::OrganizerMoveFinished(Box::new(outcome)));
        ctx.request_repaint();
    });
}

fn start_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    if app.organizer.is_busy() {
        return;
    }
    let Some(last) = app.organizer.last_move.as_ref() else {
        return;
    };
    if last.moved.is_empty() {
        app.organizer.status = Some((
            "Отменять нечего: перенесённых файлов нет.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    let records = last.moved.clone();
    app.organizer.undo_busy = true;
    app.organizer.status = Some(("Возврат файлов на исходные места…".to_string(), false));
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let outcome = organizer::undo_moves(&records);
        let _ = tx.send(UiMessage::OrganizerUndoFinished(Box::new(outcome)));
        ctx.request_repaint();
    });
}

// ---------------------------------------------------------------------------
// Отрисовка вкладки
// ---------------------------------------------------------------------------

pub(super) fn paint_cut(ctx: &egui::Context, app: &VideoDupesApp) {
    if app.config.animations != AnimationMode::Full {
        return;
    }
    let Some(started) = app.organizer.cut_started else {
        return;
    };
    let now = ctx.input(|input| input.time);
    let elapsed = (now - started) as f32;
    if !(0.0..SCAN_CUT_SECONDS).contains(&elapsed) {
        return;
    }
    let rect = ctx.screen_rect();
    let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_org_cut"));
    let painter = ctx.layer_painter(layer).with_clip_rect(rect);
    fx::paint_scan_cut(&painter, rect, elapsed, app.organizer.cut_seed);
}

fn show_sort_charts(ui: &mut Ui, app: &mut VideoDupesApp) {
    let now = ui.input(|input| input.time);
    let animate = app.config.animations == AnimationMode::Full;
    let target_total = app.organizer.targets.len();
    let mut filter = app
        .organizer
        .target_filter
        .filter(|index| *index < target_total);
    app.organizer.target_filter = filter;
    let targets: Vec<(String, String)> = app
        .organizer
        .targets
        .iter()
        .map(|target| {
            let name = target
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.path.display().to_string());
            (name, target.path.display().to_string())
        })
        .collect();
    let mut counts = vec![0_usize; target_total];
    let mut bytes = vec![0_u64; target_total];
    let mut unassigned = 0_usize;
    let mut assigned = 0_usize;
    for (index, candidate) in app.organizer.candidates.iter().enumerate() {
        match app
            .organizer
            .assignments
            .get(index)
            .copied()
            .flatten()
            .filter(|target| *target < target_total)
        {
            Some(target_index) => {
                counts[target_index] += 1;
                bytes[target_index] = bytes[target_index].saturating_add(candidate.size);
                assigned += 1;
            }
            None => unassigned += 1,
        }
    }
    let total_bytes: u64 = bytes.iter().sum();
    let visible = app.organizer.charts.factor(now, animate) > 0.002;
    if targets.is_empty() || app.organizer.candidates.is_empty() {
        if visible {
            render_charts_empty_state(ui, "ПО ЦЕЛЕВЫМ ПАПКАМ");
            ui.add_space(9.0);
        }
        return;
    }
    let height = 222.0;
    let mut clicked: Option<usize> = None;
    let _ = charts::panel(
        ui,
        &app.organizer.charts,
        now,
        animate,
        height,
        |ui, grow| {
            charts::card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    charts::caption(
                        ui,
                        "РАСПРЕДЕЛЕНИЕ ПО ЦЕЛЕВЫМ ПАПКАМ // КЛИК — ФИЛЬТР СПИСКА",
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "НАЗНАЧЕНО: {assigned}  ·  БЕЗ ЦЕЛИ: {unassigned}"
                            ))
                            .size(11.5)
                            .color(if unassigned > 0 { ACCENT_BRIGHT } else { MUTED })
                            .strong(),
                        );
                    });
                });
                let data: Vec<charts::BarDatum> = targets
                    .iter()
                    .enumerate()
                    .map(|(index, (name, path))| charts::BarDatum {
                        label: name.clone(),
                        value: bytes[index] as f64,
                        value_text: format!("{} ф.", counts[index]),
                        details: vec![
                            path.clone(),
                            format!("Файлов: {}", counts[index]),
                            format!("Объём: {}", format_size(bytes[index])),
                            format!(
                                "Доля назначенного объёма: {:.1}%",
                                charts::share_percent(bytes[index] as f64, total_bytes as f64)
                            ),
                            if filter == Some(index) {
                                "Фильтр включён — клик снимет его".into()
                            } else {
                                "Клик — показать в списке файлы этой целевой папки".into()
                            },
                        ],
                        active: filter == Some(index),
                    })
                    .collect();
                if let Some(index) = charts::bars(ui, "sort_targets", &data, 164.0, grow) {
                    clicked = Some(index);
                }
            });
        },
    );
    if let Some(index) = clicked {
        filter = if filter == Some(index) {
            None
        } else {
            Some(index)
        };
        app.organizer.target_filter = filter;
    }
    if visible {
        ui.add_space(9.0);
    }
}

pub(super) fn show_organizer_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut add_target = false;
    let mut start_scan_clicked = false;
    let mut start_move_clicked = false;
    let mut start_undo_clicked = false;
    let mut cancel_clicked = false;
    let mut remove_target: Option<usize> = None;

    // Геометрия левой и правой панелей один в один повторяет «БИТЫЕ ФАЙЛЫ»:
    // exact_width 288/344, одинаковые внешние поля и верхний Y-отступ.
    egui::SidePanel::left("vd_org_settings_panel")
        .exact_width(LEFT_SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            ui.set_width(ui.available_width());
            show_left_panel(ui, app, &mut start_scan_clicked, &mut cancel_clicked);
        });
    egui::SidePanel::right("vd_org_inspector_panel")
        .exact_width(RIGHT_INSPECTOR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(10, 10)),
        )
        .show(ctx, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            show_inspector(ui, app, width);
        });
    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG).inner_margin(Margin {
            left: 18,
            right: 18,
            top: 0,
            bottom: 16,
        }))
        .show(ctx, |ui| {
            ui.set_max_width(ui.available_width());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            render_center_subtab_bar(app, ui, ctx);
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(RichText::new("СОРТИРОВКА").size(18.0).color(WHITE).strong());
                    ui.label(
                        RichText::new(
                            "СБОР ФАЙЛОВ ПО ИМЕНИ ИЛИ МЕТАДАННЫМ  //  РУЧНОЕ ОДОБРЕНИЕ  //  БЕЗ ПЕРЕЗАПИСИ",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(8.0);
            show_sort_charts(ui, app);
            let width = ui.available_width().max(160.0);
            show_center_panel(
                ui,
                app,
                width,
                &mut add_target,
                &mut remove_target,
                &mut cancel_clicked,
                &mut start_move_clicked,
                &mut start_undo_clicked,
            );
        });

    let editing_targets_allowed = !app.organizer.is_busy();
    if add_target && editing_targets_allowed {
        let existing_targets: Vec<PathBuf> = app
            .organizer
            .targets
            .iter()
            .map(|target| target.path.clone())
            .collect();
        if let Some(folder) = pick_folder_for_drive(
            "Выберите целевую папку",
            app.organizer.sources.as_slice(),
            app.last_clicked_drive.as_deref(),
            &existing_targets,
        ) {
            app.organizer.add_target(folder);
            app.config_dirty = true;
        }
    }
    if let Some(index) = remove_target.filter(|_| editing_targets_allowed) {
        app.organizer.remove_target(index);
        // Сразу синхронизируем конфигурацию с рабочим состоянием и сохраняем
        // её, чтобы удалённая целевая папка не вернулась после перезапуска.
        app.config.organizer = app.organizer.to_config();
        app.config_dirty = true;
        app.save_config_silently();
    }
    if start_scan_clicked {
        app.config_dirty = true;
        app.request_scan(ctx, start_scan);
    }
    if cancel_clicked {
        app.organizer.cancel_scan();
    }
    if start_move_clicked {
        start_move(app, ctx);
    }
    if start_undo_clicked {
        start_undo(app, ctx);
    }
}

/// Круглый значок «?» с подсказкой по наведению (вместо серых абзацев).
fn org_help_badge(ui: &mut Ui, text: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    let hovered = response.hovered();
    painter.circle_filled(
        center,
        7.5,
        if hovered {
            Color32::from_rgb(0x5A, 0x12, 0x1B)
        } else {
            Color32::from_rgb(0x2A, 0x0F, 0x14)
        },
    );
    painter.circle_stroke(center, 7.5, Stroke::new(1.0_f32, ACCENT_BRIGHT));
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        "?",
        FontId::proportional(10.0),
        Color32::from_rgb(255, 205, 210),
    );
    response.on_hover_text(text)
}

/// Карточка секции с заголовком и компактным crimson-бейджем `[?]`.
fn organizer_info_card(ui: &mut Ui, title: &str, help: &str, add_contents: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                ui.label(RichText::new(title).size(12.0).color(WHITE).strong());
                ui.add_space(6.0);
                org_help_badge(ui, help);
            });
            ui.add_space(6.0);
            add_contents(ui);
        });
}

fn org_setting_title(ui: &mut Ui, title: &str, help: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
        ui.label(RichText::new(title).size(11.5).color(MUTED).strong());
        org_help_badge(ui, help);
    });
}

/// Кликабельная «пилюля» настройки: активная — с красной рамкой и заливкой.
fn org_pill_button(
    ui: &mut Ui,
    label: &str,
    active: bool,
    enabled: bool,
    width: f32,
) -> egui::Response {
    let fill = if !enabled {
        Color32::from_rgb(22, 18, 22)
    } else if active {
        Color32::from_rgb(70, 16, 22)
    } else {
        Color32::from_rgb(20, 18, 22)
    };
    let stroke = if active {
        Stroke::new(1.2_f32, ACCENT_BRIGHT)
    } else {
        Stroke::new(1.0_f32, BORDER)
    };
    let text_color = if !enabled {
        MUTED
    } else if active {
        WHITE
    } else {
        TEXT
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(11.2).color(text_color).strong())
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(12))
            .min_size(vec2(width, 27.0)),
    )
}

#[allow(clippy::too_many_arguments)]
fn show_left_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    start_scan_clicked: &mut bool,
    cancel_clicked: &mut bool,
) {
    let busy = app.organizer.is_busy();
    let can_scan = !busy
        && !app.organizer.targets.is_empty()
        && !app.organizer.sources.is_empty()
        && app.organizer.include.iter().any(|value| *value);
    let cancelling = app.organizer.is_scan_cancelling();
    let scanning = app.organizer.scanning;
    let moving = app.organizer.moving;
    let status = app.organizer.status.clone();

    settings_shell(
        ui,
        "КОНФИГУРАЦИЯ",
        "СОРТИРОВКА // ИСТОЧНИКИ · РЕЖИМ · ПОИСК",
        "vd_org_left",
        |ui| {
            // 1) ВЕРХ: источники — та же сетка дисков 2×2, что и в «Дубликатах».
            config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
                let drives = app.drives.clone();
                let sources_changed = source_picker_block(
                    ui,
                    "vd_org_drive_chips",
                    &drives,
                    &mut app.organizer.sources,
                    "Выберите исходную папку или диск",
                    !busy,
                    &mut app.last_clicked_drive,
                );
                if sources_changed && !busy {
                    app.config_dirty = true;
                }
            });

            // 2) НИЖЕ: режим сортировки и шаблон — компактные пилюли с «(?)».
            organizer_info_card(
                ui,
                "РЕЖИМ СОРТИРОВКИ",
                "По имени: имя файла сверяется со склонениями, уменьшительными формами, транслитерацией и синонимами целевой папки.\nФото по дате: сортировка по EXIF DateTimeOriginal или времени изменения файла.\nМузыка по тегам: сортировка по Исполнителю и Альбому.\nФайлы внутри самих целевых папок пропускаются.",
                |ui| {
                    let mut mode = app.organizer.mode;
                    let mut photo_layout = app.organizer.photo_layout;
                    let mut music_layout = app.organizer.music_layout;
                    ui.add_enabled_ui(!busy, |ui| {
                        org_setting_title(
                            ui,
                            "РЕЖИМ",
                            "По имени: имя файла сверяется со склонениями, уменьшительными формами, транслитерацией и синонимами целевой папки.\nФото по дате: сортировка по EXIF DateTimeOriginal или времени изменения файла.\nМузыка по тегам: сортировка по Исполнителю и Альбому.",
                        );
                        let width = ui.available_width().max(120.0);
                        for option in OrganizerMode::ALL {
                            let option_label = match option {
                                OrganizerMode::Keywords => "ПО ИМЕНИ / СИНОНИМАМ",
                                other => other.label(),
                            };
                            if org_pill_button(ui, option_label, mode == option, true, width).clicked()
                            {
                                mode = option;
                            }
                        }
                        ui.add_space(4.0);
                        match mode {
                            OrganizerMode::Keywords => {}
                            OrganizerMode::PhotoByDate => {
                                org_setting_title(
                                    ui,
                                    "ШАБЛОН ФОТО",
                                    "Дата: EXIF DateTimeOriginal; если тега нет или он битый — время изменения файла. Нужны включённые ФОТО.",
                                );
                                for option in PhotoLayout::ALL {
                                    let label =
                                        format!("{}  —  {}", option.label(), option.template());
                                    if org_pill_button(
                                        ui,
                                        &label,
                                        photo_layout == option,
                                        true,
                                        width,
                                    )
                                    .clicked()
                                    {
                                        photo_layout = option;
                                    }
                                }
                            }
                            OrganizerMode::MusicByTags => {
                                org_setting_title(
                                    ui,
                                    "ШАБЛОН МУЗЫКИ",
                                    "Теги: Исполнитель и Альбом. Пустые или непригодные теги — файл в корень цели под своим именем. Нужны включённые МУЗЫКА.",
                                );
                                for option in MusicLayout::ALL {
                                    let label =
                                        format!("{}  —  {}", option.label(), option.template());
                                    if org_pill_button(
                                        ui,
                                        &label,
                                        music_layout == option,
                                        true,
                                        width,
                                    )
                                    .clicked()
                                    {
                                        music_layout = option;
                                    }
                                }
                            }
                        }
                    });
                    if mode != app.organizer.mode
                        || photo_layout != app.organizer.photo_layout
                        || music_layout != app.organizer.music_layout
                    {
                        app.organizer.mode = mode;
                        app.organizer.photo_layout = photo_layout;
                        app.organizer.music_layout = music_layout;
                        app.config_dirty = true;
                        if !busy {
                            app.organizer.reset_results_after_layout_change();
                        }
                    }
                },
            );

            config_card_icon(ui, Some(CardIcon::Filters), "ТИПЫ ФАЙЛОВ", |ui| {
                org_setting_title(
                    ui,
                    "ЧТО ИСКАТЬ",
                    "Файлы внутри самих целевых папок пропускаются. Совпадение — только по целому токену имени.",
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                    for (index, kind) in MediaKind::ALL.iter().enumerate() {
                        let active = app.organizer.include[index];
                        let width = 78.0;
                        if org_pill_button(ui, kind.label(), active, !busy, width).clicked() {
                            app.organizer.include[index] = !active;
                            app.config_dirty = true;
                        }
                    }
                });
            });
        },
        |ui| {
            // 3) НИЗ: статус и индикаторы над кнопкой запуска поиска.
            if scanning {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(13.5));
                    ui.label(
                        RichText::new(if cancelling {
                            "ОСТАНОВКА ПОИСКА…"
                        } else {
                            "ИДЁТ ПОИСК КАНДИДАТОВ…"
                        })
                        .size(11.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                    );
                });
            } else if moving {
                ui.label(
                    RichText::new("ИДЁТ ПЕРЕНОС ФАЙЛОВ…")
                        .size(11.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
            }
            if let Some((text, error)) = status {
                ui.label(RichText::new(text).size(10.5).color(if error {
                    Color32::from_rgb(222, 150, 130)
                } else {
                    TEXT
                }));
            }
            ui.add_space(10.0);
            let (label, enabled) = if scanning {
                if cancelling {
                    ("ОСТАНОВКА…", false)
                } else {
                    ("■ ОСТАНОВИТЬ ПОИСК", true)
                }
            } else {
                ("НАЙТИ СОВПАДЕНИЯ", can_scan)
            };
            let response = cut_button_full(ui, label, ACCENT, WHITE, true, enabled);
            let clicked = if !scanning && !can_scan {
                response
                    .on_hover_text(
                        "Добавьте целевую папку, выберите источник и хотя бы один тип файлов.",
                    )
                    .clicked()
            } else {
                response.clicked()
            };
            if clicked {
                if scanning {
                    *cancel_clicked = true;
                } else {
                    *start_scan_clicked = true;
                }
            }
        },
    );
}

/// Крупная кнопка выбора целевой папки: высота 34 px, красная акцентная рамка.
fn accent_add_button(ui: &mut Ui, label: &str, width: f32, enabled: bool) -> egui::Response {
    let width = width.max(80.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 34.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        Color32::from_rgb(24, 18, 22)
    } else if hovered {
        Color32::from_rgb(66, 15, 22)
    } else {
        Color32::from_rgb(26, 15, 20)
    };
    let stroke = if enabled { ACCENT_BRIGHT } else { CARD_BORDER };
    let color = if enabled { WHITE } else { MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.8), color);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    let total = galley.size().x + 18.0;
    let start_x = rect.center().x - total * 0.5;
    let plus = pos2(start_x + 4.0, rect.center().y);
    painter.line_segment(
        [plus + vec2(-4.5, 0.0), plus + vec2(4.5, 0.0)],
        Stroke::new(1.5_f32, ACCENT_BRIGHT),
    );
    painter.line_segment(
        [plus + vec2(0.0, -4.5), plus + vec2(0.0, 4.5)],
        Stroke::new(1.5_f32, ACCENT_BRIGHT),
    );
    painter.galley(
        pos2(start_x + 16.0, rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Кнопка удаления целевой папки: тёмно-бордовая с чёткой crimson-рамкой.
fn remove_target_button(ui: &mut Ui) -> egui::Response {
    let label = "✕ УБРАТЬ";
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(10.5), WHITE);
    let size = vec2(galley.size().x + 22.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let fill = if hovered {
        Color32::from_rgb(0xA8, 0x20, 0x30)
    } else {
        Color32::from_rgb(0x1C, 0x0B, 0x0E)
    };
    let stroke = if hovered {
        Color32::from_rgb(0xE0, 0x30, 0x40)
    } else {
        Color32::from_rgb(0x7E, 0x19, 0x24)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        if hovered {
            WHITE
        } else {
            Color32::from_rgb(0xF2, 0xD7, 0xD9)
        },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn target_card(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    index: usize,
    width: f32,
    remove_target: &mut Option<usize>,
) {
    let path = app.organizer.targets[index].path.clone();
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let generated = organizer::generate_keywords(&name);
    const COLLAPSED_VARIATIONS: usize = 5;
    let expanded = app.organizer.expanded_variations.contains(&index);
    let shown_variations = if expanded {
        generated.len()
    } else {
        generated.len().min(COLLAPSED_VARIATIONS)
    };
    let mut toggle_expanded = false;
    let mut remove_clicked = false;

    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            let content_width = (width - 28.0).max(80.0);
            ui.set_width(content_width);
            ui.set_max_width(content_width);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(7.0, 0.0);
                let (icon, _) = ui.allocate_exact_size(vec2(25.0, 20.0), Sense::hover());
                fx::paint_folder_icon(ui.painter(), icon, ACCENT_BRIGHT, 1.4);
                let name_w = (content_width - 25.0 - 7.0 - 96.0).max(60.0);
                ui.add_sized(
                    vec2(name_w, 20.0),
                    egui::Label::new(RichText::new(name).size(13.5).color(WHITE).strong())
                        .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if remove_target_button(ui)
                        .on_hover_text("Убрать целевую папку")
                        .clicked()
                    {
                        remove_clicked = true;
                    }
                });
            });
            ui.add(
                egui::Label::new(
                    RichText::new(path.display().to_string())
                        .size(10.8)
                        .color(MUTED),
                )
                .truncate(),
            )
            .on_hover_text(path.display().to_string());
            ui.add_space(1.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("ВАРИАЦИИ ИМЕНИ ({})", generated.len()))
                        .size(10.8)
                        .color(MUTED)
                        .strong(),
                );
                if generated.len() > COLLAPSED_VARIATIONS {
                    let toggle_text = if expanded {
                        "СВЕРНУТЬ".to_owned()
                    } else {
                        format!("+ ещё {}", generated.len() - COLLAPSED_VARIATIONS)
                    };
                    let toggle =
                        egui::Button::new(RichText::new(toggle_text).size(10.8).color(MUTED))
                            .frame(false)
                            .min_size(vec2(0.0, 16.0));
                    if ui
                        .add(toggle)
                        .on_hover_text(if expanded {
                            "Скрыть дополнительные вариации"
                        } else {
                            "Показать все вариации"
                        })
                        .clicked()
                    {
                        toggle_expanded = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                for variation in &generated[..shown_variations] {
                    Frame::new()
                        .fill(CARD)
                        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(variation)
                                        .size(11.0)
                                        .color(Color32::from_rgb(172, 174, 188)),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        });
                }
            });
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("СВОИ СИНОНИМЫ:")
                        .size(10.5)
                        .color(MUTED)
                        .strong(),
                );
                let response = ui.add(
                    egui::TextEdit::singleline(&mut app.organizer.keyword_edits[index])
                        .desired_width(ui.available_width())
                        .hint_text("синоним 1, псевдоним, доп. слово")
                        .text_color(TEXT)
                        .font(FontId::proportional(12.0))
                        .margin(Margin::symmetric(6, 3)),
                );
                if response.changed() {
                    app.config_dirty = true;
                }
            });
        });

    if toggle_expanded {
        if expanded {
            app.organizer.expanded_variations.remove(&index);
        } else {
            app.organizer.expanded_variations.insert(index);
        }
    }
    if remove_clicked {
        *remove_target = Some(index);
    }
}

#[allow(clippy::too_many_arguments)]
fn show_center_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    add_target: &mut bool,
    remove_target: &mut Option<usize>,
    cancel_clicked: &mut bool,
    start_move_clicked: &mut bool,
    start_undo_clicked: &mut bool,
) {
    let busy = app.organizer.is_busy();
    // Верх центральной колонки: целевые папки (перенесено из левой панели).
    show_targets_center_card(ui, app, width, add_target, remove_target, busy);
    ui.add_space(10.0);

    // Нижняя панель действий закреплена под содержимым центра.
    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::LEFT), |ui| {
        ui.set_width(width);
        show_sort_action_bar(ui, app, width, start_move_clicked, start_undo_clicked);
        ui.add_space(8.0);
        let content_h = ui.available_height().max(140.0);
        ui.allocate_ui_with_layout(
            vec2(width, content_h),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                show_targets_results(ui, app, width, cancel_clicked);
            },
        );
    });
}

/// Широкая карточка «ЦЕЛЕВЫЕ ПАПКИ» в центре: выбор папок, карточки
/// с морфологией/транслитерацией и пользовательскими синонимами.
fn show_targets_center_card(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    add_target: &mut bool,
    remove_target: &mut Option<usize>,
    busy: bool,
) {
    let inner = (width - 28.0).max(120.0);
    organizer_info_card(
        ui,
        "ЦЕЛЕВЫЕ ПАПКИ (КУДА СКЛАДЫВАТЬ)",
        "Программа берёт имя папки и сама строит склонения, уменьшительные формы и транслитерацию. В карточке папки можно добавить свои слова-синонимы.\nФайлы внутри целевых папок пропускаются. Перенос выполняется только для одобренных строк, без перезаписи; последний перенос можно отменить.",
        |ui| {
            if accent_add_button(ui, "ВЫБРАТЬ ЦЕЛЕВУЮ ПАПКУ", inner - 28.0, !busy).clicked()
            {
                *add_target = true;
            }
            if app.organizer.targets.is_empty() {
                show_empty_targets_onboarding(ui);
            }
            let target_count = app.organizer.targets.len();
            let card_width = (ui.available_width() - 2.0).max(100.0);
            if target_count > 0 {
                style_thin_scroll(ui);
                egui::ScrollArea::vertical()
                    .id_salt("vd_org_targets_center")
                    .auto_shrink([false, true])
                    .max_height(260.0)
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        ui.set_width(card_width);
                        for index in 0..target_count {
                            target_card(ui, app, index, card_width, remove_target);
                            ui.add_space(8.0);
                        }
                    });
            }
        },
    );
}

/// Понятная стартовая карточка, пока не выбрана ни одна целевая папка.
fn show_empty_targets_onboarding(ui: &mut Ui) {
    ui.add_space(8.0);
    let card = Frame::new()
        .fill(Color32::from_rgb(18, 22, 31))
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin {
            left: 16,
            right: 14,
            top: 12,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            ui.label(
                RichText::new("ЦЕЛЕВЫЕ ПАПКИ НЕ ВЫБРАНЫ // КАК ЭТО РАБОТАЕТ")
                    .size(12.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Нажмите «+ ВЫБРАТЬ ЦЕЛЕВУЮ ПАПКУ» выше и укажите папки, куда нужно разложить файлы (например: «Учеба», «Музыка», «Документы», «Работа»). Программа сама построит падежи, склонения и транслитерацию имени папки и найдёт подходящие файлы на выбранных дисках.",
                    )
                    .size(11.8)
                    .color(TEXT),
                )
                .wrap(),
            );
            ui.add_space(3.0);
            onboarding_example_row(
                ui,
                "Пример 1: Папка «Отпуск» → найдёт «отпуск_2025.mp4», «Фото_из_отпуска.jpg», «otpusk_bilet.pdf»",
                TEXT,
            );
            onboarding_example_row(
                ui,
                "Пример 2: Папка «Курсовая» → найдёт «курсовая_финал.docx», «kursovaya_pravki.pdf»",
                TEXT,
            );
            onboarding_example_row(
                ui,
                "Совет: в карточку добавленной папки можно вписать свои слова-синонимы через запятую.",
                MUTED,
            );
        });
    // Вертикальная crimson-полоса слева, как маркер секции.
    let rect = card.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 1.0),
            pos2(rect.left() + 4.0, rect.bottom() - 1.0),
        ),
        CornerRadius::same(1),
        ACCENT_BRIGHT,
    );
}

fn onboarding_example_row(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(Color32::from_rgb(23, 27, 38))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 43, 57)))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(text).size(11.2).color(color)).wrap());
        });
}

/// Закреплённая нижняя панель центра: перенос одобренных и Undo.
fn show_sort_action_bar(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    start_move_clicked: &mut bool,
    start_undo_clicked: &mut bool,
) {
    let busy = app.organizer.is_busy();
    let approved_count = app
        .organizer
        .approved
        .iter()
        .filter(|value| **value)
        .count();
    let can_move = approved_count > 0 && !busy;
    let undo_available = app.organizer.last_move.is_some();
    let can_edit = !busy && !app.organizer.candidates.is_empty();
    let mut approve_all = false;
    let mut clear_all = false;
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(120.0));
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ОЧЕРЕДЬ ПЕРЕНОСА")
                        .size(12.0)
                        .color(WHITE)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("ОДОБРЕНО: {approved_count}"))
                            .size(11.0)
                            .color(if approved_count > 0 {
                                ACCENT_BRIGHT
                            } else {
                                MUTED
                            })
                            .strong(),
                    );
                });
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                let button_w = ((ui.available_width() - 8.0) / 2.0).max(120.0);
                if cut_button_sized(
                    ui,
                    "ОДОБРИТЬ ВСЕ",
                    Some(button_w),
                    Color32::from_rgb(28, 24, 30),
                    WHITE,
                    false,
                    can_edit,
                )
                .clicked()
                {
                    approve_all = true;
                }
                if cut_button_sized(
                    ui,
                    "СНЯТЬ ВЫДЕЛЕНИЕ",
                    Some(button_w),
                    Color32::from_rgb(28, 24, 30),
                    WHITE,
                    false,
                    can_edit,
                )
                .clicked()
                {
                    clear_all = true;
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let buttons = if undo_available { 2.0 } else { 1.0 };
                let button_w =
                    ((ui.available_width() - 8.0 * (buttons - 1.0)) / buttons).max(120.0);
                if cut_button_sized(
                    ui,
                    &format!("ПЕРЕМЕСТИТЬ ОДОБРЕННЫЕ ({approved_count})"),
                    Some(button_w),
                    ACCENT_BRIGHT,
                    WHITE,
                    true,
                    can_move,
                )
                .clicked()
                {
                    *start_move_clicked = true;
                }
                if undo_available
                    && cut_button_sized(
                        ui,
                        "↩ ОТМЕНИТЬ (UNDO)",
                        Some(button_w),
                        Color32::from_rgb(56, 22, 26),
                        WHITE,
                        false,
                        !busy,
                    )
                    .clicked()
                {
                    *start_undo_clicked = true;
                }
            });
        });
    if approve_all {
        for index in 0..app.organizer.candidates.len() {
            app.organizer.approved[index] = app.organizer.assignments[index].is_some();
        }
    }
    if clear_all {
        app.organizer.approved.fill(false);
    }
}

/// Содержимое центра под карточкой целевых папок: сводка переноса,
/// прогресс поиска и либо шаги, либо таблица кандидатов.
fn show_targets_results(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    cancel_clicked: &mut bool,
) {
    if let Some(outcome) = app.organizer.last_move.clone() {
        show_move_summary(ui, &outcome, width);
        ui.add_space(8.0);
    }
    if let Some((text, error)) = app.organizer.status.clone() {
        ui.add(
            egui::Label::new(RichText::new(text).size(11.5).color(if error {
                Color32::from_rgb(222, 150, 130)
            } else {
                TEXT
            }))
            .wrap()
            .selectable(error),
        );
        ui.add_space(4.0);
    }
    let count = app.organizer.candidates.len();
    let mut target_filter = app
        .organizer
        .target_filter
        .filter(|index| *index < app.organizer.targets.len());
    app.organizer.target_filter = target_filter;
    let conflicts = app
        .organizer
        .candidates
        .iter()
        .filter(|candidate| candidate.is_conflict())
        .count();
    let scanning = app.organizer.scanning;
    let has_scanned = app.organizer.has_scanned;
    let show_toolbar = count > 0 || has_scanned;

    if scanning {
        show_org_progress(ui, app, width, cancel_clicked);
        ui.add_space(10.0);
    }

    if show_toolbar {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("НАЙДЕННЫЕ КАНДИДАТЫ ({count})"))
                    .size(15.0)
                    .color(WHITE)
                    .strong(),
            );
            org_help_badge(
                ui,
                "Список файлов, чьё имя совпало с вариациями целевых папок.\nОдобрите нужные строки и выберите целевую папку для конфликтов. Перенос выполняется только для одобренных строк, без перезаписи существующих файлов.",
            );
            if conflicts > 0 {
                ui.label(
                    RichText::new(format!("КОНФЛИКТОВ: {conflicts}"))
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("ПРОСМОТРЕНО: {}", app.organizer.scanned))
                        .size(11.5)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(8.0);
        if let Some(target_index) = target_filter {
            let target_name = app
                .organizer
                .targets
                .get(target_index)
                .map(|target| {
                    target
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| target.path.display().to_string())
                })
                .unwrap_or_else(|| "ЦЕЛЕВАЯ ПАПКА".into());
            Frame::new()
                .fill(Color32::from_rgb(29, 17, 22))
                .stroke(Stroke::new(1.0_f32, ACCENT))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("ФИЛЬТР ЦЕЛИ: {target_name}"))
                                .size(12.0)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if outline_button(ui, "× СБРОС").clicked() {
                                target_filter = None;
                            }
                        });
                    });
                });
            app.organizer.target_filter = target_filter;
            ui.add_space(6.0);
        }
        ui.add_space(10.0);
    }

    if count == 0 {
        let custom_sources = custom_source_folders(&app.organizer.sources);
        if !scanning && !has_scanned && !custom_sources.is_empty() {
            ui.add_space(8.0);
            render_selected_folders_showcase(ui, &custom_sources, &mut app.folder_showcase);
        } else {
            show_targets_intro(ui);
        }
        return;
    }
    let visible_count = app
        .organizer
        .candidates
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            target_filter.is_none_or(|target| {
                app.organizer.assignments.get(*index).copied().flatten() == Some(target)
            })
        })
        .count();
    if target_filter.is_some() && visible_count == 0 {
        ui.add_space(12.0);
        ui.label(
            RichText::new(format!(
                "В выбранной цели пока нет назначенных кандидатов. Снимите фильтр, чтобы увидеть все {count} файлов."
            ))
            .size(12.8)
            .color(MUTED),
        );
        return;
    }

    draw_hrule(ui);
    ui.add_space(6.0);
    // Заголовок таблицы повторяет геометрию колонок candidate_row.
    let metadata_mode = !app.organizer.scan_layouts.is_empty();
    let right_w = if conflicts > 0 { 204.0 } else { 176.0 };
    let match_w = if metadata_mode { 164.0_f32 } else { 122.0 };
    let header = |ui: &mut Ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            ui.add_space(26.0);
            ui.add_space(108.0 + 8.0);
            let fixed = 26.0 + 108.0 + 8.0 + 8.0 + match_w + 14.0 + right_w + 14.0;
            let info_w = (width - fixed - 20.0).max(100.0);
            ui.allocate_ui_with_layout(
                vec2(info_w, 20.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new("ФАЙЛ").size(11.5).color(MUTED).strong());
                },
            );
            ui.add_space(8.0);
            ui.allocate_ui_with_layout(
                vec2(match_w, 20.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(if metadata_mode {
                            "МЕТАДАННЫЕ"
                        } else {
                            "СОВПАДЕНИЕ"
                        })
                        .size(11.5)
                        .color(MUTED)
                        .strong(),
                    );
                },
            );
            ui.add_space(14.0);
            ui.allocate_ui_with_layout(
                vec2(right_w, 20.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("ЦЕЛЕВАЯ ПАПКА")
                            .size(11.5)
                            .color(MUTED)
                            .strong(),
                    );
                },
            );
        });
    };
    header(ui);
    ui.add_space(4.0);

    style_thin_scroll(ui);
    egui::ScrollArea::vertical()
        .id_salt("vd_org_candidates")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            restore_content_visuals(ui);
            ui.set_width(width);
            ui.spacing_mut().item_spacing = vec2(0.0, 8.0);
            for index in 0..app.organizer.candidates.len() {
                if let Some(target) = target_filter {
                    if app.organizer.assignments.get(index).copied().flatten() != Some(target) {
                        continue;
                    }
                }
                candidate_row(ui, app, index, width);
            }
        });
}

/// Короткая прескановая подсказка без громоздкой карточки шагов.
fn show_targets_intro(ui: &mut Ui) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(
            "Выберите источники слева и нажмите «НАЙТИ СОВПАДЕНИЯ». Найденные файлы появятся здесь.",
        )
        .size(12.0)
        .color(MUTED),
    );
}

fn format_eta(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "—".to_string();
    }
    let total = seconds.ceil() as u64;
    if total < 60 {
        format!("~{total} сек")
    } else {
        format!("~{}:{:02}", total / 60, total % 60)
    }
}

/// Центральная панель живого прогресса поиска совпадений с кнопкой остановки.
fn show_org_progress(ui: &mut Ui, app: &VideoDupesApp, width: f32, cancel_clicked: &mut bool) {
    let cancelling = app.organizer.is_scan_cancelling();
    let telemetry = app.organizer.scan_progress.clone();
    let total = telemetry
        .as_ref()
        .map(|value| value.total.load(Ordering::Relaxed))
        .unwrap_or(0);
    let scanned = telemetry
        .as_ref()
        .map(|value| value.scanned.load(Ordering::Relaxed))
        .unwrap_or(0);
    let found = telemetry
        .as_ref()
        .map(|value| value.found.load(Ordering::Relaxed))
        .unwrap_or(0);
    let current = telemetry
        .as_ref()
        .map(|value| value.current_dir())
        .unwrap_or_default();
    let elapsed = app
        .organizer
        .scan_started
        .map(|started| started.elapsed().as_secs_f64())
        .unwrap_or(0.0)
        .max(0.05);
    let speed = scanned as f64 / elapsed;
    let remaining = total.saturating_sub(scanned);
    let eta = if total > 0 && speed > 0.01 {
        Some(remaining as f64 / speed)
    } else {
        None
    };
    let fraction = if total > 0 {
        (scanned as f32 / total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width((width - 30.0).max(120.0));
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new("ПОИСК СОВПАДЕНИЙ")
                            .size(14.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(if cancelling {
                            "Останавливаем обход источников…"
                        } else if total == 0 {
                            "Подсчёт файлов для оценки оставшегося времени…"
                        } else {
                            "Идёт обход источников и вычисление назначений…"
                        })
                        .size(12.0)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if cancelling {
                        "ОСТАНОВКА…"
                    } else {
                        "■ ОСТАНОВИТЬ ПОИСК"
                    };
                    if cut_button_sized(
                        ui,
                        label,
                        Some(230.0_f32.min(ui.available_width())),
                        ACCENT,
                        WHITE,
                        true,
                        !cancelling,
                    )
                    .clicked()
                    {
                        *cancel_clicked = true;
                    }
                });
            });
            ui.add_space(8.0);
            let (bar_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width().max(40.0), 9.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(
                bar_rect,
                CornerRadius::same(4),
                Color32::from_rgb(26, 20, 24),
            );
            let fill_w = bar_rect.width() * fraction;
            if fill_w > 0.0 {
                let fill_rect =
                    Rect::from_min_size(bar_rect.min, vec2(fill_w.max(6.0), bar_rect.height()));
                painter.rect_filled(fill_rect, CornerRadius::same(4), ACCENT_BRIGHT);
                let now = ui.input(|input| input.time) as f32;
                let shimmer_x = fill_rect.left() + (now * 0.8).fract() * fill_rect.width();
                let shimmer = Rect::from_min_max(
                    pos2((shimmer_x - 20.0).max(fill_rect.left()), fill_rect.top()),
                    pos2(
                        (shimmer_x + 20.0).min(fill_rect.right()),
                        fill_rect.bottom(),
                    ),
                );
                if shimmer.width() > 0.0 {
                    painter.rect_filled(
                        shimmer,
                        CornerRadius::same(4),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 38),
                    );
                }
            } else {
                // Пока идёт предварительный подсчёт файлов, показываем
                // бегущий crimson-сегмент (неопределённый прогресс).
                let now = ui.input(|input| input.time) as f32;
                let segment_w = 70.0_f32.min(bar_rect.width());
                let travel = (bar_rect.width() - segment_w).max(0.0);
                let x = bar_rect.left() + (now * 0.5).fract() * travel;
                let segment = Rect::from_min_size(
                    pos2(x, bar_rect.top()),
                    vec2(segment_w, bar_rect.height()),
                );
                painter.rect_filled(segment, CornerRadius::same(4), ACCENT_BRIGHT);
            }
            ui.add_space(7.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(14.0, 3.0);
                ui.label(
                    RichText::new(format!(
                        "Проверено файлов: {scanned}{}",
                        if total > 0 {
                            format!(" из {total}")
                        } else {
                            String::new()
                        }
                    ))
                    .size(12.0)
                    .color(WHITE)
                    .strong(),
                );
                ui.label(
                    RichText::new(format!("Найдено: {found}"))
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                ui.label(
                    RichText::new(format!("Скорость (файл/с): {speed:.1}"))
                        .size(12.0)
                        .color(TEXT),
                );
                ui.label(
                    RichText::new(format!(
                        "Осталось (ETA): {}",
                        eta.map(format_eta).unwrap_or_else(|| "—".to_string())
                    ))
                    .size(12.0)
                    .color(TEXT),
                );
            });
            if !current.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("ТЕКУЩАЯ ПАПКА: {current}"))
                            .size(10.8)
                            .color(MUTED),
                    )
                    .truncate(),
                )
                .on_hover_text(current);
            }
        });
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(80));
}

fn show_move_summary(ui: &mut Ui, outcome: &MoveOutcome, width: f32) {
    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, ACCENT))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(120.0));
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            ui.label(
                RichText::new("СВОДКА ПОСЛЕДНЕГО ПЕРЕНОСА")
                    .size(12.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.label(
                RichText::new(format!(
                    "Перенесено: {}   •   уже есть в папке (дубликат): {}   •   переименовано: {}   •   ошибок: {}",
                    outcome.moved.len(),
                    outcome.duplicates.len(),
                    outcome.renamed,
                    outcome.errors.len()
                ))
                .size(11.5)
                .color(TEXT),
            );
            for error in outcome.errors.iter().take(3) {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("⚠ {error}"))
                            .size(11.5)
                            .color(Color32::from_rgb(222, 150, 130)),
                    )
                    .wrap()
                    .selectable(true),
                );
            }
        });
}

fn candidate_row(ui: &mut Ui, app: &mut VideoDupesApp, index: usize, width: f32) {
    let Some(candidate) = app.organizer.candidates.get(index).cloned() else {
        return;
    };
    let layout = app.organizer.scan_layouts.get(&candidate.path).cloned();
    let selected = app.organizer.selected == Some(index);
    let (rect, response) = ui.allocate_exact_size(vec2(width, 92.0), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        CornerRadius::same(2),
        if selected {
            Color32::from_rgb(37, 18, 22)
        } else if hovered {
            CARD_ALT
        } else {
            CARD
        },
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, if selected { ACCENT_BRIGHT } else { CARD_BORDER }),
        egui::StrokeKind::Inside,
    );
    if selected {
        painter.rect_filled(
            Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
            CornerRadius::ZERO,
            ACCENT_BRIGHT,
        );
    }

    let path = candidate.path.clone();
    ensure_org_preview(&mut app.organizer, &path, true);
    let target_names: Vec<String> = app
        .organizer
        .targets
        .iter()
        .map(|target| {
            target
                .path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.path.display().to_string())
        })
        .collect();
    let inner = rect.shrink2(vec2(10.0, 8.0));
    let right_w = if candidate.is_conflict() {
        204.0
    } else {
        176.0
    };
    let match_w = if layout.is_some() { 164.0 } else { 122.0 };
    let column_gap = 14.0;

    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    child.spacing_mut().item_spacing = vec2(8.0, 0.0);

    let can_approve = app
        .organizer
        .assignments
        .get(index)
        .copied()
        .flatten()
        .is_some();
    let mut checked = app.organizer.approved.get(index).copied().unwrap_or(false);
    let checkbox = child.add_enabled(can_approve, egui::Checkbox::new(&mut checked, ""));
    if checkbox.changed() && index < app.organizer.approved.len() {
        app.organizer.approved[index] = checked;
    }
    checkbox.on_hover_text("Одобрить файл к переносу");

    let (thumb_rect, _) = child.allocate_exact_size(vec2(108.0, 58.0), Sense::hover());
    draw_preview(&mut child, app.organizer.thumbs.get(&path), thumb_rect);

    // Текстовая колонка занимает ровно остаток до правой колонки
    // фиксированной ширины: длинные имена обрезаются, не задевая бейдж.
    let current_gap = child.spacing().item_spacing.x;
    let info_left = child.cursor().min.x;
    let info_w =
        (inner.right() - right_w - column_gap - match_w - column_gap - info_left).max(100.0);
    child.allocate_ui_with_layout(
        vec2(info_w, inner.height()),
        Layout::top_down(Align::LEFT),
        |ui| {
            // Явно резервируем всю ширину колонки, иначе правый бейдж
            // прилипал бы к тексту и мог наехать на длинное имя файла.
            ui.set_min_size(vec2(info_w, inner.height()));
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            ui.add(
                egui::Label::new(
                    RichText::new(&candidate.name)
                        .size(14.0)
                        .color(WHITE)
                        .strong(),
                )
                .truncate(),
            )
            .on_hover_text(&candidate.name);
            ui.label(
                RichText::new(format!(
                    "{}  •  {}",
                    format_size(candidate.size),
                    candidate.kind.label()
                ))
                .size(11.5)
                .color(MUTED),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(candidate.path.display().to_string())
                        .size(11.5)
                        .color(MUTED),
                )
                .truncate(),
            )
            .on_hover_text(candidate.path.display().to_string());
        },
    );

    child.add_space((column_gap - current_gap).max(0.0));

    child.allocate_ui_with_layout(
        vec2(match_w, inner.height()),
        Layout::top_down(Align::LEFT),
        |ui| {
            ui.set_min_size(vec2(match_w, inner.height()));
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            if let Some(decision) = &layout {
                ui.label(RichText::new("МЕТАДАННЫЕ").size(10.2).color(MUTED).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(&decision.source)
                            .size(12.0)
                            .color(if candidate.is_conflict() {
                                ACCENT_BRIGHT
                            } else {
                                Color32::from_rgb(158, 220, 182)
                            })
                            .strong(),
                    )
                    .truncate(),
                )
                .on_hover_text(&decision.detail);
                ui.add(
                    egui::Label::new(RichText::new(&decision.detail).size(10.4).color(MUTED))
                        .truncate(),
                )
                .on_hover_text(&decision.detail);
            } else {
                ui.label(RichText::new("СОВПАДЕНИЕ").size(10.2).color(MUTED).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("«{}»", candidate.keyword))
                            .size(12.8)
                            .color(if candidate.is_conflict() {
                                ACCENT_BRIGHT
                            } else {
                                Color32::from_rgb(158, 220, 182)
                            })
                            .strong(),
                    )
                    .truncate(),
                )
                .on_hover_text(format!(
                    "Совпадение по ключевому слову: «{}»",
                    candidate.keyword
                ));
                ui.label(RichText::new("по имени файла").size(10.4).color(MUTED));
            }
        },
    );
    child.add_space((column_gap - current_gap).max(0.0));

    child.allocate_ui_with_layout(
        vec2(right_w, inner.height()),
        Layout::top_down(Align::RIGHT),
        |ui| {
            ui.set_min_size(vec2(right_w, inner.height()));
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            if candidate.is_conflict() {
                ui.label(
                    RichText::new("⚠ КОНФЛИКТ: 2+ ЦЕЛИ")
                        .size(11.5)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                let mut current = app.organizer.assignments.get(index).copied().flatten();
                let mut changed = false;
                let selected_text = current
                    .and_then(|target| target_names.get(target))
                    .cloned()
                    .unwrap_or_else(|| "ВЫБЕРИТЕ ПАПКУ".to_string());
                egui::ComboBox::from_id_salt(("vd_org_assign", index))
                    .selected_text(RichText::new(selected_text).size(12.8).color(TEXT))
                    .width((right_w - 4.0).max(120.0))
                    .show_ui(ui, |ui| {
                        for (target_index, name) in target_names.iter().enumerate() {
                            if ui
                                .selectable_value(&mut current, Some(target_index), name.as_str())
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    });
                if changed {
                    if index < app.organizer.assignments.len() {
                        app.organizer.assignments[index] = current;
                    }
                    if index < app.organizer.approved.len() {
                        app.organizer.approved[index] = current.is_some();
                    }
                }
                if current.is_none() {
                    ui.label(
                        RichText::new("галочка снята по умолчанию")
                            .size(10.0)
                            .color(MUTED),
                    );
                }
                if let Some(decision) = &layout {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("→ {}", decision.relative))
                                .size(10.4)
                                .color(Color32::from_rgb(158, 220, 182)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!(
                        "Назначение относительно цели: {}",
                        decision.relative
                    ));
                }
            } else {
                ui.label(RichText::new("НАЗНАЧЕНИЕ").size(11.5).color(MUTED));
                let target_name = app
                    .organizer
                    .assignments
                    .get(index)
                    .copied()
                    .flatten()
                    .and_then(|target| target_names.get(target))
                    .cloned()
                    .unwrap_or_else(|| "—".to_string());
                // Бейдж назначения — в собственной правой колонке с
                // фиксированным отступом; полное имя доступно в подсказке.
                Frame::new()
                    .fill(CARD_ALT)
                    .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_max_width((right_w - 18.0).max(60.0));
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("→ {target_name}"))
                                    .size(13.5)
                                    .color(Color32::from_rgb(158, 220, 182))
                                    .strong(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(format!("Назначение: {target_name}"));
                    });
                if let Some(decision) = &layout {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("→ {}", decision.relative))
                                .size(10.6)
                                .color(Color32::from_rgb(158, 220, 182)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!(
                        "Назначение относительно цели: {}",
                        decision.relative
                    ));
                }
            }
        },
    );

    let mut menu_marked = app.organizer.approved.get(index).copied().unwrap_or(false);
    if response.double_clicked() {
        if let Err(error) = open_in_player(&path) {
            eprintln!("{error}");
        }
    }
    if response.clicked() {
        app.organizer.selected = Some(index);
    }
    response.context_menu(|ui| {
        if file_context_menu(ui, &path, menu_marked, can_approve) {
            menu_marked = !menu_marked;
        }
    });
    if menu_marked != app.organizer.approved.get(index).copied().unwrap_or(false)
        && can_approve
        && index < app.organizer.approved.len()
    {
        app.organizer.approved[index] = menu_marked;
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

fn draw_preview(ui: &mut Ui, state: Option<&PreviewState>, rect: Rect) {
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(15, 15, 19));
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    match state {
        Some(PreviewState::Ready { texture, .. }) => {
            let texture_size = texture.size_vec2();
            if texture_size.x > 0.0 && texture_size.y > 0.0 {
                let scale = (rect.width() / texture_size.x).min(rect.height() / texture_size.y);
                let size = texture_size * scale;
                let image_rect = Rect::from_center_size(rect.center(), size);
                ui.put(
                    image_rect,
                    egui::Image::new((texture.id(), size)).fit_to_exact_size(size),
                );
            }
        }
        Some(PreviewState::Failed(_)) => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "НЕТ ПРЕВЬЮ",
                FontId::proportional(10.6),
                MUTED,
            );
        }
        _ => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "ЗАГРУЗКА…",
                FontId::proportional(10.6),
                MUTED,
            );
        }
    }
}

fn show_inspector(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    let inner_w = (width - 24.0).max(120.0);
    let selected = app
        .organizer
        .selected
        .filter(|index| app.organizer.candidates.get(*index).is_some());
    let has_selection = selected.is_some();
    let (total, free) = selected_volume_space(&app.organizer.sources);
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
    let active_types = app.organizer.include.iter().filter(|value| **value).count();
    let scan_state = if app.organizer.scanning {
        if app.organizer.is_scan_cancelling() {
            "ОСТАНОВКА"
        } else {
            "ИДЁТ ПОИСК"
        }
    } else if app.organizer.moving {
        "ИДЁТ ПЕРЕНОС"
    } else if !app.organizer.candidates.is_empty() {
        "РЕЗУЛЬТАТ ГОТОВ"
    } else {
        "ОЖИДАНИЕ"
    };
    let telemetry = vec![
        ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
        ("СВОБОДНО НА НИХ", free_text, true),
        (
            "ЦЕЛЕВЫХ ПАПОК",
            app.organizer.targets.len().to_string(),
            false,
        ),
        (
            "АКТИВНЫХ ТИПОВ ФАЙЛОВ",
            format!("{active_types} из 3"),
            false,
        ),
        (
            "РЕЖИМ СОРТИРОВКИ",
            match app.organizer.mode {
                OrganizerMode::Keywords => "ПО ИМЕНИ / СИНОНИМАМ".to_string(),
                mode => mode.label().to_string(),
            },
            false,
        ),
        (
            "НАЙДЕНО КАНДИДАТОВ",
            app.organizer.candidates.len().to_string(),
            false,
        ),
        (
            "ОДОБРЕНО К ПЕРЕНОСУ",
            app.organizer
                .approved
                .iter()
                .filter(|value| **value)
                .count()
                .to_string(),
            true,
        ),
        ("СОСТОЯНИЕ", scan_state.to_string(), true),
    ];
    let spec = SharedInspectorSpec {
        badge: if has_selection {
            "● ФАЙЛ ВЫБРАН"
        } else {
            "○ ФАЙЛ НЕ ВЫБРАН"
        },
        selected: has_selection,
        monitor_mode: "СОРТИРОВКА / ЦЕЛЕВЫЕ ПАПКИ",
        cache_present: !app.organizer.candidates.is_empty(),
        is_scanning: app.organizer.scanning,
        scroll_id: "vd_org_inspector_scroll",
        telemetry: &telemetry,
        help_title: "",
        help_body: "",
    };
    shared_inspector_panel(ui, width, &spec, |ui| {
        egui::CollapsingHeader::new(
            RichText::new("СПРАВКА ПО АЛГОРИТМУ")
                .size(11.5)
                .color(TEXT)
                .strong(),
        )
        .default_open(false)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Имя каждой целевой папки разбирается на токены: учитываются склонения, уменьшительные формы, транслитерация и добавленные вами синонимы. Совпадение засчитывается по целому токену имени файла. Файлы внутри целевых папок пропускаются. Перенос выполняется только для одобренных строк, без перезаписи существующих файлов; последний перенос можно отменить.",
                    )
                    .size(11.0)
                    .color(MUTED),
                )
                .wrap()
                .selectable(true),
            );
        });
        ui.add_space(6.0);
        if let Some(index) = selected {
            show_target_inspector_details(ui, app, index, inner_w);
        }
    });
}

/// Детали выбранного кандидата: превью, маршрут «Откуда → Куда» и одобрение.
fn show_target_inspector_details(ui: &mut Ui, app: &mut VideoDupesApp, index: usize, inner_w: f32) {
    let Some(candidate) = app.organizer.candidates.get(index).cloned() else {
        return;
    };
    let candidate_layout = app.organizer.scan_layouts.get(&candidate.path).cloned();
    let target_name = app
        .organizer
        .assignments
        .get(index)
        .copied()
        .flatten()
        .and_then(|target| app.organizer.targets.get(target))
        .map(|target| {
            target
                .path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.path.display().to_string())
        })
        .unwrap_or_else(|| "не выбрана".to_string());
    let target_path = app
        .organizer
        .assignments
        .get(index)
        .copied()
        .flatten()
        .and_then(|target| app.organizer.targets.get(target))
        .map(|target| target.path.display().to_string())
        .unwrap_or_else(|| "—".to_string());
    ensure_org_preview(&mut app.organizer, &candidate.path, false);
    ui.add(
        egui::Label::new(
            RichText::new(&candidate.name)
                .size(13.5)
                .color(WHITE)
                .strong(),
        )
        .truncate(),
    );
    ui.label(
        RichText::new(format!(
            "{}  •  {}",
            format_size(candidate.size),
            candidate.kind.label()
        ))
        .size(11.5)
        .color(MUTED),
    );
    ui.add_space(3.0);
    let preview_height = (inner_w * 9.0 / 16.0).max(120.0);
    let (rect, _) = ui.allocate_exact_size(vec2(inner_w, preview_height), Sense::hover());
    draw_preview(ui, app.organizer.previews.get(&candidate.path), rect);

    ui.add_space(6.0);
    ui.label(
        RichText::new("МАРШРУТ ПЕРЕНОСА")
            .size(11.5)
            .color(MUTED)
            .strong(),
    );
    ui.label(
        RichText::new("ОТКУДА")
            .size(11.5)
            .color(ACCENT_BRIGHT)
            .strong(),
    );
    ui.add(
        egui::Label::new(
            RichText::new(candidate.path.display().to_string())
                .size(11.5)
                .color(TEXT),
        )
        .wrap()
        .selectable(true),
    );
    ui.label(
        RichText::new("        ↓")
            .size(13.5)
            .color(ACCENT_BRIGHT)
            .strong(),
    );
    ui.label(
        RichText::new("КУДА")
            .size(11.5)
            .color(Color32::from_rgb(158, 220, 182))
            .strong(),
    );
    ui.label(
        RichText::new(format!("→ {target_name}"))
            .size(12.8)
            .color(WHITE)
            .strong(),
    );
    ui.add(
        egui::Label::new(RichText::new(target_path).size(11.5).color(MUTED))
            .wrap()
            .selectable(true),
    );
    if let Some(decision) = &candidate_layout {
        ui.label(
            RichText::new("ОТНОСИТЕЛЬНО ЦЕЛИ")
                .size(11.5)
                .color(MUTED)
                .strong(),
        );
        ui.label(
            RichText::new(format!("→ {}", decision.relative))
                .size(12.0)
                .color(Color32::from_rgb(158, 220, 182))
                .strong(),
        );
    }

    ui.add_space(4.0);
    if let Some(decision) = &candidate_layout {
        ui.label(
            RichText::new("ИСТОЧНИК ДАННЫХ")
                .size(11.5)
                .color(MUTED)
                .strong(),
        );
        ui.label(RichText::new(&decision.detail).size(11.5).color(TEXT));
    } else {
        ui.label(
            RichText::new(format!("НАЙДЕННОЕ СОВПАДЕНИЕ: «{}»", candidate.keyword))
                .size(11.5)
                .color(TEXT),
        );
    }
    ui.add_space(4.0);
    draw_hrule(ui);
    ui.add_space(5.0);
    let can_approve = app
        .organizer
        .assignments
        .get(index)
        .copied()
        .flatten()
        .is_some();
    let mut checked = app.organizer.approved.get(index).copied().unwrap_or(false);
    let response = ui.add_enabled(
        can_approve,
        egui::Checkbox::new(&mut checked, "ОДОБРИТЬ К ПЕРЕНОСУ"),
    );
    if response.changed() && index < app.organizer.approved.len() {
        app.organizer.approved[index] = checked;
    }
    if !can_approve {
        ui.label(
            RichText::new("Конфликт: сначала выберите целевую папку в списке.")
                .size(11.5)
                .color(Color32::from_rgb(222, 150, 130)),
        );
    }
}

#[allow(dead_code)]
pub(super) fn sort_tab_button(ui: &mut Ui, active: bool) -> egui::Response {
    super::media_gui::tab_button_label(ui, "СОРТИРОВКА", active, "Перейти на вкладку СОРТИРОВКА")
}
