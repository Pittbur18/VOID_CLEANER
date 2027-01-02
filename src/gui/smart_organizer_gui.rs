//! Вкладка «СОРТИРОВКА → УМНАЯ РАСКЛАДКА»: полностью независимый интерфейс
//! «Умного сортировщика папок». Не использует состояние и настройки старой
//! сортировки «ПО ЦЕЛЕВЫМ ПАПКАМ».

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use crate::smart_organizer::{
    self, ScanDepth, SmartLayout, SmartMode, SmartMoveOutcome, SmartOptions, SmartOrganizerConfig,
    SmartPlan, UndoOutcome,
};

type PlannedDuplicateMtimes = std::collections::HashMap<PathBuf, std::time::SystemTime>;
type SmartScanResult = (u64, SmartPlan, PlannedDuplicateMtimes);

pub(super) struct SmartOrganizerTabState {
    /// Единственная выбранная пользователем конкретная папка для сортировки.
    pub selected_folder: Option<PathBuf>,
    /// Диск, открытый сейчас в браузере папок (не запускает сканирование).
    pub browser_drive: Option<PathBuf>,
    pub browser_dir: Option<PathBuf>,
    pub browser_entries: Vec<PathBuf>,
    pub browser_error: Option<String>,
    /// Свободный список источников (совместимость с конфигурацией и
    /// автосортировкой). Всегда совпадает с `selected_folder`.
    pub sources: Vec<PathBuf>,
    /// Видео, фото, музыка (совместимые фильтры-подсказки для пользователя).
    pub include: [bool; 3],
    pub mode: SmartMode,
    pub depth: ScanDepth,
    pub min_files_threshold: usize,
    pub cooldown_minutes: u64,
    /// Текущий скан идёт с обходом скрытых/read-only элементов (retry).
    pub include_hidden_and_readonly: bool,
    /// Раскладывать «Изображения» и «Видео» по дате: Год / Месяц.
    pub organize_media_by_date: bool,
    pub auto_sort_enabled: bool,
    pub autostart_enabled: bool,
    pub plan: Option<SmartPlan>,
    pub scanning: bool,
    pub scan_cancel: Option<Arc<AtomicBool>>,
    /// Приёмник результата именно этого запуска Dry-Run. Отдельный канал
    /// позволяет заметить `Disconnected`, если фоновый поток паниковал.
    pub scan_rx: Option<std::sync::mpsc::Receiver<SmartScanResult>>,
    /// Время изменения каждого дубля-источника, зафиксированное в момент
    /// готовности плана. Используется для повторной проверки перед корзиной.
    pub planned_duplicate_mtimes: PlannedDuplicateMtimes,
    /// Живой счётчик просмотренных файлов для строки статуса.
    pub scan_progress: Option<Arc<AtomicU64>>,
    /// Текущий каталог обхода для прогресс-карточки.
    pub scan_dir: Option<Arc<std::sync::Mutex<String>>>,
    pub moving: bool,
    pub trash_busy: bool,
    pub undo_busy: bool,
    pub undo_available: bool,
    pub vacuum_ack: bool,
    pub scan_id: u64,
    pub scanned: u64,
    pub errors: u64,
    pub inspected: Option<usize>,
    pub status: Option<(String, bool)>,
    /// Ошибки последнего выполнения плана (показываются в центре).
    pub execution_errors: Vec<String>,
    /// Состояние компактной панели «ДИАГРАММЫ» (единое для всех разделов).
    pub charts: charts::ChartsState,
    /// Распределение последнего завершённого переноса по категориям:
    /// `(категория, файлов, байт)`. Нужно, чтобы диаграмма не пропадала после
    /// успешного выполнения плана (сам план при этом очищается).
    pub last_chart: Option<Vec<(String, usize, u64)>>,
}

impl SmartOrganizerTabState {
    pub(super) fn new(config: &SmartOrganizerConfig) -> Self {
        // Старые профили могли автоматически выбирать корни всех дисков.
        // Такие источники отбрасываем: пользователь сам выбирает папку.
        let selected_folder = config
            .sources
            .iter()
            .find(|path| !crate::config::is_drive_root(path) && path.parent().is_some())
            .cloned();
        let browser_start = selected_folder
            .as_ref()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .or_else(default_browser_dir);
        let browser_drive = browser_start
            .as_ref()
            .and_then(|path| path.ancestors().last())
            .filter(|path| crate::config::is_drive_root(path))
            .map(Path::to_path_buf);
        let mut state = Self {
            selected_folder: selected_folder.clone(),
            browser_drive,
            browser_dir: browser_start,
            browser_entries: Vec::new(),
            browser_error: None,
            sources: selected_folder.into_iter().collect(),
            include: [
                config.include_video,
                config.include_photo,
                config.include_music,
            ],
            mode: config.mode,
            depth: config.depth,
            min_files_threshold: config.min_files_threshold.max(1),
            cooldown_minutes: config.cooldown_minutes,
            include_hidden_and_readonly: true,
            organize_media_by_date: config.organize_media_by_date,
            auto_sort_enabled: config.auto_sort_enabled,
            autostart_enabled: smart_organizer::autostart_enabled(),
            plan: None,
            scanning: false,
            scan_cancel: None,
            scan_rx: None,
            planned_duplicate_mtimes: std::collections::HashMap::new(),
            scan_progress: None,
            scan_dir: None,
            moving: false,
            trash_busy: false,
            undo_busy: false,
            undo_available: smart_organizer::has_undo_journal(&smart_organizer::undo_journal_path()),
            vacuum_ack: false,
            scan_id: 0,
            scanned: 0,
            errors: 0,
            inspected: None,
            status: None,
            execution_errors: Vec::new(),
            charts: charts::ChartsState::default(),
            last_chart: None,
        };
        refresh_browser_entries(&mut state);
        state
    }

    pub(super) fn to_config(&self) -> SmartOrganizerConfig {
        SmartOrganizerConfig {
            sources: self.sources.clone(),
            include_video: self.include[0],
            include_photo: self.include[1],
            include_music: self.include[2],
            mode: self.mode,
            depth: self.depth,
            min_files_threshold: self.min_files_threshold.max(1),
            cooldown_minutes: self.cooldown_minutes,
            auto_sort_enabled: self.auto_sort_enabled,
            organize_media_by_date: self.organize_media_by_date,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.scanning || self.moving || self.trash_busy || self.undo_busy
    }

    pub(super) fn is_scan_cancelling(&self) -> bool {
        self.scanning
            && self
                .scan_cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub(super) fn cancel_scan(&mut self) {
        if let Some(flag) = &self.scan_cancel {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn layout(&self) -> SmartLayout {
        SmartLayout {
            mode: self.mode,
            depth: self.depth,
        }
    }

    fn options(&self) -> SmartOptions {
        SmartOptions {
            depth: self.depth,
            min_files_threshold: self.min_files_threshold.max(1),
            cooldown_minutes: self.cooldown_minutes,
            include_hidden_and_readonly: self.include_hidden_and_readonly,
            organize_media_by_date: self.organize_media_by_date,
        }
    }

    fn reset_results_after_layout_change(&mut self) {
        self.plan = None;
        self.last_chart = None;
        self.execution_errors.clear();
        self.vacuum_ack = false;
        self.scanned = 0;
        self.errors = 0;
        self.inspected = None;
    }

    /// Открывает каталог в браузере, не меняя выбранную для сортировки папку.
    fn browse_to(&mut self, dir: PathBuf) {
        if let Some(drive) = dir
            .ancestors()
            .last()
            .filter(|path| crate::config::is_drive_root(path))
        {
            self.browser_drive = Some(drive.to_path_buf());
        }
        self.browser_dir = Some(dir);
        refresh_browser_entries(self);
    }

    /// Выбирает конкретную папку для сортировки. Корни дисков запрещены.
    fn select_folder(&mut self, folder: PathBuf) {
        if crate::config::is_drive_root(&folder) || folder.parent().is_none() {
            self.status = Some((
                "Корень диска нельзя сортировать целиком — откройте нужную папку внутри диска и выберите её."
                    .to_string(),
                true,
            ));
            return;
        }
        if let Err(reason) = smart_organizer::vacuum_guard(&folder) {
            self.status = Some((reason, true));
            return;
        }
        if !folder.is_dir() {
            self.status = Some((format!("Папка недоступна: {}", folder.display()), true));
            return;
        }
        self.selected_folder = Some(folder.clone());
        self.sources = vec![folder];
        self.reset_results_after_layout_change();
        self.status = Some((
            "Папка выбрана. Нажмите «ПОСТРОИТЬ ПЛАН СОРТИРОВКИ» слева.".to_string(),
            false,
        ));
    }

    /// Принимает папку, брошенную в окно: делает её единственным источником
    /// и сразу открывает в интерактивном браузере. Возвращает `true`, если
    /// папка принята как источник (корни дисков и защищённые каталоги — нет).
    pub(super) fn adopt_dropped_folder(&mut self, folder: PathBuf) -> bool {
        let accepted = folder.is_dir()
            && folder.parent().is_some()
            && !crate::config::is_drive_root(&folder)
            && smart_organizer::vacuum_guard(&folder).is_ok();
        if folder.is_dir() {
            self.browse_to(folder.clone());
        }
        self.select_folder(folder);
        accepted
    }
}

/// Папка по умолчанию для браузера (только просмотр, ничего не сканирует).
fn default_browser_dir() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
    {
        let downloads = profile.join("Downloads");
        if downloads.is_dir() {
            return Some(downloads);
        }
        return Some(profile);
    }
    smart_organizer::available_drives().into_iter().next()
}

/// Перечитывает подпапки текущего каталога браузера.
fn refresh_browser_entries(state: &mut SmartOrganizerTabState) {
    state.browser_entries.clear();
    state.browser_error = None;
    let Some(dir) = state.browser_dir.clone() else {
        return;
    };
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            let mut folders: Vec<PathBuf> = entries
                .flatten()
                .filter_map(|entry| {
                    let file_type = entry.file_type().ok()?;
                    if !file_type.is_dir() || file_type.is_symlink() {
                        return None;
                    }
                    let path = entry.path();
                    if smart_organizer::is_browsing_blocked_dir(&path) {
                        return None;
                    }
                    Some(path)
                })
                .collect();
            folders.sort_by(|left, right| {
                left.file_name()
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .cmp(
                        &right
                            .file_name()
                            .map(|name| name.to_string_lossy().to_lowercase()),
                    )
            });
            state.browser_entries = folders;
        }
        Err(error) => {
            state.browser_error = Some(format!("Не удалось прочитать папку: {error}"));
        }
    }
}

/// Гарантирует, что браузер папок открыт (по умолчанию — «Загрузки»).
fn ensure_browser_ready(state: &mut SmartOrganizerTabState) {
    if state.browser_dir.is_none() {
        if let Some(dir) = default_browser_dir() {
            state.browse_to(dir);
        }
    }
}

/// Обычный запуск с кнопки «ПОСТРОИТЬ ПЛАН СОРТИРОВКИ»: использует
/// пользовательский переключатель скрытых файлов (по умолчанию включён).
pub(super) fn start_smart_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    start_smart_scan_with_current_options(app, ctx);
}

