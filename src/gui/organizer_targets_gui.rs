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
            charts: charts::ChartsState::default(),
            target_filter: None,
            expanded_variations: HashSet::new(),
            mode: config.mode,
            photo_layout: config.photo_layout,
            music_layout: config.music_layout,
            scan_layouts: HashMap::new(),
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
            "Режим или шаблон раскладки изменён. Запустите «НАЙТИ СОВПАДЕНИЯ» заново.".to_string(),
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
                "Для раскладки фото по дате включите тип файлов «ФОТО».".to_string(),
                true,
            ));
            app.play_sound(SoundEvent::Warning);
            return;
        }
        OrganizerMode::MusicByTags if !app.organizer.include[2] => {
            app.organizer.status = Some((
                "Для раскладки музыки по тегам включите тип файлов «МУЗЫКА».".to_string(),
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
    app.organizer.candidates.clear();
    app.organizer.assignments.clear();
    app.organizer.approved.clear();
    app.organizer.selected = None;
    app.organizer.previews.clear();
    app.organizer.thumbs.clear();
    app.organizer.preview_queue.clear();
    app.organizer.scan_layouts.clear();
    app.organizer.status = None;
    let sources = app.organizer.sources.clone();
    let targets = app.organizer.targets.clone();
    let layout = app.organizer.layout();
    let cancel = Arc::new(AtomicBool::new(false));
    app.organizer.scan_cancel = Some(cancel.clone());
    let tx = app.tx.clone();
    let ctx = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let scan =
            organizer::scan_candidates_with_layout(&sources, &targets, &kinds, layout, cancel);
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
    let height = if target_total == 0 { 70.0 } else { 222.0 };
    let mut clicked: Option<usize> = None;
    let _ = charts::panel(
        ui,
        &app.organizer.charts,
        now,
        animate,
        height,
        |ui, grow| {
            if targets.is_empty() {
                charts::empty_message(
                    ui,
                    "Добавьте целевые папки — диаграмма покажет распределение файлов.",
                );
                return;
            }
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
                            .size(9.3)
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
    let mut add_source = false;
    let mut start_scan_clicked = false;
    let mut start_move_clicked = false;
    let mut start_undo_clicked = false;
    let mut cancel_clicked = false;
    let mut remove_target: Option<usize> = None;
    let mut remove_source: Option<usize> = None;

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(16, 14)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(RichText::new("СОРТИРОВКА").size(18.0).color(WHITE).strong());
                    ui.label(
                        RichText::new("СБОР ФАЙЛОВ ПО ИМЕНИ ИЛИ МЕТАДАННЫМ  //  РУЧНОЕ ОДОБРЕНИЕ  //  БЕЗ ПЕРЕЗАПИСИ")
                            .size(9.6)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            show_sort_charts(ui, app);

            let full = vec2(ui.available_width(), ui.available_height());
            let side_w = 350.0_f32.min((full.x * 0.27).max(280.0));
            let inspector_w = 310.0_f32.min((full.x * 0.24).max(250.0));
            let center_w = (full.x - side_w - inspector_w - 28.0).max(300.0);
            let right_w = (full.x - side_w - 14.0).max(300.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                ui.allocate_ui_with_layout(
                    vec2(side_w, full.y),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_size(vec2(side_w, full.y));
                        ui.set_max_size(vec2(side_w, full.y));
                        show_left_panel(
                            ui,
                            app,
                            side_w,
                            &mut add_target,
                            &mut add_source,
                            &mut start_scan_clicked,
                            &mut cancel_clicked,
                            &mut start_move_clicked,
                            &mut remove_target,
                            &mut remove_source,
                        );
                    },
                );
                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    vec2(right_w, full.y),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(right_w);
                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                        // Подвкладки и описание режима — над рабочей зоной,
                        // справа от левой панели настроек.
                        app.show_workspace_tabs(ui, ctx);
                        let content_h = ui.available_height();
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                            ui.allocate_ui_with_layout(
                                vec2(center_w, content_h),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.set_width(center_w);
                                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                                    show_center_panel(
                                        ui,
                                        app,
                                        center_w,
                                        &mut start_undo_clicked,
                                        &mut cancel_clicked,
                                    );
                                },
                            );
                            ui.add_space(14.0);
                            ui.allocate_ui_with_layout(
                                vec2(inspector_w, content_h),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.set_width(inspector_w);
                                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                                    show_inspector(ui, app, inspector_w);
                                },
                            );
                        });
                    },
                );
            });
        });

    let editing_targets_allowed = !app.organizer.is_busy();
    if add_target && editing_targets_allowed {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Выберите целевую папку")
            .pick_folder()
        {
            app.organizer.add_target(folder);
            app.config_dirty = true;
        }
    }
    if remove_target.is_some() {
        app.config_dirty = true;
    }
    if let Some(index) = remove_target.filter(|_| editing_targets_allowed) {
        app.organizer.remove_target(index);
    }
    if add_source && editing_targets_allowed {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Выберите исходную папку или диск")
            .pick_folder()
        {
            let key = folder.to_string_lossy().to_lowercase();
            if !app
                .organizer
                .sources
                .iter()
                .any(|source| source.to_string_lossy().to_lowercase() == key)
            {
                app.organizer.sources.push(folder);
                app.config_dirty = true;
            }
        }
    }
    if let Some(index) = remove_source.filter(|_| editing_targets_allowed) {
        if index < app.organizer.sources.len() {
            app.organizer.sources.remove(index);
            app.config_dirty = true;
        }
    }
    if start_scan_clicked {
        app.config_dirty = true;
        start_scan(app, ctx);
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

#[allow(clippy::too_many_arguments)]
fn show_left_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    add_target: &mut bool,
    add_source: &mut bool,
    start_scan_clicked: &mut bool,
    cancel_clicked: &mut bool,
    start_move_clicked: &mut bool,
    remove_target: &mut Option<usize>,
    remove_source: &mut Option<usize>,
) {
    let busy = app.organizer.is_busy();
    let approved_count = app
        .organizer
        .approved
        .iter()
        .filter(|value| **value)
        .count();
    let can_scan = !busy
        && !app.organizer.targets.is_empty()
        && !app.organizer.sources.is_empty()
        && app.organizer.include.iter().any(|value| *value);
    let can_move = approved_count > 0 && !busy;
    let cancelling = app.organizer.is_scan_cancelling();
    let scanning = app.organizer.scanning;
    let moving = app.organizer.moving;
    let status = app.organizer.status.clone();
    let inner = (width - 28.0).max(120.0);

    settings_shell(
        ui,
        "СОРТИРОВКА",
        "ИСТОЧНИКИ · ЦЕЛЕВЫЕ ПАПКИ · ЗАПУСК",
        "vd_org_left",
        |ui| {
            // ШАГ 0 — режим раскладки и шаблон подпапок.
            config_card_icon(
                ui,
                Some(CardIcon::Filters),
                "РЕЖИМ РАСКЛАДКИ И ШАБЛОН",
                |ui| {
                    let mut mode = app.organizer.mode;
                    let mut photo_layout = app.organizer.photo_layout;
                    let mut music_layout = app.organizer.music_layout;
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.label(RichText::new("РЕЖИМ").size(9.0).color(MUTED).strong());
                        egui::ComboBox::from_id_salt("vd_org_mode")
                            .selected_text(RichText::new(mode.label()).size(10.2).color(TEXT))
                            .width(ui.available_width().max(120.0))
                            .show_ui(ui, |ui| {
                                for option in OrganizerMode::ALL {
                                    ui.selectable_value(&mut mode, option, option.label());
                                }
                            });
                        ui.add_space(4.0);
                        match mode {
                            OrganizerMode::Keywords => {
                                ui.label(
                                    RichText::new(
                                        "Прежний разбор: имя файла сверяется со склонениями, уменьшительными формами, транслитерацией и синонимами целевой папки.",
                                    )
                                    .size(9.0)
                                    .color(MUTED),
                                );
                            }
                            OrganizerMode::PhotoByDate => {
                                ui.label(
                                    RichText::new("ШАБЛОН ФОТО")
                                        .size(9.0)
                                        .color(MUTED)
                                        .strong(),
                                );
                                egui::ComboBox::from_id_salt("vd_org_photo_layout")
                                    .selected_text(
                                        RichText::new(format!(
                                            "{}  —  {}",
                                            photo_layout.label(),
                                            photo_layout.template()
                                        ))
                                        .size(10.0)
                                        .color(TEXT),
                                    )
                                    .width(ui.available_width().max(120.0))
                                    .show_ui(ui, |ui| {
                                        for option in PhotoLayout::ALL {
                                            ui.selectable_value(
                                                &mut photo_layout,
                                                option,
                                                format!(
                                                    "{}  —  {}",
                                                    option.label(),
                                                    option.template()
                                                ),
                                            );
                                        }
                                    });
                                ui.label(
                                    RichText::new(
                                        "Дата: EXIF DateTimeOriginal; если тега нет или он битый — время изменения файла. Нужны включённые ФОТО.",
                                    )
                                    .size(9.0)
                                    .color(MUTED),
                                );
                            }
                            OrganizerMode::MusicByTags => {
                                ui.label(
                                    RichText::new("ШАБЛОН МУЗЫКИ")
                                        .size(9.0)
                                        .color(MUTED)
                                        .strong(),
                                );
                                egui::ComboBox::from_id_salt("vd_org_music_layout")
                                    .selected_text(
                                        RichText::new(format!(
                                            "{}  —  {}",
                                            music_layout.label(),
                                            music_layout.template()
                                        ))
                                        .size(10.0)
                                        .color(TEXT),
                                    )
                                    .width(ui.available_width().max(120.0))
                                    .show_ui(ui, |ui| {
                                        for option in MusicLayout::ALL {
                                            ui.selectable_value(
                                                &mut music_layout,
                                                option,
                                                format!(
                                                    "{}  —  {}",
                                                    option.label(),
                                                    option.template()
                                                ),
                                            );
                                        }
                                    });
                                ui.label(
                                    RichText::new(
                                        "Теги: Исполнитель и Альбом. Пустые или непригодные теги — файл в корень цели под своим именем. Нужны включённые МУЗЫКА.",
                                    )
                                    .size(9.0)
                                    .color(MUTED),
                                );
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

            // ШАГ 1 — источники и типы файлов.
            config_card_icon(
                ui,
                Some(CardIcon::Sources),
                "ШАГ 1: ОТКУДА БРАТЬ ФАЙЛЫ",
                |ui| {
                    let drives = app.drives.clone();
                    let mut edited_sources = app.organizer.sources.clone();
                    let grid_changed =
                        drive_chip_grid(ui, "vd_org_drive_chips", &drives, &mut edited_sources);
                    if grid_changed && !busy {
                        app.organizer.sources = edited_sources;
                        app.config_dirty = true;
                    }
                    let extras: Vec<(usize, PathBuf)> = app
                        .organizer
                        .sources
                        .iter()
                        .enumerate()
                        .filter(|(_, source)| !config::is_drive_root(source))
                        .map(|(index, source)| (index, source.clone()))
                        .collect();
                    for (index, source) in extras {
                        if folder_row(
                            ui,
                            ("vd_org_source", index),
                            &source,
                            "Убрать папку-источник",
                        ) {
                            *remove_source = Some(index);
                        }
                    }
                    if cut_button_full(ui, "＋ ДОБАВИТЬ ПАПКУ-ИСТОЧНИК", ACCENT, WHITE, true, !busy)
                        .clicked()
                    {
                        *add_source = true;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("ТИПЫ ФАЙЛОВ")
                            .size(10.0)
                            .color(MUTED)
                            .strong(),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                        for (index, kind) in MediaKind::ALL.iter().enumerate() {
                            let label = format!("[ {} ]", kind.label());
                            let active = app.organizer.include[index];
                            let response = egui::Button::new(
                                RichText::new(label)
                                    .size(10.8)
                                    .color(if active { WHITE } else { TEXT })
                                    .strong(),
                            )
                            .fill(if active {
                                Color32::from_rgb(64, 14, 20)
                            } else {
                                Color32::from_rgb(20, 18, 22)
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if active { ACCENT_BRIGHT } else { BORDER },
                            ))
                            .corner_radius(CornerRadius::same(2))
                            .min_size(vec2(0.0, 32.0));
                            if ui.add_enabled(!busy, response).clicked() {
                                app.organizer.include[index] = !active;
                                app.config_dirty = true;
                            }
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Файлы внутри самих целевых папок пропускаются. Совпадение — только по целому токену имени.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
                },
            );

            // ШАГ 2 — целевые папки и вариации имён.
            config_card_icon(
                ui,
                Some(CardIcon::Exclusions),
                "ШАГ 2: КУДА СКЛАДЫВАТЬ (ЦЕЛЕВЫЕ ПАПКИ)",
                |ui| {
                    if accent_add_button(ui, "ВЫБРАТЬ ЦЕЛЕВУЮ ПАПКУ", inner - 28.0, !busy).clicked()
                    {
                        *add_target = true;
                    }
                    if app.organizer.targets.is_empty() {
                        ui.label(
                            RichText::new(
                                "Добавьте папку — программа сама возьмёт её имя и сгенерирует склонения, уменьшительные формы и транслитерацию.",
                            )
                            .size(9.4)
                            .color(MUTED),
                        );
                    }
                    let target_count = app.organizer.targets.len();
                    let card_width = (ui.available_width() - 2.0).max(100.0);
                    for index in 0..target_count {
                        target_card(ui, app, index, card_width, remove_target);
                        ui.add_space(8.0);
                    }
                },
            );
        },
        |ui| {
            // ШАГ 3 — запуск поиска. Вся область закреплена под прокручиваемым
            // списком, поэтому кнопки остаются доступными при раскрытых карточках.
            config_card_icon(ui, Some(CardIcon::Filters), "ШАГ 3: ЗАПУСК", |ui| {
                let (label, enabled) = if scanning {
                    if cancelling {
                        ("ОСТАНОВКА…", false)
                    } else {
                        ("■ ОСТАНОВИТЬ ПОИСК", true)
                    }
                } else {
                    ("НАЙТИ СОВПАДЕНИЯ", can_scan)
                };
                if cut_button_full(ui, label, ACCENT, WHITE, true, enabled).clicked() {
                    if scanning {
                        *cancel_clicked = true;
                    } else {
                        *start_scan_clicked = true;
                    }
                }
                if scanning {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(12.0));
                        ui.label(
                            RichText::new(if cancelling {
                                "ОСТАНОВКА ПОИСКА…"
                            } else {
                                "ИДЁТ ПОИСК КАНДИДАТОВ…"
                            })
                            .size(9.8)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                        );
                    });
                } else if moving {
                    ui.label(
                        RichText::new("ИДЁТ ПЕРЕНОС ФАЙЛОВ…")
                            .size(9.8)
                            .color(ACCENT_BRIGHT)
                            .strong(),
                    );
                }
                if let Some((text, error)) = status {
                    ui.label(RichText::new(text).size(9.6).color(if error {
                        Color32::from_rgb(222, 150, 130)
                    } else {
                        TEXT
                    }));
                }
                ui.label(
                        RichText::new(
                            "Одобренные файлы переносятся только в выбранные целевые папки, без перезаписи.",
                        )
                        .size(9.0)
                        .color(MUTED),
                    );
            });
            ui.add_space(6.0);
            if cut_button_full(
                ui,
                &format!("ПЕРЕМЕСТИТЬ ОДОБРЕННЫЕ ({approved_count})"),
                ACCENT_BRIGHT,
                WHITE,
                true,
                can_move,
            )
            .clicked()
            {
                *start_move_clicked = true;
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
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), color);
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
    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(11, 10))
        .show(ui, |ui| {
            let content_width = (width - 30.0).max(80.0);
            ui.set_width(content_width);
            ui.set_max_width(content_width);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("▸ {name}"))
                            .size(14.0)
                            .color(WHITE)
                            .strong(),
                    )
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("✕").size(12.0).color(MUTED))
                                .frame(false),
                        )
                        .on_hover_text("Убрать целевую папку")
                        .clicked()
                    {
                        *remove_target = Some(index);
                    }
                });
            });
            ui.add(
                egui::Label::new(
                    RichText::new(path.display().to_string())
                        .size(9.4)
                        .color(MUTED),
                )
                .truncate(),
            )
            .on_hover_text(path.display().to_string());
            ui.label(
                RichText::new(format!("ВАРИАЦИИ ИМЕНИ ({})", generated.len()))
                    .size(8.8)
                    .color(MUTED)
                    .strong(),
            );
            const COLLAPSED_VARIATIONS: usize = 5;
            let expanded = app.organizer.expanded_variations.contains(&index);
            let shown_variations = if expanded {
                generated.len()
            } else {
                generated.len().min(COLLAPSED_VARIATIONS)
            };
            let variations_width = ui.available_width().max(80.0);
            let mut toggle_expanded = false;
            // Плашки раскладываем вручную: измеряем каждую и переносим на новую
            // строку, только если следующая не помещается. Внутри плашки перенос
            // запрещён (TextWrapMode::Extend), поэтому буквы не сжимаются столбиком.
            let tag_font = FontId::proportional(9.0);
            let tag_gap = 4.0_f32;
            let tag_horizontal_padding = 12.0_f32; // Margin::symmetric(6, 2)
            let tag_widths: Vec<f32> = generated[..shown_variations]
                .iter()
                .map(|variation| {
                    let text_width = ui.fonts(|fonts| {
                        fonts
                            .layout_no_wrap(variation.clone(), tag_font.clone(), Color32::WHITE)
                            .size()
                            .x
                    });
                    text_width + tag_horizontal_padding
                })
                .collect();
            let mut next_tag = 0usize;
            while next_tag < shown_variations {
                let mut row_end = next_tag;
                let mut row_width = 0.0_f32;
                while row_end < shown_variations {
                    let width = tag_widths[row_end];
                    let needed = if row_end == next_tag {
                        width
                    } else {
                        row_width + tag_gap + width
                    };
                    if row_end > next_tag && needed > variations_width {
                        break;
                    }
                    row_width = needed;
                    row_end += 1;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(tag_gap, 4.0);
                    for variation in &generated[next_tag..row_end] {
                        Frame::new()
                            .fill(CARD)
                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(variation)
                                            .size(9.0)
                                            .color(Color32::from_rgb(172, 174, 188)),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                );
                            });
                    }
                });
                next_tag = row_end;
            }
            if generated.len() > COLLAPSED_VARIATIONS {
                let toggle_text = if expanded {
                    "СВЕРНУТЬ".to_owned()
                } else {
                    format!("+ ещё {}", generated.len() - COLLAPSED_VARIATIONS)
                };
                let toggle = egui::Button::new(RichText::new(toggle_text).size(9.0).color(MUTED))
                    .frame(false)
                    .min_size(vec2(0.0, 18.0));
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
            if toggle_expanded {
                if expanded {
                    app.organizer.expanded_variations.remove(&index);
                } else {
                    app.organizer.expanded_variations.insert(index);
                }
            }
            ui.label(
                RichText::new("СВОИ СИНОНИМЫ ЧЕРЕЗ ЗАПЯТУЮ")
                    .size(9.2)
                    .color(MUTED)
                    .strong(),
            );
            let response = ui.add(
                egui::TextEdit::singleline(&mut app.organizer.keyword_edits[index])
                    .desired_width(f32::INFINITY)
                    .hint_text("синоним 1, псевдоним, доп. слово")
                    .text_color(TEXT)
                    .font(FontId::proportional(11.5))
                    .margin(Margin::symmetric(7, 5)),
            );
            if response.changed() {
                app.config_dirty = true;
            }
        });
}

fn show_center_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    width: f32,
    start_undo_clicked: &mut bool,
    cancel_clicked: &mut bool,
) {
    if let Some(outcome) = app.organizer.last_move.clone() {
        show_move_summary(ui, app, &outcome, width, start_undo_clicked);
        ui.add_space(8.0);
    }
    let count = app.organizer.candidates.len();
    let mut target_filter = app
        .organizer
        .target_filter
        .filter(|index| *index < app.organizer.targets.len());
    app.organizer.target_filter = target_filter;
    let approved = app
        .organizer
        .approved
        .iter()
        .filter(|value| **value)
        .count();
    let conflicts = app
        .organizer
        .candidates
        .iter()
        .filter(|candidate| candidate.is_conflict())
        .count();
    let scanning = app.organizer.scanning;

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("НАЙДЕННЫЕ КАНДИДАТЫ ({count})"))
                .size(15.0)
                .color(WHITE)
                .strong(),
        );
        if conflicts > 0 {
            ui.label(
                RichText::new(format!("КОНФЛИКТОВ: {conflicts}"))
                    .size(10.5)
                    .color(ACCENT_BRIGHT)
                    .strong(),
            );
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("ПРОСМОТРЕНО: {}", app.organizer.scanned))
                    .size(9.6)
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
                            .size(10.2)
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
    ui.horizontal(|ui| {
        let approve_width = 190.0_f32.min((width * 0.32).max(130.0));
        if cut_button_sized(
            ui,
            "ОДОБРИТЬ ВСЕ",
            Some(approve_width),
            Color32::from_rgb(28, 24, 30),
            WHITE,
            false,
            true,
        )
        .clicked()
        {
            for index in 0..app.organizer.candidates.len() {
                app.organizer.approved[index] = app.organizer.assignments[index].is_some();
            }
        }
        let clear_width = 190.0_f32.min((width * 0.32).max(130.0));
        if cut_button_sized(
            ui,
            "СНЯТЬ ВЫДЕЛЕНИЕ",
            Some(clear_width),
            Color32::from_rgb(28, 24, 30),
            WHITE,
            false,
            true,
        )
        .clicked()
        {
            app.organizer.approved.fill(false);
        }
        ui.label(
            RichText::new(format!("ОДОБРЕНО: {approved}"))
                .size(10.4)
                .color(if approved > 0 { ACCENT_BRIGHT } else { MUTED })
                .strong(),
        );
    });
    ui.add_space(10.0);

    if scanning {
        show_org_progress(ui, app, width, cancel_clicked);
        ui.add_space(10.0);
    }

    if count == 0 {
        if !scanning {
            ui.add_space(14.0);
            ui.label(
                RichText::new(
                    "Кандидатов пока нет. Добавьте целевые папки, источники и нажмите «НАЙТИ СОВПАДЕНИЯ».",
                )
                .size(11.5)
                .color(MUTED),
            );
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
            .size(11.0)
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
                    ui.label(RichText::new("ФАЙЛ").size(9.6).color(MUTED).strong());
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
                        .size(9.6)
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
                            .size(9.6)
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

/// Центральная панель прогресса поиска совпадений с кнопкой остановки.
fn show_org_progress(ui: &mut Ui, app: &VideoDupesApp, width: f32, cancel_clicked: &mut bool) {
    let cancelling = app.organizer.is_scan_cancelling();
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
                            .size(12.5)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(if cancelling {
                            "Останавливаем обход источников…"
                        } else {
                            "Идёт обход источников и вычисление назначений…"
                        })
                        .size(10.0)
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
        });
}