/// Построение плана с уже установленными опциями сканирования. Используется
/// кнопкой повтора и авто-пересканированием после переноса/дублей/Undo.
fn start_smart_scan_with_current_options(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    if state.sources.is_empty() {
        state.status = Some((
            "Выберите конкретную папку для сортировки в браузере папок.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    // Жёсткий предохранитель не зависит от режима: корни дисков, системные
    // каталоги, корни C:\Users / профиля и папки ПО и игр запрещены всегда.
    let blocked: Vec<String> = state
        .sources
        .iter()
        .filter_map(|source| smart_organizer::vacuum_guard(source).err())
        .collect();
    if !blocked.is_empty() {
        state.status = Some((blocked.join(" "), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.scan_id += 1;
    let id = state.scan_id;
    state.scanning = true;
    state.plan = None;
    state.last_chart = None;
    state.planned_duplicate_mtimes.clear();
    state.vacuum_ack = false;
    state.scanned = 0;
    state.errors = 0;
    state.inspected = None;
    state.status = Some((
        "Построение плана сортировки… Просмотрено файлов: 0".to_string(),
        false,
    ));
    let sources = state.sources.clone();
    let layout = state.layout();
    let options = state.options();
    let cancel = Arc::new(AtomicBool::new(false));
    state.scan_cancel = Some(cancel.clone());
    let progress = Arc::new(AtomicU64::new(0));
    state.scan_progress = Some(progress.clone());
    let current_dir = Arc::new(std::sync::Mutex::new(
        state
            .sources
            .first()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    ));
    state.scan_dir = Some(current_dir.clone());
    let (tx, rx) = std::sync::mpsc::channel::<SmartScanResult>();
    state.scan_rx = Some(rx);
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    let spawn = std::thread::Builder::new()
        .name("vd-smart-plan".to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                smart_organizer::smart_sort_plan_with_progress_and_dir(
                    &sources,
                    layout,
                    options,
                    Some(cancel.as_ref()),
                    Some(progress.as_ref()),
                    Some(current_dir.as_ref()),
                )
            }));
            if let Ok(plan) = result {
                let planned_duplicate_mtimes = plan
                    .items
                    .iter()
                    .filter(|item| item.duplicate_of.is_some())
                    .filter_map(|item| {
                        let metadata = std::fs::symlink_metadata(&item.source).ok()?;
                        if !metadata.file_type().is_file() {
                            return None;
                        }
                        let modified = metadata.modified().ok()?;
                        Some((item.source.clone(), modified))
                    })
                    .collect();
                let _ = tx.send((id, plan, planned_duplicate_mtimes));
            }
            // При панике `tx` закрывается, не отправив результат: UI увидит
            // `TryRecvError::Disconnected` и сбросит ожидание.
            ctx2.request_repaint();
        });
    if let Err(error) = spawn {
        state.scanning = false;
        state.scan_cancel = None;
        state.scan_progress = None;
        state.scan_dir = None;
        state.scan_rx = None;
        state.status = Some((
            format!("Не удалось запустить фоновую задачу построения плана: {error}"),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
    }
}

/// Опрашивает канал построения Dry-Run плана. Вызывается из `update()` в
/// каждом кадре, независимо от активной вкладки и режима анимаций.
pub(super) fn poll_smart_scan(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let Some(rx) = app.smart_organizer.scan_rx.take() else {
        return;
    };
    let (received, disconnected) = match rx.try_recv() {
        Ok(message) => (Some(message), false),
        Err(std::sync::mpsc::TryRecvError::Empty) => (None, false),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => (None, true),
    };
    if let Some((id, plan, planned_duplicate_mtimes)) = received {
        handle_smart_scan_finished(app, id, plan, planned_duplicate_mtimes, ctx);
    } else if disconnected {
        handle_smart_scan_disconnected(app, ctx);
    } else {
        if let Some(progress) = app.smart_organizer.scan_progress.as_ref() {
            let seen = progress.load(Ordering::Relaxed);
            app.smart_organizer.scanned = seen;
            if app.smart_organizer.scanning && !app.smart_organizer.is_scan_cancelling() {
                app.smart_organizer.status = Some((
                    format!("Построение плана сортировки… Просмотрено файлов: {seen}"),
                    false,
                ));
            }
        }
        app.smart_organizer.scan_rx = Some(rx);
    }
    if app.smart_organizer.scanning {
        // Гарантированный кадр даже при AnimationMode::Off: обновляем прогресс.
        ctx.request_repaint();
    }
}

fn handle_smart_scan_disconnected(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    state.scanning = false;
    state.scan_cancel = None;
    state.scan_progress = None;
    state.scan_dir = None;
    state.scan_rx = None;
    state.plan = None;
    state.last_chart = None;
    state.planned_duplicate_mtimes.clear();
    state.status = Some((
        "Фоновая задача построения плана сортировки неожиданно завершилась. План не построен — проверьте доступ к папкам и запустите построение ещё раз.".to_string(),
        true,
    ));
    app.set_status(
        "Построение плана сортировки прервано: фоновый поток завершился с ошибкой.".to_string(),
        true,
    );
    app.play_sound(SoundEvent::Warning);
    ctx.request_repaint();
}

fn start_smart_move(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    let Some(plan) = state.plan.clone() else {
        state.status = Some((
            "Сначала постройте план сортировки кнопкой «ПОСТРОИТЬ ПЛАН СОРТИРОВКИ».".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    };
    if plan.depth.restructures() && !state.vacuum_ack {
        state.status = Some((
            "Подтвердите чекбоксом, что понимаете изменение структуры подпапок.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    if plan.selected_move_count() == 0 {
        state.status = Some(("Нет отмеченных файлов для переноса.".to_string(), true));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.moving = true;
    // Диаграмма после завершения переноса должна показать распределение
    // именно этого запуска, даже если план будет очищен.
    state.last_chart = Some(smart_chart_buckets(&plan));
    state.execution_errors.clear();
    state.status = Some((
        format!("Перенос по плану: {} файл(ов)…", plan.selected_move_count()),
        false,
    ));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut outcome = smart_organizer::execute_smart_plan(&plan);
        if let Err(error) = smart_organizer::record_undo_transaction(&outcome.transaction) {
            outcome
                .errors
                .push(format!("не удалось записать Undo-журнал: {error}"));
        }
        let _ = tx.send(UiMessage::SmartOrganizerMoveFinished(Box::new(outcome)));
        ctx2.request_repaint();
    });
}

fn blake3_file_hash(path: &Path) -> std::io::Result<blake3::Hash> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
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

/// Повторно проверяет обе копии прямо перед отправкой источника в корзину.
/// При любом сомнении возвращает причину пропуска: оригиналы и изменённые
/// файлы не должны попадать в корзину.
fn verify_duplicate_before_trash(
    item: &smart_organizer::SmartItem,
    planned_modified: Option<std::time::SystemTime>,
) -> Result<FileInfo, String> {
    let Some(keeper) = item.duplicate_of.as_deref() else {
        return Err(format!(
            "{}: пропущен — не указана сохраняемая копия",
            item.source.display()
        ));
    };
    if keeper == item.source {
        return Err(format!(
            "{}: пропущен — сохраняемая копия совпадает с источником",
            item.source.display()
        ));
    }

    let source_meta = match std::fs::symlink_metadata(&item.source) {
        Ok(meta) if meta.file_type().is_file() => meta,
        Ok(_) => {
            return Err(format!(
                "{}: пропущен — источник больше не является обычным файлом",
                item.source.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "{}: пропущен — источник не найден или недоступен: {error}",
                item.source.display()
            ));
        }
    };
    let keeper_meta = match std::fs::symlink_metadata(keeper) {
        Ok(meta) if meta.file_type().is_file() => meta,
        Ok(_) => {
            return Err(format!(
                "{}: пропущен — сохраняемая копия {} больше не является обычным файлом",
                item.source.display(),
                keeper.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "{}: пропущен — сохраняемая копия {} не найдена или недоступна: {error}",
                item.source.display(),
                keeper.display()
            ));
        }
    };

    let planned_modified = match planned_modified {
        Some(modified) => modified,
        None => {
            return Err(format!(
                "{}: пропущен — в плане нет времени изменения источника",
                item.source.display()
            ));
        }
    };
    let modified_matches = |meta: &std::fs::Metadata| {
        meta.modified()
            .is_ok_and(|modified| modified == planned_modified)
    };
    let check_planned_source = |meta: &std::fs::Metadata| -> Result<(), String> {
        if meta.len() != item.size {
            return Err(format!(
                "{}: пропущен — размер источника изменился (по плану {}, сейчас {})",
                item.source.display(),
                item.size,
                meta.len()
            ));
        }
        if !modified_matches(meta) {
            return Err(format!(
                "{}: пропущен — время изменения источника не совпадает с планом",
                item.source.display()
            ));
        }
        Ok(())
    };
    check_planned_source(&source_meta)?;
    if source_meta.len() != keeper_meta.len() {
        return Err(format!(
            "{}: пропущен — размер сохраняемой копии {} не совпадает с источником",
            item.source.display(),
            keeper.display()
        ));
    }

    let source_hash = blake3_file_hash(&item.source).map_err(|error| {
        format!(
            "{}: пропущен — не удалось вычислить BLAKE3 источника: {error}",
            item.source.display()
        )
    })?;
    let keeper_hash = blake3_file_hash(keeper).map_err(|error| {
        format!(
            "{}: пропущен — не удалось вычислить BLAKE3 копии {}: {error}",
            item.source.display(),
            keeper.display()
        )
    })?;
    if source_hash != keeper_hash {
        return Err(format!(
            "{}: пропущен — содержимое больше не совпадает байт-в-байт с копией {}",
            item.source.display(),
            keeper.display()
        ));
    }

    // Контрольная повторная проверка после чтения обоих файлов: если файл
    // изменился во время хеширования, он также остаётся на месте.
    let final_source = std::fs::symlink_metadata(&item.source).map_err(|error| {
        format!(
            "{}: пропущен — источник исчез после проверки: {error}",
            item.source.display()
        )
    })?;
    if !final_source.file_type().is_file() {
        return Err(format!(
            "{}: пропущен — источник после проверки больше не является обычным файлом",
            item.source.display()
        ));
    }
    check_planned_source(&final_source)?;
    let final_keeper = std::fs::symlink_metadata(keeper).map_err(|error| {
        format!(
            "{}: пропущен — сохраняемая копия {} исчезла после проверки: {error}",
            item.source.display(),
            keeper.display()
        )
    })?;
    if !final_keeper.file_type().is_file() || final_keeper.len() != item.size {
        return Err(format!(
            "{}: пропущен — сохраняемая копия {} изменилась после проверки",
            item.source.display(),
            keeper.display()
        ));
    }
    let modified = final_source.modified().map_err(|error| {
        format!(
            "{}: пропущен — не удалось получить время изменения источника: {error}",
            item.source.display()
        )
    })?;
    Ok(FileInfo {
        path: item.source.clone(),
        size: final_source.len(),
        modified,
    })
}

fn start_smart_duplicates_trash(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    let Some(plan) = state.plan.clone() else {
        return;
    };
    let selection = plan.effective_selection();
    let duplicates: Vec<smart_organizer::SmartItem> = plan
        .items
        .iter()
        .zip(selection)
        .filter(|(item, selected)| *selected && !item.is_dir && item.duplicate_of.is_some())
        .map(|(item, _)| item.clone())
        .collect();
    if duplicates.is_empty() {
        state.status = Some((
            "Нет отмеченных дублей для удаления в корзину.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.trash_busy = true;
    state.status = Some((
        format!(
            "Перемещение дублей в корзину: {} файл(ов)…",
            duplicates.len()
        ),
        false,
    ));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    let planned_mtimes = state.planned_duplicate_mtimes.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let mut trashed = 0_usize;
        let mut errors = Vec::new();
        for item in duplicates {
            let planned_modified = planned_mtimes.get(&item.source).copied();
            let info = match verify_duplicate_before_trash(&item, planned_modified) {
                Ok(info) => info,
                Err(reason) => {
                    errors.push(reason);
                    continue;
                }
            };
            match remove_scanned_file_detailed(&info, RemovalMode::Trash, false) {
                Ok(_) => trashed += 1,
                Err(failure) => errors.push(failure.message),
            }
        }
        let _ = tx.send(UiMessage::SmartOrganizerDuplicatesFinished { trashed, errors });
        ctx2.request_repaint();
    });
}

fn start_undo(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let state = &mut app.smart_organizer;
    if state.is_busy() {
        return;
    }
    if !state.undo_available {
        state.status = Some((
            "Отменять нечего: в журнале нет транзакций сортировки.".to_string(),
            true,
        ));
        app.play_sound(SoundEvent::Warning);
        return;
    }
    state.undo_busy = true;
    state.status = Some(("Откат последней сортировки из журнала…".to_string(), false));
    let tx = app.tx.clone();
    let ctx2 = ctx.clone();
    ctx.request_repaint();
    std::thread::spawn(move || {
        let journal = smart_organizer::undo_last_transaction();
        let outcome = UndoOutcome {
            restored: journal.outcome.restored,
            errors: journal.outcome.errors.clone(),
            failed_records: journal.outcome.failed_records.clone(),
        };
        let _ = tx.send(UiMessage::SmartOrganizerUndoFinished {
            outcome: Box::new(outcome),
            had_transaction: journal.had_transaction,
        });
        let _ = journal.remaining_transactions;
        ctx2.request_repaint();
    });
}

pub(super) fn handle_smart_scan_finished(
    app: &mut VideoDupesApp,
    id: u64,
    plan: SmartPlan,
    planned_duplicate_mtimes: PlannedDuplicateMtimes,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    if id != state.scan_id {
        return;
    }
    state.scanning = false;
    state.scan_rx = None;
    state.scan_progress = None;
    state.scan_dir = None;
    let cancelled = state
        .scan_cancel
        .take()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled {
        state.status = Some(("Построение плана отменено.".to_string(), false));
        ctx.request_repaint();
        return;
    }
    state.scanned = plan.scanned;
    state.errors = plan.errors.len() as u64;
    let (dirs, files, protected) = plan.summary();
    let summary = format!(
        "План сортировки: будет создано папок — {dirs}; перемещено файлов — {files}; Защищено и пропущено папок ПО/игр — {protected}. Пропущено: свежих — {}; заблокированных — {}; дублей — {}; помех — {}; скрытых/«только для чтения» — {}.",
        plan.skipped_cooldown,
        plan.skipped_locked,
        plan.skipped_duplicates,
        plan.skipped_junk,
        plan.skipped_hidden_readonly
    );
    state.vacuum_ack = false;
    state.depth = plan.depth;
    state.execution_errors.clear();
    state.plan = Some(plan);
    state.planned_duplicate_mtimes = planned_duplicate_mtimes;
    state.status = Some((summary, false));
    app.play_sound(SoundEvent::ScanComplete);
    app.queue_scan_toast(
        ctx,
        AppTab::SortSmart,
        "ПЛАН УМНОЙ РАСКЛАДКИ ГОТОВ",
        format!("Папок: {dirs} · файлов к переносу: {files}"),
    );
    ctx.request_repaint();
}

pub(super) fn handle_smart_move_finished(
    app: &mut VideoDupesApp,
    outcome: SmartMoveOutcome,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.moving = false;
    state.undo_available = true;
    if outcome.moved > 0 {
        // Объём перенесённых файлов считаем по плану до того, как он будет
        // очищен после успешного завершения.
        let moved_sources: std::collections::HashSet<PathBuf> = outcome
            .transaction
            .moved_files
            .iter()
            .map(|record| record.source.clone())
            .collect();
        let sorted_bytes = state.plan.as_ref().map_or(0, |plan| {
            plan.items
                .iter()
                .filter(|item| moved_sources.contains(&item.source))
                .map(|item| item.size)
                .fold(0_u64, u64::saturating_add)
        });
        app.audit_log = crate::audit_log::record(
            crate::audit_log::AuditKind::Sorted,
            "СОРТИРОВКА",
            &format!("Умная раскладка: перенесено файлов {}", outcome.moved),
            outcome.moved as u64,
            sorted_bytes,
        );
    }
    let errors = outcome.errors.len();
    state.execution_errors = outcome.errors.clone();
    // Показываем первую реальную причину сбоя (имя файла + текст io::Error),
    // чтобы «ошибок — N» не оставалось без диагностики.
    let reason = outcome
        .errors
        .first()
        .map(|error| format!(" (причина: {error})"))
        .unwrap_or_default();
    let summary = format!(
        "Сортировка завершена: перенесено {}; дублей в цели — {}; переименовано — {}; ошибок — {}{}.",
        outcome.moved,
        outcome.duplicates.len(),
        outcome.renamed,
        errors,
        reason
    );
    // При частичных ошибках сохраняем в плане ещё не перенесённые элементы,
    // чтобы кнопка выполнения осталась активной и можно было повторить попытку.
    let moved_sources: std::collections::HashSet<PathBuf> = outcome
        .transaction
        .moved_files
        .iter()
        .map(|record| record.source.clone())
        .collect();
    let mut remaining_selected = 0_usize;
    if errors > 0 {
        if let Some(plan) = state.plan.as_mut() {
            plan.items
                .retain(|item| !moved_sources.contains(&item.source) && item.source.exists());
            remaining_selected = plan.selected_move_count();
        }
        if remaining_selected == 0 {
            state.plan = None;
            state.planned_duplicate_mtimes.clear();
        }
    } else {
        state.plan = None;
        state.planned_duplicate_mtimes.clear();
    }
    // Если перенести ничего не удалось и план исчез, не показываем устаревшую
    // диаграмму как результат успешной сортировки.
    if errors > 0 && state.plan.is_none() && outcome.moved == 0 {
        state.last_chart = None;
    }
    state.vacuum_ack = false;
    state.status = Some((summary.clone(), errors > 0));
    let moved_any = outcome.moved > 0 || !outcome.duplicates.is_empty() || outcome.renamed > 0;
    let rescan = state.depth.restructures() || state.mode == SmartMode::Extensions;
    app.set_status(summary, errors > 0);
    app.play_sound(if errors > 0 || !moved_any {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    if rescan && errors == 0 {
        start_smart_scan_with_current_options(app, ctx);
    }
    ctx.request_repaint();
}

pub(super) fn handle_smart_duplicates_finished(
    app: &mut VideoDupesApp,
    trashed: usize,
    errors: Vec<String>,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.trash_busy = false;
    let text = format!(
        "Дубли-источники (BLAKE3): перемещено в корзину — {}; ошибок — {}.",
        trashed,
        errors.len()
    );
    if !errors.is_empty() {
        state.status = Some((format!("{text} {}", errors[0]), true));
    } else {
        state.status = Some((text.clone(), false));
    }
    state.plan = None;
    state.last_chart = None;
    state.planned_duplicate_mtimes.clear();
    let is_error = !errors.is_empty();
    app.set_status(text, is_error);
    app.play_sound(if is_error || trashed == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    start_smart_scan_with_current_options(app, ctx);
    ctx.request_repaint();
}

pub(super) fn handle_smart_undo_finished(
    app: &mut VideoDupesApp,
    outcome: UndoOutcome,
    had_transaction: bool,
    ctx: &egui::Context,
) {
    let state = &mut app.smart_organizer;
    state.undo_busy = false;
    state.undo_available = smart_organizer::has_undo_journal(&smart_organizer::undo_journal_path());
    let failed = outcome.failed_records.len();
    let text = if had_transaction {
        format!(
            "Отмена сортировки: возвращено файлов — {}; не удалось вернуть — {}.",
            outcome.restored, failed
        )
    } else {
        "Отмена: активный Undo-журнал пуст.".to_string()
    };
    state.status = Some((text.clone(), failed > 0 || !had_transaction));
    app.set_status(text, failed > 0 || !had_transaction);
    app.play_sound(if !had_transaction || failed > 0 || outcome.restored == 0 {
        SoundEvent::Warning
    } else {
        SoundEvent::ActionSuccess
    });
    if outcome.restored > 0 {
        start_smart_scan_with_current_options(app, ctx);
    }
    ctx.request_repaint();
}

/// Компактный круглый значок «(?)» с подсказкой по наведению.
fn help_badge(ui: &mut Ui, text: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    painter.circle_filled(center, 7.5, Color32::from_rgb(42, 16, 22));
    painter.circle_stroke(
        center,
        7.5,
        Stroke::new(1.0_f32, Color32::from_rgb(0x8E, 0x18, 0x24)),
    );
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        "?",
        FontId::proportional(10.0),
        Color32::from_rgb(255, 120, 128),
    );
    response.on_hover_text(text)
}

/// Заголовок настройки с круглой подсказкой вместо длинного серого абзаца.
fn setting_title(ui: &mut Ui, title: &str, help: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
        ui.label(RichText::new(title).size(11.5).color(MUTED).strong());
        help_badge(ui, help);
    });
}

/// Кликабельная «пилюля» выбора режима/глубины. Активная — с красным акцентом.
fn pill_button(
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
        egui::Button::new(RichText::new(label).size(11.5).color(text_color).strong())
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(12))
            .min_size(vec2(width, 27.0)),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderAction {
    None,
    Select,
    Open,
}

/// Карточка подпапки в стиле плиток дисков: тонкая красная векторная иконка,
/// имя, бейдж выбора и действие «Открыть».
fn folder_card(
    ui: &mut Ui,
    path: &std::path::Path,
    selected: bool,
    width: f32,
    enabled: bool,
) -> FolderAction {
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let fill = if selected {
        Color32::from_rgb(42, 16, 21)
    } else {
        CARD
    };
    let stroke = if selected {
        Stroke::new(1.4_f32, ACCENT_BRIGHT)
    } else {
        Stroke::new(1.0_f32, CARD_BORDER)
    };
    let icon_color = if selected {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(200, 40, 48)
    };
    let mut open_clicked = false;
    let frame = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_width((width - 18.0).max(80.0));
            ui.set_min_height(44.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
                let (icon, _) = ui.allocate_exact_size(vec2(27.0, 21.0), Sense::hover());
                fx::paint_folder_icon(ui.painter(), icon, icon_color, 1.3);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    ui.add(
                        egui::Label::new(RichText::new(name).size(12.0).color(WHITE).strong())
                            .truncate(),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
                        if selected {
                            ui.label(
                                RichText::new("• ВЫБРАНА")
                                    .size(9.5)
                                    .color(ACCENT_BRIGHT)
                                    .strong(),
                            );
                        }
                        let open =
                            egui::Button::new(RichText::new("Открыть").size(9.8).color(MUTED))
                                .frame(false)
                                .min_size(vec2(0.0, 14.0));
                        if ui
                            .add_enabled(enabled, open)
                            .on_hover_text("Открыть папку")
                            .clicked()
                        {
                            open_clicked = true;
                        }
                    });
                });
            });
        });
    let response = frame.response.interact(Sense::click());
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if !enabled {
        return FolderAction::None;
    }
    if response.double_clicked() || open_clicked {
        FolderAction::Open
    } else if response.clicked() {
        FolderAction::Select
    } else {
        FolderAction::None
    }
}

/// Путь разбивается на цепочку предков от корня диска к текущей папке.
fn breadcrumb_parts(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut parts: Vec<PathBuf> = dir
        .ancestors()
        .filter(|path| !path.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .collect();
    parts.reverse();
    parts
}

fn smart_left_panel(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    start_scan_clicked: &mut bool,
    cancel_clicked: &mut bool,
) {
    let busy = app.smart_organizer.is_busy();
    let scanning = app.smart_organizer.scanning;
    let cancelling = app.smart_organizer.is_scan_cancelling();
    let scanned = app.smart_organizer.scanned;
    let status = app.smart_organizer.status.clone();
    let operation_busy = app.smart_organizer.moving || app.smart_organizer.trash_busy;
    let selected_folder = app.smart_organizer.selected_folder.clone();
    let can_scan = !busy
        && selected_folder
            .as_ref()
            .is_some_and(|folder| folder.is_dir() && smart_organizer::vacuum_guard(folder).is_ok());
    let active_drive = app.smart_organizer.browser_drive.clone();
    let drives = smart_organizer::available_drives();

    settings_shell(
        ui,
        "КОНФИГУРАЦИЯ",
        "СОРТИРОВКА // УМНАЯ РАСКЛАДКА · ИСТОЧНИКИ · РЕЖИМ",
        "vd_smart_left",
        |ui| {
            // 1) ВЕРХ: источники — общая сетка дисков 2×2 и выбор конкретной папки.
            config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
                // Общий виджет приложения показывает полную карточку диска
                // (%, свободно/всего ГБ, сегментную шкалу). Для «Умной раскладки»
                // он служит только навигатором: выбор диска/папки открывает её
                // в центре и не добавляет корень диска в источники сканирования.
                let mut picker_sources: Vec<PathBuf> = Vec::new();
                if let Some(drive) = active_drive.clone() {
                    picker_sources.push(drive);
                }
                if let Some(folder) = selected_folder.clone() {
                    if !picker_sources.iter().any(|path| same_path(path, &folder)) {
                        picker_sources.push(folder);
                    }
                }
                let before = picker_sources.clone();
                let sources_changed = source_picker_block(
                    ui,
                    "vd_smart_drive_chips",
                    &drives,
                    &mut picker_sources,
                    "Выберите исходную папку или диск",
                    !busy,
                    &mut app.last_clicked_drive,
                );
                if sources_changed {
                    let added = picker_sources
                        .iter()
                        .find(|path| !before.iter().any(|old| same_path(old, path)))
                        .cloned();
                    let removed = before
                        .iter()
                        .find(|path| !picker_sources.iter().any(|new| same_path(new, path)))
                        .cloned();
                    if let Some(path) = added {
                        if crate::config::is_drive_root(&path) || path.parent().is_none() {
                            app.smart_organizer.browse_to(path);
                        } else {
                            app.smart_organizer.select_folder(path.clone());
                            let parent = path
                                .parent()
                                .map(std::path::Path::to_path_buf)
                                .unwrap_or(path);
                            app.smart_organizer.browse_to(parent);
                            app.config_dirty = true;
                        }
                    } else if let Some(path) = removed {
                        if crate::config::is_drive_root(&path) || path.parent().is_none() {
                            app.smart_organizer.browse_to(path);
                        } else if selected_folder
                            .as_ref()
                            .is_some_and(|folder| same_path(folder, &path))
                        {
                            app.smart_organizer.selected_folder = None;
                            app.smart_organizer.sources.clear();
                            app.smart_organizer.reset_results_after_layout_change();
                            app.config_dirty = true;
                        }
                    }
                }
                ui.add_space(3.0);
                match &selected_folder {
                    Some(folder) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("ВЫБРАНО: {}", folder.display()))
                                    .size(10.5)
                                    .color(ACCENT_BRIGHT)
                                    .strong(),
                            )
                            .wrap(),
                        );
                    }
                    None => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Нажмите на диск, затем выберите нужную папку в центре. Корень диска для сортировки не выбирается.",
                                )
                                .size(10.5)
                                .color(MUTED),
                            )
                            .wrap(),
                        );
                    }
                }
            });

            // 2) НИЖЕ: режим, глубина и порог — компактные пилюли с «(?)».
            config_card_icon(
                ui,
                Some(CardIcon::Filters),
                "РЕЖИМ, ГЛУБИНА И ПОРОГ",
                |ui| {
                    let mut mode = app.smart_organizer.mode;
                    let mut depth = app.smart_organizer.depth;
                    let mut threshold = app.smart_organizer.min_files_threshold as u32;
                    let mut cooldown = app.smart_organizer.cooldown_minutes as u32;
                    let mut include_hidden = app.smart_organizer.include_hidden_and_readonly;
                    let mut organize_by_date = app.smart_organizer.organize_media_by_date;
                    ui.add_enabled_ui(!busy, |ui| {
                        setting_title(
                            ui,
                            "РЕЖИМ",
                            "Смысловые категории: Изображения, Документы, Видео, Аудио, Архивы, Программы, Прочее.\nСтрого по расширениям: папки JPG, PDF, MP4 и т. д.\nПроекты, игры и установленные программы защищены предохранителями.",
                        );
                        let width = ui.available_width().max(120.0);
                        for option in SmartMode::ALL {
                            if pill_button(ui, option.label(), mode == option, true, width).clicked()
                            {
                                mode = option;
                            }
                        }
                        ui.add_space(5.0);
                        setting_title(
                            ui,
                            "ГЛУБИНА СКАНИРОВАНИЯ",
                            "Точечная сортировка — только файлы верхнего уровня, вложенные папки не затрагиваются.\nЛокальная рекурсивная — категории создаются внутри каждой подпапки.\nСобрать из подпапок — все файлы из вложенных папок собираются в категории в корне выбранной папки, опустевшие подпапки удаляются; требуется подтверждение.\nВыровнять папку — все файлы из вложенных подпапок достаются прямо в корень выбранной папки без категорий, одноимённые получают суффикс (1), (2); пустые подпапки удаляются, откат доступен через Undo.",
                        );
                        for option in ScanDepth::ALL {
                            if pill_button(ui, option.label(), depth == option, true, width).clicked()
                            {
                                depth = option;
                            }
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                            ui.label(
                                RichText::new("ПОРОГ ФАЙЛОВ ≥").size(11.5).color(MUTED).strong(),
                            );
                            help_badge(
                                ui,
                                "Категория создаётся при наличии не меньше N файлов; иначе файлы уходят в «Прочее».",
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_sized(
                                    vec2(56.0, 22.0),
                                    egui::DragValue::new(&mut threshold)
                                        .speed(0.2)
                                        .range(1..=100_000),
                                );
                            });
                        });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                            ui.label(RichText::new("СВЕЖИЕ, МИН").size(11.5).color(MUTED).strong());
                            help_badge(
                                ui,
                                "Файлы моложе этого буфера (в минутах) не перемещаются. 0 — отключить буфер.",
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_sized(
                                    vec2(56.0, 22.0),
                                    egui::DragValue::new(&mut cooldown)
                                        .speed(1.0)
                                        .range(0..=100_000),
                                );
                            });
                        });
                        ui.add_space(7.0);
                        let toggle_label = format!(
                            "{} СОРТИРОВАТЬ СКРЫТЫЕ ФАЙЛЫ  //  {}",
                            if include_hidden { "●" } else { "○" },
                            if include_hidden { "ВКЛ" } else { "ВЫКЛ" }
                        );
                        let toggle = egui::Button::new(
                            RichText::new(toggle_label)
                                .size(11.2)
                                .color(if include_hidden { WHITE } else { TEXT })
                                .strong(),
                        )
                        .fill(if include_hidden {
                            Color32::from_rgb(70, 16, 22)
                        } else {
                            Color32::from_rgb(20, 18, 22)
                        })
                        .stroke(if include_hidden {
                            Stroke::new(1.2_f32, ACCENT_BRIGHT)
                        } else {
                            Stroke::new(1.0_f32, BORDER)
                        })
                        .corner_radius(CornerRadius::same(4))
                        .min_size(vec2(ui.available_width().max(120.0), 30.0));
                        if ui
                            .add(toggle)
                            .on_hover_text(
                                "Включает скрытые файлы и папки (FILE_ATTRIBUTE_HIDDEN) в план сортировки. Системные каталоги (Windows, $RECYCLE.BIN, System Volume Information), установленные программы и игры защищены и не затрагиваются.",
                            )
                            .clicked()
                        {
                            include_hidden = !include_hidden;
                        }
                        ui.add_space(5.0);
                        let date_label = format!(
                            "{} РАСКЛАДЫВАТЬ МЕДИА ПО ДАТЕ (ГОД / МЕСЯЦ)  //  {}",
                            if organize_by_date { "●" } else { "○" },
                            if organize_by_date { "ВКЛ" } else { "ВЫКЛ" }
                        );
                        let date_toggle = egui::Button::new(
                            RichText::new(date_label)
                                .size(11.2)
                                .color(if organize_by_date { WHITE } else { TEXT })
                                .strong(),
                        )
                        .fill(if organize_by_date {
                            Color32::from_rgb(70, 16, 22)
                        } else {
                            Color32::from_rgb(20, 18, 22)
                        })
                        .stroke(if organize_by_date {
                            Stroke::new(1.2_f32, ACCENT_BRIGHT)
                        } else {
                            Stroke::new(1.0_f32, BORDER)
                        })
                        .corner_radius(CornerRadius::same(4))
                        .min_size(vec2(ui.available_width().max(120.0), 30.0));
                        if ui
                            .add(date_toggle)
                            .on_hover_text(
                                "Изображения и Видео будут разложены по локальной дате файла: Категория\\ГГГГ\\ГГГГ-ММ\\файл. По умолчанию выключено.",
                            )
                            .clicked()
                        {
                            organize_by_date = !organize_by_date;
                        }
                    });
                    if mode != app.smart_organizer.mode
                        || depth != app.smart_organizer.depth
                        || threshold as usize != app.smart_organizer.min_files_threshold
                        || cooldown as u64 != app.smart_organizer.cooldown_minutes
                        || include_hidden != app.smart_organizer.include_hidden_and_readonly
                        || organize_by_date != app.smart_organizer.organize_media_by_date
                    {
                        app.smart_organizer.mode = mode;
                        app.smart_organizer.depth = depth;
                        app.smart_organizer.min_files_threshold = (threshold as usize).max(1);
                        app.smart_organizer.cooldown_minutes = cooldown as u64;
                        app.smart_organizer.include_hidden_and_readonly = include_hidden;
                        app.smart_organizer.organize_media_by_date = organize_by_date;
                        app.config_dirty = true;
                        if !busy {
                            app.smart_organizer.reset_results_after_layout_change();
                        }
                    }
                },
            );
        },
        |ui| {
            // 3) НИЗ: закреплённая основная кнопка построения плана.
            if scanning {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(13.5));
                    ui.label(
                        RichText::new(if cancelling {
                            "ОСТАНОВКА ПОСТРОЕНИЯ…".to_string()
                        } else {
                            format!("ИДЁТ ПОСТРОЕНИЕ ПЛАНА… ПРОСМОТРЕНО: {scanned}")
                        })
                        .size(11.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                    );
                });
            } else if operation_busy {
                ui.label(
                    RichText::new("ИДЁТ ОПЕРАЦИЯ С ФАЙЛАМИ…")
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
            draw_hrule(ui);
            ui.add_space(10.0);
            let (label, enabled) = if scanning {
                if cancelling {
                    ("ОСТАНОВКА…", false)
                } else {
                    ("■ ОСТАНОВИТЬ", true)
                }
            } else {
                ("ПОСТРОИТЬ ПЛАН СОРТИРОВКИ", can_scan)
            };
            let response = cut_button_full(ui, label, ACCENT, WHITE, true, enabled);
            let clicked = if !scanning && !can_scan {
                response
                    .on_hover_text(
                        "Сначала выберите конкретную папку в браузере в центре: корень диска целиком сортировать нельзя.",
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

pub(super) fn show_smart_workspace(app: &mut VideoDupesApp, ctx: &egui::Context) {
    let mut start_scan_clicked = false;
    let mut start_move_clicked = false;
    let mut start_undo_clicked = false;
    let mut cancel_clicked = false;

    // Геометрия левой и правой панелей один в один повторяет «БИТЫЕ ФАЙЛЫ».
    egui::SidePanel::left("vd_smart_settings_panel")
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
            smart_left_panel(ui, app, &mut start_scan_clicked, &mut cancel_clicked);
        });
    egui::SidePanel::right("vd_smart_inspector_panel")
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
            show_smart_inspector(ui, app, width);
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
                    ui.label(
                        RichText::new("СОРТИРОВКА // УМНАЯ РАСКЛАДКА")
                            .size(18.0)
                            .color(WHITE)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "УМНЫЙ СОРТИРОВЩИК ПАПОК  //  ПЛАН СОРТИРОВКИ  //  ПРЕДОХРАНИТЕЛИ  //  РАСШИРЕННЫЙ UNDO",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(8.0);
            draw_hrule(ui);
            ui.add_space(10.0);
            // «Диаграммы»: до появления данных показываем единую компактную
            // карточку-заглушку вместо пустой сетки осей.
            let chart_now = ui.input(|input| input.time);
            let chart_animate = app.config.animations == AnimationMode::Full;
            show_smart_charts(ui, app, chart_now, chart_animate);
            let width = ui.available_width().max(160.0);
            show_smart_preview(
                ui,
                app,
                ctx,
                width,
                &mut start_undo_clicked,
                &mut start_move_clicked,
            );
        });

    if start_scan_clicked {
        app.config_dirty = true;
        start_smart_scan(app, ctx);
    }
    if cancel_clicked {
        app.smart_organizer.cancel_scan();
    }
    if start_move_clicked {
        start_smart_move(app, ctx);
    }
    if start_undo_clicked {
        start_undo(app, ctx);
    }
}

/// Интерактивный браузер папок выбранного диска. Открытие диска и переходы
/// по папкам только читают каталоги и никогда не запускают сканирование.
fn show_folder_browser(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    ensure_browser_ready(&mut app.smart_organizer);
    let busy = app.smart_organizer.is_busy();
    let browser_dir = app.smart_organizer.browser_dir.clone();
    let selected = app.smart_organizer.selected_folder.clone();
    let entries = app.smart_organizer.browser_entries.clone();
    let browser_error = app.smart_organizer.browser_error.clone();
    let mut navigate_to: Option<PathBuf> = None;
    let mut select_folder: Option<PathBuf> = None;
    let mut dialog = false;
    let inner_w = (width - 26.0).max(150.0);

    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
                ui.label(
                    RichText::new("ВЫБОР ПАПКИ ДЛЯ СОРТИРОВКИ")
                        .size(14.0)
                        .color(WHITE)
                        .strong(),
                );
                help_badge(
                    ui,
                    "Нажмите на диск слева, затем откройте нужную папку. Один клик по карточке — выбрать папку, двойной клик или «Открыть» — войти внутрь. Корень диска целиком сортировать нельзя, а скрытые пользовательские папки теперь показываются в списке.",
                );
            });
            ui.add_space(4.0);
            if let Some(dir) = &browser_dir {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(3.0, 2.0);
                    let parts = breadcrumb_parts(dir);
                    for (index, part) in parts.iter().enumerate() {
                        if index > 0 {
                            ui.label(RichText::new(">").size(12.0).color(MUTED));
                        }
                        let label = if index == 0 {
                            part.display().to_string()
                        } else {
                            part.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| part.display().to_string())
                        };
                        let is_current = index + 1 == parts.len();
                        let link = ui.add(
                            egui::Label::new(
                                RichText::new(label)
                                    .size(12.0)
                                    .color(if is_current { WHITE } else { ACCENT_BRIGHT })
                                    .strong(),
                            )
                            .sense(Sense::click()),
                        );
                        if link.clicked() && !busy {
                            navigate_to = Some(part.clone());
                        }
                    }
                });
            } else {
                ui.label(RichText::new("Диск не выбран").size(12.0).color(MUTED));
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let up_enabled = !busy
                    && browser_dir
                        .as_ref()
                        .and_then(|dir| dir.parent())
                        .is_some();
                let up = ui.add_enabled(
                    up_enabled,
                    egui::Button::new(
                        RichText::new("⬆ Наверх")
                            .size(11.5)
                            .color(if up_enabled { WHITE } else { MUTED }),
                    )
                    .fill(Color32::from_rgb(24, 20, 26))
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(3))
                    .min_size(vec2(96.0, 28.0)),
                );
                if up.clicked() {
                    if let Some(parent) = browser_dir.as_ref().and_then(|dir| dir.parent()) {
                        navigate_to = Some(parent.to_path_buf());
                    }
                }
                let via_dialog = ui.add_enabled(
                    !busy,
                    egui::Button::new(
                        RichText::new("+ ВЫБРАТЬ ЧЕРЕЗ ОКНО")
                            .size(11.5)
                            .color(if busy { MUTED } else { WHITE }),
                    )
                    .fill(Color32::from_rgb(24, 20, 26))
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(3))
                    .min_size(vec2(170.0, 28.0)),
                );
                if via_dialog.clicked() {
                    dialog = true;
                }
            });
            ui.add_space(5.0);
            let banner_fill = if selected.is_some() {
                Color32::from_rgb(42, 16, 21)
            } else {
                Color32::from_rgb(20, 18, 22)
            };
            Frame::new()
                .fill(banner_fill)
                .stroke(Stroke::new(
                    1.0_f32,
                    if selected.is_some() {
                        ACCENT
                    } else {
                        CARD_BORDER
                    },
                ))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_width((inner_w - 20.0).max(80.0));
                    let text = match &selected {
                        Some(folder) => {
                            format!("Выбрана папка для сортировки: {}", folder.display())
                        }
                        None => "Выбрана папка для сортировки: пока не выбрана".to_string(),
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .size(11.8)
                                .color(if selected.is_some() { WHITE } else { MUTED })
                                .strong(),
                        )
                        .wrap(),
                    );
                });
            ui.add_space(6.0);
            let is_drive_root = browser_dir.as_ref().is_some_and(|dir| {
                crate::config::is_drive_root(dir) || dir.parent().is_none()
            });
            // Предупреждение о корне диска относится только к попытке выбрать
            // сам корень. Если пользователь уже выбрал корректную подпапку
            // (например, E:\Второй экран), просмотр корня E:\ его не включает.
            let has_selected_subfolder = selected.as_ref().is_some_and(|folder| {
                !crate::config::is_drive_root(folder) && folder.parent().is_some()
            });
            let can_take_current = !busy && browser_dir.is_some() && !is_drive_root;
            let take = cut_button_full(
                ui,
                "ВЫБРАТЬ ЭТУ ПАПКУ ДЛЯ СОРТИРОВКИ",
                ACCENT,
                WHITE,
                true,
                can_take_current,
            );
            let take_clicked = if !can_take_current && !busy && is_drive_root {
                take.on_hover_text(
                    "Корень диска сортировать целиком нельзя: откройте нужную папку внутри диска.",
                )
                .clicked()
            } else {
                take.clicked()
            };
            if take_clicked {
                if let Some(dir) = browser_dir.clone() {
                    select_folder = Some(dir);
                }
            }
            if is_drive_root && !has_selected_subfolder {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Корень диска нельзя сортировать целиком. Откройте нужную папку внутри диска и выберите её.",
                        )
                        .size(11.0)
                        .color(ACCENT_BRIGHT),
                    )
                    .wrap(),
                );
            }
            if let Some(error) = &browser_error {
                ui.add(
                    egui::Label::new(
                        RichText::new(error)
                            .size(11.0)
                            .color(Color32::from_rgb(222, 150, 130)),
                    )
                    .wrap(),
                );
            }
            ui.add_space(6.0);
            if entries.is_empty() {
                ui.label(
                    RichText::new("В этой папке нет подпапок для показа.")
                        .size(11.5)
                        .color(MUTED),
                );
            } else {
                let gap = 8.0;
                let cell_w = ((inner_w - gap) * 0.5).max(110.0);
                for row in entries.chunks(2) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = vec2(gap, 6.0);
                        for folder in row {
                            let is_selected = selected
                                .as_deref()
                                .is_some_and(|current| same_path(current, folder));
                            match folder_card(ui, folder, is_selected, cell_w, !busy) {
                                FolderAction::Open => navigate_to = Some(folder.clone()),
                                FolderAction::Select => select_folder = Some(folder.clone()),
                                FolderAction::None => {}
                            }
                        }
                    });
                }
            }
        });

    if let Some(dir) = navigate_to {
        app.smart_organizer.browse_to(dir);
    }
    if let Some(folder) = select_folder {
        app.smart_organizer.select_folder(folder);
        app.config_dirty = true;
    }
    if dialog {
        let drives = smart_organizer::available_drives();
        let last_active = app
            .last_clicked_drive
            .as_deref()
            .filter(|path| path.is_dir())
            .or(app.smart_organizer.browser_drive.as_deref());
        if let Some(folder) =
            pick_folder_for_drive("Выберите папку для сортировки", &drives, last_active, &[])
        {
            if crate::config::is_drive_root(&folder) || folder.parent().is_none() {
                app.smart_organizer.status = Some((
                    "Корень диска нельзя сортировать целиком — выберите папку внутри диска."
                        .to_string(),
                    true,
                ));
            } else {
                app.smart_organizer.select_folder(folder.clone());
                let parent = folder
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or(folder);
                app.smart_organizer.browse_to(parent);
                app.config_dirty = true;
            }
        }
    }
}