fn show_move_summary(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    outcome: &MoveOutcome,
    width: f32,
    start_undo_clicked: &mut bool,
) {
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
                    .size(10.0)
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
                .size(9.6)
                .color(TEXT),
            );
            for error in outcome.errors.iter().take(3) {
                ui.label(
                    RichText::new(format!("⚠ {error}"))
                        .size(9.0)
                        .color(Color32::from_rgb(222, 150, 130)),
                );
            }
            if !outcome.moved.is_empty() {
                ui.add_space(5.0);
                if cut_button_sized(
                    ui,
                    &format!(
                        "↩ ОТМЕНИТЬ ПОСЛЕДНИЙ ПЕРЕНОС ({})",
                        outcome.moved.len()
                    ),
                    Some((width - 24.0).max(120.0)),
                    Color32::from_rgb(56, 22, 26),
                    WHITE,
                    false,
                    !app.organizer.is_busy(),
                )
                .clicked()
                {
                    *start_undo_clicked = true;
                }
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
                        .size(12.6)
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
                .size(9.6)
                .color(MUTED),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(candidate.path.display().to_string())
                        .size(9.0)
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
                ui.label(RichText::new("МЕТАДАННЫЕ").size(8.2).color(MUTED).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(&decision.source)
                            .size(10.2)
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
                    egui::Label::new(RichText::new(&decision.detail).size(8.4).color(MUTED))
                        .truncate(),
                )
                .on_hover_text(&decision.detail);
            } else {
                ui.label(RichText::new("СОВПАДЕНИЕ").size(8.2).color(MUTED).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("«{}»", candidate.keyword))
                            .size(10.8)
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
                ui.label(RichText::new("по имени файла").size(8.4).color(MUTED));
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
                        .size(9.2)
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
                    .selected_text(RichText::new(selected_text).size(10.6).color(TEXT))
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
                            .size(8.0)
                            .color(MUTED),
                    );
                }
                if let Some(decision) = &layout {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("→ {}", decision.relative))
                                .size(8.4)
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
                ui.label(RichText::new("НАЗНАЧЕНИЕ").size(8.8).color(MUTED));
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
                                    .size(12.0)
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
                                .size(8.6)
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
                FontId::proportional(8.6),
                MUTED,
            );
        }
        _ => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "ЗАГРУЗКА…",
                FontId::proportional(8.6),
                MUTED,
            );
        }
    }
}