/// Высококонтрастная карточка прогресса построения плана с отменой.
fn show_smart_progress(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    let cancelling = app.smart_organizer.is_scan_cancelling();
    let scanned = app.smart_organizer.scanned;
    let current_dir = app
        .smart_organizer
        .scan_dir
        .as_ref()
        .and_then(|slot| slot.try_lock().ok().map(|guard| guard.clone()))
        .unwrap_or_else(|| "…".to_string());
    let time = ui.input(|input| input.time) as f32;
    let glints = app.config.animations != AnimationMode::Off;
    let mut cancel_clicked = false;
    Frame::new()
        .fill(Color32::from_rgb(24, 14, 18))
        .stroke(Stroke::new(1.2_f32, ACCENT))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(14, 11))
        .show(ui, |ui| {
            ui.set_width((width - 30.0).max(120.0));
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.label(
                    RichText::new(if cancelling {
                        "ОСТАНОВКА ПОСТРОЕНИЯ…"
                    } else {
                        "ПОСТРОЕНИЕ ПЛАНА СОРТИРОВКИ"
                    })
                    .size(14.0)
                    .color(WHITE)
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if cancelling {
                        "ОСТАНОВКА…"
                    } else {
                        "■ ОСТАНОВИТЬ"
                    };
                    if cut_button_sized(
                        ui,
                        label,
                        Some(170.0_f32.min(ui.available_width())),
                        ACCENT,
                        WHITE,
                        true,
                        !cancelling,
                    )
                    .clicked()
                    {
                        cancel_clicked = true;
                    }
                });
            });
            ui.add_space(7.0);
            let bar_w = ui.available_width().max(80.0);
            let (bar_rect, _) = ui.allocate_exact_size(vec2(bar_w, 12.0), Sense::hover());
            fx::paint_progress_scale(ui.painter(), bar_rect, None, time, glints);
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Просмотрено файлов: {scanned}"))
                        .size(12.0)
                        .color(WHITE)
                        .strong(),
                )
                .wrap(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Текущая папка: {current_dir}"))
                        .size(11.0)
                        .color(MUTED),
                )
                .wrap(),
            );
        });
    if cancel_clicked {
        app.smart_organizer.cancel_scan();
    }
}