fn show_inspector(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    let inner_w = (width - 24.0).max(120.0);
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            ui.label(
                RichText::new("ИНСПЕКТОР")
                    .size(11.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.add_space(2.0);
            let Some(index) = app.organizer.selected else {
                ui.label(
                    RichText::new(
                        "Кликните по файлу в списке — здесь появится крупное превью и маршрут «Откуда → Куда».",
                    )
                    .size(9.6)
                    .color(MUTED),
                );
                return;
            };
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
                        .size(12.0)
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
                .size(9.0)
                .color(MUTED),
            );
            ui.add_space(3.0);
            let preview_height = (inner_w * 9.0 / 16.0).max(120.0);
            let (rect, _) =
                ui.allocate_exact_size(vec2(inner_w, preview_height), Sense::hover());
            draw_preview(ui, app.organizer.previews.get(&candidate.path), rect);

            ui.add_space(6.0);
            ui.label(
                RichText::new("МАРШРУТ ПЕРЕНОСА")
                    .size(9.0)
                    .color(MUTED)
                    .strong(),
            );
            ui.label(RichText::new("ОТКУДА").size(8.8).color(ACCENT_BRIGHT).strong());
            ui.label(
                RichText::new(candidate.path.display().to_string())
                    .size(9.4)
                    .color(TEXT),
            );
            ui.label(
                RichText::new("        ↓")
                    .size(12.0)
                    .color(ACCENT_BRIGHT)
                    .strong(),
            );
            ui.label(
                RichText::new("КУДА")
                    .size(8.8)
                    .color(Color32::from_rgb(158, 220, 182))
                    .strong(),
            );
            ui.label(
                RichText::new(format!("→ {target_name}"))
                    .size(11.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.label(RichText::new(target_path).size(8.8).color(MUTED));
            if let Some(decision) = &candidate_layout {
                ui.label(
                    RichText::new("ОТНОСИТЕЛЬНО ЦЕЛИ")
                        .size(8.8)
                        .color(MUTED)
                        .strong(),
                );
                ui.label(
                    RichText::new(format!("→ {}", decision.relative))
                        .size(10.0)
                        .color(Color32::from_rgb(158, 220, 182))
                        .strong(),
                );
            }

            ui.add_space(4.0);
            if let Some(decision) = &candidate_layout {
                ui.label(
                    RichText::new("ИСТОЧНИК ДАННЫХ")
                        .size(8.8)
                        .color(MUTED)
                        .strong(),
                );
                ui.label(RichText::new(&decision.detail).size(9.2).color(TEXT));
            } else {
                ui.label(
                    RichText::new(format!("НАЙДЕННОЕ СОВПАДЕНИЕ: «{}»", candidate.keyword))
                        .size(9.4)
                        .color(TEXT),
                );
            }
            ui.add_space(4.0);
            draw_hrule(ui);
            ui.add_space(5.0);
            let can_approve = app.organizer.assignments.get(index).copied().flatten().is_some();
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
                        .size(8.8)
                        .color(Color32::from_rgb(222, 150, 130)),
                );
            }
        });
}
#[allow(dead_code)]
pub(super) fn sort_tab_button(ui: &mut Ui, active: bool) -> egui::Response {
    super::media_gui::tab_button_label(ui, "СОРТИРОВКА", active, "Перейти на вкладку СОРТИРОВКА")
}