/// Тёмно-бордовая карточка о пропущенных скрытых и «только для чтения»
/// элементах с кнопкой немедленного повтора сканирования.
fn show_hidden_retry_banner(ui: &mut Ui, skipped: usize, busy: bool, width: f32) -> bool {
    let mut retry_clicked = false;
    Frame::new()
        .fill(Color32::from_rgb(52, 10, 17))
        .stroke(Stroke::new(1.6_f32, ACCENT_BRIGHT))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width((width - 34.0).max(160.0));
            ui.add(
                egui::Label::new(
                    RichText::new("СКРЫТЫЕ ИЛИ «ТОЛЬКО ДЛЯ ЧТЕНИЯ» ЭЛЕМЕНТЫ ПРОПУЩЕНЫ")
                        .size(14.0)
                        .color(WHITE)
                        .strong(),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Обнаружено пропущенных скрытых или защищённых от записи файлов/папок: {skipped}. Хотите повторить сканирование с их учётом?"
                    ))
                    .size(12.5)
                    .color(Color32::from_rgb(238, 214, 218)),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            if cut_button_full(
                ui,
                "ПОВТОРИТЬ С УЧЁТОМ СКРЫТЫХ И «ТОЛЬКО ДЛЯ ЧТЕНИЯ»",
                ACCENT_BRIGHT,
                WHITE,
                true,
                !busy,
            )
            .clicked()
            {
                retry_clicked = true;
            }
        });
    retry_clicked
}

/// Заметная карточка ошибок выполнения плана прямо в центре рабочей области.
fn show_smart_execution_errors(ui: &mut Ui, errors: &[String], width: f32) {
    let total = errors.len();
    let first = errors.first().map(String::as_str).unwrap_or_default();
    let failed_step = if first.contains("[шаг: create_dir]") {
        Some("create_dir — создание папки категории")
    } else if first.contains("[шаг: move_file]") {
        Some("move_file — перенос файла")
    } else {
        None
    };
    let os_code = first
        .split("os error ")
        .nth(1)
        .and_then(|rest| rest.split(|ch: char| !ch.is_ascii_digit()).next())
        .filter(|code| !code.is_empty());
    let has_access_denied = errors
        .iter()
        .any(|error| error.contains("Отказано в доступе") || error.contains("os error 5"));
    Frame::new()
        .fill(Color32::from_rgb(40, 15, 19))
        .stroke(Stroke::new(1.5_f32, ACCENT_BRIGHT))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((width - 26.0).max(120.0));
            ui.label(
                RichText::new(format!("⚠ ОШИБКИ ВЫПОЛНЕНИЯ СОРТИРОВКИ ({total})"))
                    .size(13.0)
                    .color(WHITE)
                    .strong(),
            );
            ui.add_space(4.0);
            if failed_step.is_some() || os_code.is_some() {
                ui.horizontal_wrapped(|ui| {
                    if let Some(step) = failed_step {
                        ui.label(
                            RichText::new(format!("ШАГ СБОЯ: {step}"))
                                .size(11.2)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                    }
                    if let Some(code) = os_code {
                        ui.label(
                            RichText::new(format!("OS ERROR: {code}"))
                                .size(11.2)
                                .color(Color32::from_rgb(255, 205, 210))
                                .strong(),
                        );
                    }
                });
                ui.add_space(3.0);
            }
            if let Some(first) = errors.first() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("ПУТЬ И ПРИЧИНА: {first}"))
                            .size(11.2)
                            .color(WHITE),
                    )
                    .wrap()
                    .selectable(true),
                );
                ui.add_space(4.0);
            }
            if has_access_denied {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Причина: «Отказано в доступе» (os error 5). Проверьте: 1) процесс запущен с обычными правами и не из песочницы/папки с низким уровнем целостности; 2) на диске и в целевой папке не стоит атрибут «Только чтение» и диск не защищён от записи; 3) антивирус или «Контролируемый доступ к папкам» Windows не блокирует запись; 4) файл не открыт другой программой. Затем нажмите «ВЫПОЛНИТЬ СОРТИРОВКУ ПО ПЛАНУ» ещё раз.",
                        )
                        .size(11.8)
                        .color(Color32::from_rgb(255, 205, 210)),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
            }
            for error in errors.iter().skip(1).take(5) {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("• {error}"))
                            .size(11.2)
                            .color(Color32::from_rgb(240, 170, 165)),
                    )
                    .wrap()
                    .selectable(true),
                );
            }
            if total > 6 {
                ui.label(
                    RichText::new(format!("… и ещё {} ошибк(и).", total - 6))
                        .size(11.0)
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Файлы, которые не удалось перенести, сохранены в плане. Устраните причину и нажмите «ВЫПОЛНИТЬ СОРТИРОВКУ ПО ПЛАНУ» ещё раз.",
                    )
                    .size(11.2)
                    .color(TEXT),
                )
                .wrap(),
            );
        });
}

/// Порядок категорий смысловой раскладки в диаграмме.
const SMART_CHART_ORDER: [&str; 7] = [
    "Видео",
    "Изображения",
    "Аудио",
    "Документы",
    "Программы",
    "Архивы",
    "Прочее",
];

/// Собирает распределение отмеченных к переносу файлов по категориям:
/// `(категория, файлов, байт)`. Дубли в цели в перенос не входят.
fn smart_chart_buckets(plan: &SmartPlan) -> Vec<(String, usize, u64)> {
    let selection = plan.effective_selection();
    let mut counts: std::collections::HashMap<String, (usize, u64)> =
        std::collections::HashMap::new();
    for (item, selected) in plan.items.iter().zip(selection) {
        if !selected || item.duplicate_of.is_some() {
            continue;
        }
        let category = if plan.grouping == SmartMode::SemanticCategories {
            if SMART_CHART_ORDER.contains(&item.category.as_str()) {
                item.category.clone()
            } else {
                smart_organizer::OTHER_CATEGORY.to_string()
            }
        } else {
            item.category.clone()
        };
        let entry = counts.entry(category).or_insert((0, 0));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(item.size);
    }
    if plan.grouping == SmartMode::SemanticCategories {
        return SMART_CHART_ORDER
            .iter()
            .filter_map(|category| {
                counts
                    .remove(*category)
                    .map(|(count, bytes)| ((*category).to_string(), count, bytes))
            })
            .collect();
    }
    // Режим расширений: показываем крупнейшие группы, остальные сворачиваем
    // в «Прочее», чтобы диаграмма оставалась читаемой.
    let mut buckets: Vec<(String, usize, u64)> = counts
        .into_iter()
        .map(|(category, (count, bytes))| (category, count, bytes))
        .collect();
    buckets.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));
    if buckets.len() > 8 {
        let rest = buckets.split_off(7);
        let count = rest.iter().map(|bucket| bucket.1).sum();
        let bytes = rest.iter().map(|bucket| bucket.2).sum();
        buckets.push(("Прочее".to_string(), count, bytes));
    }
    buckets
}

/// Карточка-подсказка диаграммы, пока план ещё не построен.
fn render_smart_charts_prompt(ui: &mut Ui, text: &str) {
    Frame::new()
        .fill(Color32::from_rgb(26, 12, 16))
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
                        RichText::new("ДИАГРАММЫ // УМНАЯ РАСКЛАДКА")
                            .size(11.0)
                            .color(Color32::from_rgb(255, 104, 112))
                            .strong(),
                    );
                    ui.label(RichText::new(text).size(11.5).color(MUTED));
                });
            });
        });
}

/// Тёмно-алая диаграмма распределения файлов по категориям для «Умной
/// раскладки»: текущий план, а после успешного переноса — его последний снимок.
fn show_smart_charts(ui: &mut Ui, app: &mut VideoDupesApp, now: f64, animate: bool) {
    if app.smart_organizer.charts.factor(now, animate) <= 0.002 {
        return;
    }
    let has_plan = app.smart_organizer.plan.is_some();
    let buckets = match &app.smart_organizer.plan {
        Some(plan) => smart_chart_buckets(plan),
        None => app.smart_organizer.last_chart.clone().unwrap_or_default(),
    };
    if buckets.is_empty() {
        let text = if has_plan {
            "В плане нет отмеченных файлов — отметьте категории, чтобы увидеть распределение."
        } else {
            "Постройте план сортировки, чтобы увидеть диаграмму распределения файлов"
        };
        render_smart_charts_prompt(ui, text);
        ui.add_space(10.0);
        return;
    }
    let total_files: usize = buckets.iter().map(|bucket| bucket.1).sum();
    let total_bytes: u64 = buckets.iter().map(|bucket| bucket.2).sum();
    let caption = if has_plan {
        "ТЕКУЩИЙ ПЛАН // РАСПРЕДЕЛЕНИЕ ФАЙЛОВ ПО КАТЕГОРИЯМ"
    } else {
        "ПОСЛЕДНЯЯ СОРТИРОВКА // РАСПРЕДЕЛЕНИЕ ФАЙЛОВ ПО КАТЕГОРИЯМ"
    };
    let data: Vec<charts::BarDatum> = buckets
        .iter()
        .map(|(category, count, bytes)| charts::BarDatum {
            label: category.clone(),
            value: *bytes as f64,
            value_text: format!("{count} ф."),
            details: vec![
                format!("Категория: {category}"),
                format!("Файлов: {count}"),
                format!("Объём: {}", format_size(*bytes)),
                format!(
                    "Доля объёма: {:.1}%",
                    charts::share_percent(*bytes as f64, total_bytes as f64)
                ),
            ],
            active: false,
        })
        .collect();
    let _ = charts::panel(
        ui,
        &app.smart_organizer.charts,
        now,
        animate,
        222.0,
        |ui, grow| {
            charts::card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    charts::caption(ui, caption);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "ФАЙЛОВ: {total_files}  ·  ОБЪЁМ: {}",
                                format_size(total_bytes)
                            ))
                            .size(11.5)
                            .color(MUTED)
                            .strong(),
                        );
                    });
                });
                let _ = charts::bars(ui, "sort_smart_categories", &data, 164.0, grow);
            });
        },
    );
    ui.add_space(10.0);
}

fn show_smart_preview(
    ui: &mut Ui,
    app: &mut VideoDupesApp,
    ctx: &egui::Context,
    width: f32,
    start_undo_clicked: &mut bool,
    start_move_clicked: &mut bool,
) {
    let busy = app.smart_organizer.is_busy();
    let depth = app.smart_organizer.depth;
    let scanning = app.smart_organizer.scanning;
    let has_plan = app.smart_organizer.plan.is_some();
    let undo_available = app.smart_organizer.undo_available;
    let mut ack = app.smart_organizer.vacuum_ack;
    let hidden_retry_count = app
        .smart_organizer
        .plan
        .as_ref()
        .filter(|plan| {
            !app.smart_organizer.include_hidden_and_readonly
                && plan.items.is_empty()
                && plan.skipped_hidden_readonly > 0
        })
        .map(|plan| plan.skipped_hidden_readonly)
        .unwrap_or(0);

    let mut move_clicked = false;
    let mut undo_clicked = false;
    let mut trash_clicked = false;
    let mut retry_hidden_clicked = false;
    let mut category_toggles: Vec<(PathBuf, String, bool)> = Vec::new();
    let mut bundle_toggles: Vec<(PathBuf, u32, bool)> = Vec::new();
    let mut item_toggles: Vec<(usize, bool)> = Vec::new();
    let mut inspected_click: Option<usize> = None;
    let execution_errors = app.smart_organizer.execution_errors.clone();

    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::LEFT), |ui| {
        ui.set_width(width);
        // Нижняя панель действий — только когда есть план или отмена.
        if has_plan || undo_available {
            show_smart_action_bar(
                ui,
                app,
                width,
                busy,
                depth,
                ack,
                &mut move_clicked,
                &mut undo_clicked,
                &mut trash_clicked,
            );
            ui.add_space(8.0);
        }
        let content_h = ui.available_height().max(160.0);
        ui.allocate_ui_with_layout(
            vec2(width, content_h),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_width(width);
                ui.set_max_width(width);
                style_thin_scroll(ui);
                egui::ScrollArea::vertical()
                    .id_salt("vd_smart_center_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        restore_content_visuals(ui);
                        let width = ui.available_width().max(180.0);
                        ui.set_width(width);
                        ui.set_max_width(width);
                        ui.spacing_mut().item_spacing = vec2(0.0, 3.0);

                        show_folder_browser(ui, app, width);
                        ui.add_space(8.0);

                        if scanning {
                            show_smart_progress(ui, app, width);
                            ui.add_space(4.0);
                        }

                        if depth.restructures() {
                            Frame::new()
                                .fill(Color32::from_rgb(0xB8, 0x1D, 0x24))
                                .stroke(Stroke::new(
                                    1.5_f32,
                                    Color32::from_rgb(0xE5, 0x09, 0x14),
                                ))
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(12, 9))
                                .show(ui, |ui| {
                                    ui.set_width((width - 26.0).max(120.0));
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(if depth.is_flatten() {
                                                "⚠ ВНИМАНИЕ: Режим «ВЫРОВНЯТЬ ПАПКУ (ДОСТАТЬ НАВЕРХ)» изменит вложенную структуру: все файлы из подпапок будут перенесены прямо в корень выбранной папки без категорий, одноимённые файлы получат суффикс (1), (2), …, а опустевшие подпапки — удалены. Папки ПО, игр и проектов защищены и пропускаются. Откат доступен через кнопку Undo"
                                            } else {
                                                "⚠ ВНИМАНИЕ: Режим «СОБРАТЬ ИЗ ПОДПАПОК» изменит вложенную структуру: все файлы из подпапок будут собраны в категории в корне выбранной папки, а опустевшие подпапки — удалены. Папки ПО, игр и проектов защищены и пропускаются. Откат доступен через кнопку Undo"
                                            })
                                            .size(12.0)
                                            .color(WHITE)
                                            .strong(),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(4.0);
                                    ui.add_enabled(
                                        !busy,
                                        egui::Checkbox::new(
                                            &mut ack,
                                            RichText::new(
                                                "Я понимаю, что структура подпапок будет изменена",
                                            )
                                            .size(12.0)
                                            .color(WHITE)
                                            .strong(),
                                        ),
                                    );
                                });
                            ui.add_space(8.0);
                        }

                        if hidden_retry_count > 0
                            && show_hidden_retry_banner(ui, hidden_retry_count, busy, width)
                        {
                            retry_hidden_clicked = true;
                        }

                        if !execution_errors.is_empty() {
                            show_smart_execution_errors(ui, &execution_errors, width);
                            ui.add_space(8.0);
                        }

                        if let Some(plan) = app.smart_organizer.plan.as_mut() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("ПРЕДПРОСМОТР: ДЕРЕВО КАТЕГОРИЙ")
                                        .size(15.0)
                                        .color(WHITE)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "ПРОСМОТРЕНО: {}",
                                        app.smart_organizer.scanned
                                    ))
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            });
                            ui.add_space(6.0);
                            let (dirs, files, protected) = plan.summary();
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Будет создано папок: {dirs}; перемещено файлов: {files}; Защищено и пропущено папок ПО/игр: {protected}."
                                    ))
                                    .size(12.8)
                                    .color(WHITE)
                                    .strong(),
                                )
                                .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Пропущено: свежих файлов — {}; заблокированных — {}; дублей (BLAKE3) — {}; системных, служебных и недокачек — {}; скрытых/«только для чтения» — {}.",
                                        plan.skipped_cooldown,
                                        plan.skipped_locked,
                                        plan.skipped_duplicates,
                                        plan.skipped_junk,
                                        plan.skipped_hidden_readonly
                                    ))
                                    .size(11.5)
                                    .color(MUTED),
                                )
                                .wrap(),
                            );
                            if !plan.errors.is_empty() {
                                for error in plan.errors.iter().take(4) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("⚠ {error}"))
                                                .size(11.5)
                                                .color(Color32::from_rgb(222, 150, 130)),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                            ui.add_space(6.0);
                            if depth.restructures() && !ack {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Кнопка сортировки заблокирована до подтверждения чекбоксом под предупреждением.",
                                        )
                                        .size(11.5)
                                        .color(ACCENT_BRIGHT),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(4.0);
                            }
                            draw_hrule(ui);
                            ui.add_space(6.0);

                            if plan.items.is_empty() {
                                if hidden_retry_count == 0 {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "План пуст: подходящих файлов нет (или все отфильтрованы предохранителями).",
                                            )
                                            .size(12.0)
                                            .color(MUTED),
                                        )
                                        .wrap(),
                                    );
                                }
                            } else {
                                ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                                let keys = plan.category_keys();
                                for (root, category) in keys {
                                    let state = plan.category_selection(&root, &category);
                                    let mut checked =
                                        state != smart_organizer::CategorySelection::None;
                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .add_enabled(
                                                !busy,
                                                egui::Checkbox::new(&mut checked, ""),
                                            )
                                            .changed()
                                        {
                                            // Из частично отмеченной категории клик включает всё.
                                            let target =
                                                state != smart_organizer::CategorySelection::All;
                                            category_toggles.push((
                                                root.clone(),
                                                category.clone(),
                                                target,
                                            ));
                                        }
                                        let count = plan
                                            .items
                                            .iter()
                                            .filter(|item| {
                                                item.root == root && item.category == category
                                            })
                                            .count();
                                        let root_label = root
                                            .file_name()
                                            .map(|name| name.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| root.display().to_string());
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "{category}  ({count})  →  {root_label}\\{category}"
                                                ))
                                                .size(12.8)
                                                .color(
                                                    if state
                                                        == smart_organizer::CategorySelection::None
                                                    {
                                                        MUTED
                                                    } else {
                                                        ACCENT_BRIGHT
                                                    },
                                                )
                                                .strong(),
                                            )
                                            .wrap(),
                                        );
                                    });
                                    for (index, item) in plan.items.iter().enumerate() {
                                        if item.root != root || item.category != category {
                                            continue;
                                        }
                                        let mut selected = item.selected;
                                        ui.horizontal_wrapped(|ui| {
                                            ui.add_space(22.0);
                                            if ui
                                                .add_enabled(
                                                    !busy,
                                                    egui::Checkbox::new(&mut selected, ""),
                                                )
                                                .changed()
                                            {
                                                if let Some(bundle) = item.bundle {
                                                    bundle_toggles.push((
                                                        item.root.clone(),
                                                        bundle,
                                                        selected,
                                                    ));
                                                } else {
                                                    item_toggles.push((index, selected));
                                                }
                                            }
                                            let name = item
                                                .source
                                                .file_name()
                                                .map(|name| name.to_string_lossy().into_owned())
                                                .unwrap_or_else(|| {
                                                    item.source.display().to_string()
                                                });
                                            let name_label = ui.add(
                                                egui::Label::new(
                                                    RichText::new(if item.is_dir {
                                                        format!("📁 {name}")
                                                    } else {
                                                        name
                                                    })
                                                    .size(12.0)
                                                    .color(if item.duplicate_of.is_some() {
                                                        MUTED
                                                    } else {
                                                        TEXT
                                                    }),
                                                )
                                                .sense(Sense::click()),
                                            );
                                            if name_label.clicked() {
                                                inspected_click = Some(index);
                                            }
                                            if name_label.double_clicked() {
                                                let _ = open_in_player(&item.source);
                                            }
                                            if item.bundle.is_some() {
                                                ui.label(
                                                    RichText::new("СВЯЗКА")
                                                        .size(10.4)
                                                        .color(ACCENT_BRIGHT),
                                                );
                                            }
                                            if let Some(existing) = &item.duplicate_of {
                                                let existing_name = existing
                                                    .file_name()
                                                    .map(|name| {
                                                        name.to_string_lossy().into_owned()
                                                    })
                                                    .unwrap_or_default();
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "ДУБЛИКАТ BLAKE3 — предлагается в корзину ({existing_name})"
                                                        ))
                                                        .size(10.4)
                                                        .color(Color32::from_rgb(222, 150, 130)),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                            if let Some(parent) = item.destination.parent() {
                                                let destination = parent
                                                    .strip_prefix(&root)
                                                    .unwrap_or(parent)
                                                    .display()
                                                    .to_string();
                                                ui.label(
                                                    RichText::new(destination)
                                                        .size(10.6)
                                                        .color(MUTED),
                                                );
                                            }
                                        });
                                    }
                                    ui.add_space(5.0);
                                }
                            }
                        }
                        if !scanning && app.smart_organizer.plan.is_none() {
                            show_smart_intro(ui, app);
                        }
                    });
            },
        );
    });

    app.smart_organizer.vacuum_ack = ack;
    if let Some(index) = inspected_click {
        app.smart_organizer.inspected = Some(index);
    }
    if let Some(plan) = app.smart_organizer.plan.as_mut() {
        for (root, category, selected) in category_toggles {
            plan.set_category_selected(&root, &category, selected);
        }
        for (root, bundle, selected) in bundle_toggles {
            plan.set_bundle_selected(&root, bundle, selected);
        }
        for (index, selected) in item_toggles {
            if let Some(item) = plan.items.get_mut(index) {
                item.selected = selected;
            }
        }
    }
    if move_clicked {
        *start_move_clicked = true;
    }
    if trash_clicked {
        start_smart_duplicates_trash(app, ctx);
    }
    if undo_clicked {
        *start_undo_clicked = true;
    }
    if retry_hidden_clicked {
        // Один клик: включаем скрытые/read-only элементы и сразу строим план
        // заново для текущей выбранной папки (без сброса флага).
        app.smart_organizer.include_hidden_and_readonly = true;
        start_smart_scan_with_current_options(app, ctx);
    }
}

/// Закреплённая нижняя панель центра «Умной раскладки»: Undo, перенос по
/// плану и (при наличии) удаление дублей-источников.
#[allow(clippy::too_many_arguments)]
fn show_smart_action_bar(
    ui: &mut Ui,
    app: &VideoDupesApp,
    width: f32,
    busy: bool,
    depth: ScanDepth,
    ack: bool,
    move_clicked: &mut bool,
    undo_clicked: &mut bool,
    trash_clicked: &mut bool,
) {
    let plan = app.smart_organizer.plan.as_ref();
    let files = plan.map_or(0, SmartPlan::selected_move_count);
    let confirm = !depth.restructures() || ack;
    let undo_available = app.smart_organizer.undo_available;
    let duplicate_count = plan.map_or(0, |plan| {
        plan.items
            .iter()
            .zip(plan.effective_selection())
            .filter(|(item, selected)| *selected && !item.is_dir && item.duplicate_of.is_some())
            .count()
    });
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(120.0));
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ОЧЕРЕДЬ СОРТИРОВКИ")
                        .size(12.0)
                        .color(WHITE)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("ВЫБРАНО: {files}"))
                            .size(11.0)
                            .color(if files > 0 { ACCENT_BRIGHT } else { MUTED })
                            .strong(),
                    );
                });
            });
            ui.add_space(5.0);
            if depth.restructures() && !confirm {
                ui.label(
                    RichText::new(
                        "Перенос заблокирован до подтверждения изменения структуры подпапок.",
                    )
                    .size(10.5)
                    .color(ACCENT_BRIGHT),
                );
                ui.add_space(4.0);
            }
            ui.horizontal(|ui| {
                let buttons = if undo_available { 2.0 } else { 1.0 };
                let button_w =
                    ((ui.available_width() - 8.0 * (buttons - 1.0)) / buttons).max(120.0);
                if undo_available
                    && cut_button_sized(
                        ui,
                        "↩ ОТМЕНИТЬ ПОСЛЕДНЮЮ СОРТИРОВКУ (UNDO)",
                        Some(button_w),
                        Color32::from_rgb(56, 22, 26),
                        WHITE,
                        false,
                        !busy,
                    )
                    .clicked()
                {
                    *undo_clicked = true;
                }
                if cut_button_sized(
                    ui,
                    &format!("▶ ВЫПОЛНИТЬ СОРТИРОВКУ ПО ПЛАНУ ({files})"),
                    Some(button_w),
                    ACCENT_BRIGHT,
                    WHITE,
                    true,
                    !busy && files > 0 && confirm,
                )
                .clicked()
                {
                    *move_clicked = true;
                }
            });
            if duplicate_count > 0 {
                ui.add_space(5.0);
                if cut_button_sized(
                    ui,
                    &format!("🗑 УДАЛИТЬ ДУБЛИ-ИСТОЧНИКИ В КОРЗИНУ ({duplicate_count})"),
                    Some((width - 24.0).max(120.0)),
                    Color32::from_rgb(30, 24, 28),
                    WHITE,
                    false,
                    !busy,
                )
                .clicked()
                {
                    *trash_clicked = true;
                }
            }
        });
}

/// Прескановая подсказка: три шага, категории и сворачиваемая системная карточка.
fn show_smart_intro(ui: &mut Ui, app: &mut VideoDupesApp) {
    ui.add_space(8.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("ПЛАН СОРТИРОВКИ ЕЩЁ НЕ ПОСТРОЕН")
                .size(17.0)
                .color(WHITE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Выберите папку в браузере выше и нажмите «ПОСТРОИТЬ ПЛАН СОРТИРОВКИ» слева — до этого на диске ничего не изменится.",
                )
                .size(12.0)
                .color(MUTED),
            )
            .wrap(),
        );
    });
    ui.add_space(12.0);
    order_steps_card(
        ui,
        "ПОРЯДОК ДЕЙСТВИЙ // 3 ШАГА",
        &[
            ("ВЫБЕРИТЕ ПАПКУ ДЛЯ СОРТИРОВКИ", ""),
            ("ПОСТРОЙТЕ ПЛАН СОРТИРОВКИ", ""),
            ("ПРОВЕРЬТЕ И ВЫПОЛНИТЕ", ""),
        ],
    );
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
        ui.label(
            RichText::new("КАТЕГОРИИ СОРТИРОВКИ")
                .size(10.5)
                .color(MUTED)
                .strong(),
        );
        help_badge(
            ui,
            "Смысловые категории: Изображения, Документы, Видео, Аудио, Архивы, Программы, Прочее. Точный набор зависит от найденных расширений и выбранного режима. Снимите лишние галочки в предпросмотре перед запуском.",
        );
    });
    ui.add_space(3.0);
    ui.horizontal_wrapped(|ui| {
        for name in smart_organizer::SEMANTIC_CATEGORIES {
            Frame::new()
                .fill(Color32::from_rgb(20, 18, 22))
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(RichText::new(name).size(10.5).color(TEXT).strong());
                });
        }
    });
    ui.add_space(8.0);
    smart_system_card(ui, app);
}

/// Компактная сворачиваемая карточка системы, автозапуска и расписания.
fn smart_system_card(ui: &mut Ui, app: &mut VideoDupesApp) {
    let busy = app.smart_organizer.is_busy();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::CollapsingHeader::new(
                RichText::new("▸ АВТОЗАПУСК И РАСПИСАНИЕ")
                    .size(12.5)
                    .color(WHITE)
                    .strong(),
            )
            .id_salt("vd_smart_system_schedule")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let mut auto_sort = app.smart_organizer.auto_sort_enabled;
                if ui
                    .add_enabled(
                        !busy,
                        egui::Checkbox::new(
                            &mut auto_sort,
                            RichText::new("Ежедневная тихая автосортировка в трее")
                                .size(12.0)
                                .color(TEXT),
                        ),
                    )
                    .on_hover_text(
                        "В автоматическом режиме сбор из подпапок запрещён: только точечная сортировка или локальная рекурсия. Пропущенный после сна ПК запуск выполняется при первом пробуждении; результат — тихое Toast-уведомление, откат — через Undo.",
                    )
                    .changed()
                {
                    app.smart_organizer.auto_sort_enabled = auto_sort;
                    // Автосортировка не умеет безопасно собирать вложенные
                    // папки в корень: при включении переключаем на локальную
                    // рекурсию, чтобы профиль не оказался заведомо нерабочим.
                    if auto_sort && app.smart_organizer.depth.restructures() {
                        app.smart_organizer.depth = ScanDepth::LocalRecursive;
                        app.smart_organizer.reset_results_after_layout_change();
                    }
                    app.config_dirty = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
                    ui.label(
                        RichText::new("АВТОЗАПУСК")
                            .size(11.0)
                            .color(MUTED)
                            .strong(),
                    );
                    help_badge(
                        ui,
                        "Ярлык .lnk создаётся через IShellLinkW в пользовательской папке Startup с аргументом --minimized; реестр не используется.",
                    );
                });
                let mut autostart = app.smart_organizer.autostart_enabled;
                if ui
                    .add_enabled(
                        !busy,
                        egui::Checkbox::new(
                            &mut autostart,
                            RichText::new(
                                "Запускать с системой (ярлык в Startup, --minimized)",
                            )
                            .size(12.0)
                            .color(TEXT),
                        ),
                    )
                    .on_hover_text(
                        "Ярлык .lnk создаётся через IShellLinkW в пользовательской папке Startup с аргументом --minimized; реестр не используется.",
                    )
                    .changed()
                {
                    match smart_organizer::set_autostart(autostart) {
                        Ok(()) => {
                            app.smart_organizer.autostart_enabled = autostart;
                            app.smart_organizer.status = Some((
                                if autostart {
                                    "Автозапуск включён: ярлык .lnk создан в папке Startup."
                                        .to_string()
                                } else {
                                    "Автозапуск выключен: ярлык .lnk удалён из Startup."
                                        .to_string()
                                },
                                false,
                            ));
                        }
                        Err(error) => {
                            app.smart_organizer.status = Some((error, true));
                        }
                    }
                }
            });
        });
}

/// Правая панель «ИНСПЕКТОР» для «Умной раскладки».
fn show_smart_inspector(ui: &mut Ui, app: &mut VideoDupesApp, width: f32) {
    let selected = app.smart_organizer.inspected.filter(|index| {
        app.smart_organizer
            .plan
            .as_ref()
            .is_some_and(|plan| plan.items.get(*index).is_some())
    });
    let has_selection = selected.is_some();
    let (total, free) = selected_volume_space(&app.smart_organizer.sources);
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
    let plan = app.smart_organizer.plan.as_ref();
    let item_count = plan.map_or(0, |plan| plan.items.len());
    let selected_count = plan.map_or(0, SmartPlan::selected_move_count);
    let protected_count = plan.map_or(0, |plan| plan.skipped_protected);
    let scan_state = if app.smart_organizer.scanning {
        if app.smart_organizer.is_scan_cancelling() {
            "ОСТАНОВКА"
        } else {
            "ИДЁТ ПОСТРОЕНИЕ"
        }
    } else if app.smart_organizer.moving || app.smart_organizer.trash_busy {
        "ОПЕРАЦИЯ С ФАЙЛАМИ"
    } else if plan.is_some() {
        "ПЛАН ГОТОВ"
    } else {
        "ОЖИДАНИЕ"
    };
    let telemetry = vec![
        ("ОБЪЁМ ВЫБРАННОЙ ПАПКИ", total_text, false),
        ("СВОБОДНО В НЕЙ", free_text, true),
        (
            "ИСТОЧНИКОВ",
            app.smart_organizer.sources.len().to_string(),
            false,
        ),
        ("РЕЖИМ", app.smart_organizer.mode.label().to_string(), false),
        (
            "ГЛУБИНА",
            app.smart_organizer.depth.label().to_string(),
            false,
        ),
        (
            "ПОРОГ ФАЙЛОВ ≥",
            app.smart_organizer.min_files_threshold.to_string(),
            false,
        ),
        ("В ПЛАНЕ ЭЛЕМЕНТОВ", item_count.to_string(), false),
        ("ВЫБРАНО К ПЕРЕНОСУ", selected_count.to_string(), true),
        ("ЗАЩИЩЕНО ПАПОК ПО/ИГР", protected_count.to_string(), false),
        ("СОСТОЯНИЕ", scan_state.to_string(), true),
    ];
    let spec = SharedInspectorSpec {
        badge: if has_selection {
            "● СТРОКА ВЫБРАНА"
        } else {
            "○ ФАЙЛ НЕ ВЫБРАН"
        },
        selected: has_selection,
        monitor_mode: "УМНАЯ РАСКЛАДКА",
        cache_present: plan.is_some(),
        is_scanning: app.smart_organizer.scanning,
        scroll_id: "vd_smart_inspector_scroll",
        telemetry: &telemetry,
        help_title: "Как строится план сортировки",
        help_body: "Сортировщик смотрит на расширения и раскладывает файлы в категории прямо в выбранной папке: Изображения, Документы, Видео, Аудио, Архивы, Программы, Прочее. Дополнительно можно включить раскладку «Изображений» и «Видео» по дате файла: Категория\\ГГГГ\\ГГГГ-ММ. Режим «Выровнять папку» достаёт все файлы из вложенных подпапок прямо в корень с суффиксами (1), (2), … Свежие, скрытые, системные и недокачанные файлы пропускаются, а папки проектов и программ защищены. Перенос выполняется только для отмеченных строк и без перезаписи; последнюю сортировку можно отменить.",
    };
    shared_inspector_panel(ui, width, &spec, |ui| {
        if let Some(index) = selected {
            show_smart_inspector_details(ui, app, index);
        }
    });
}

fn show_smart_inspector_details(ui: &mut Ui, app: &mut VideoDupesApp, index: usize) {
    let Some(item) = app
        .smart_organizer
        .plan
        .as_ref()
        .and_then(|plan| plan.items.get(index))
    else {
        return;
    };
    let title = item
        .source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| item.source.display().to_string());
    let mut rows = vec![
        ("ОТКУДА".to_string(), item.source.display().to_string()),
        ("КУДА".to_string(), item.destination.display().to_string()),
        ("КАТЕГОРИЯ".to_string(), item.category.clone()),
        ("РАЗМЕР".to_string(), format_size(item.size)),
        ("КОРЕНЬ".to_string(), item.root.display().to_string()),
    ];
    if let Some(bundle) = item.bundle {
        rows.push((
            "СВЯЗКА".to_string(),
            format!("Группа №{bundle} — переносится вместе"),
        ));
    }
    if let Some(existing) = &item.duplicate_of {
        rows.push((
            "ДУБЛИКАТ BLAKE3".to_string(),
            format!(
                "Идентичная копия уже есть в цели: {}. Предлагается отправить источник в корзину.",
                existing.display()
            ),
        ));
    }
    let details = InspectorDetails {
        title,
        subtitle: format!("{}  •  {}", item.category, format_size(item.size)),
        rows,
    };
    draw_inspector_details(ui, &details);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> VideoDupesApp {
        super::super::demo_app()
    }

    #[test]
    fn smart_dry_run_background_full_cycle_finishes_with_plan() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("organizer_test_tmp")
            .join(format!(
                "vd_smart_bg_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("in");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("photo.jpg"), b"jpeg-bytes").unwrap();
        std::fs::write(source.join("note.txt"), b"text-bytes").unwrap();

        app.smart_organizer.sources = vec![source];
        app.smart_organizer.mode = SmartMode::SemanticCategories;
        app.smart_organizer.depth = ScanDepth::TopLevel;
        app.smart_organizer.min_files_threshold = 1;
        app.smart_organizer.cooldown_minutes = 0;
        start_smart_scan(&mut app, &ctx);
        assert!(app.smart_organizer.scanning);
        assert!(app.smart_organizer.scan_rx.is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.smart_organizer.scanning && std::time::Instant::now() < deadline {
            app.receive_messages(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !app.smart_organizer.scanning,
            "фоновый Dry-Run не завершился за 10 секунд"
        );
        let plan = app
            .smart_organizer
            .plan
            .as_ref()
            .expect("завершённый Dry-Run должен сохранить план");
        assert_eq!(plan.items.len(), 2, "{:?}", plan.items);
        assert_eq!(plan.scanned, 2);
        assert!(app.smart_organizer.scan_rx.is_none());
        assert!(app.smart_organizer.scan_progress.is_none());
        let (_, is_error) = app.smart_organizer.status.clone().expect("статус построен");
        assert!(!is_error, "успешный Dry-Run не должен показывать ошибку");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_dry_run_disconnected_channel_resets_spinner() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        let (tx, rx) = std::sync::mpsc::channel::<SmartScanResult>();
        drop(tx);
        app.smart_organizer.scan_id = 7;
        app.smart_organizer.scanning = true;
        app.smart_organizer.scan_rx = Some(rx);
        app.smart_organizer.scan_progress = Some(Arc::new(AtomicU64::new(42)));
        app.smart_organizer.scan_cancel = Some(Arc::new(AtomicBool::new(false)));
        app.smart_organizer.status = Some(("Построение Dry-Run плана…".to_string(), false));

        app.receive_messages(&ctx);

        assert!(!app.smart_organizer.scanning, "ожидание должно сброситься");
        assert!(app.smart_organizer.scan_rx.is_none());
        assert!(app.smart_organizer.scan_progress.is_none());
        assert!(app.smart_organizer.scan_cancel.is_none());
        assert!(app.smart_organizer.plan.is_none());
        let (text, is_error) = app.smart_organizer.status.clone().unwrap();
        assert!(is_error);
        assert!(text.contains("неожиданно завершилась"), "{text}");
        assert!(
            app.status
                .as_ref()
                .is_some_and(|status| status.error && status.text.contains("прервано")),
            "глобальный статус должен объяснить причину"
        );
        // Следующий кадр не должен повторно запускать спиннер или менять текст.
        app.receive_messages(&ctx);
        assert!(!app.smart_organizer.scanning);
        assert_eq!(app.smart_organizer.status.as_ref().unwrap().0, text);
    }
}
