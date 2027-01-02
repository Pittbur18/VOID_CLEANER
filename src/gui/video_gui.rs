use super::*;

const DEEP_SCAN_MODE_TOOLTIP: &str =
    "Полный анализ содержимого и визуальных отпечатков (максимальная точность)";
const FAST_SCAN_MODE_TOOLTIP: &str = "Экспресс-поиск по размеру и краевым блокам (64+64 КБ) — в 10–30 раз быстрее и почти не нагружает диск";

/// Компактный переключатель «Глубокий / Быстрый» для левой панели
/// «КОНФИГУРАЦИЯ» всех подвкладок поиска дубликатов. Возвращает `true`,
/// если режим был изменён (вызывающий сразу сохраняет конфигурацию).
pub(super) fn fast_scan_mode_selector(ui: &mut Ui, fast_scan_mode: &mut bool) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ui.label(RichText::new("Режим поиска:").size(10.0).color(MUTED));
        ui.add_space(3.0);
        let width = ui.available_width().max(120.0);
        let (bar_rect, _) = ui.allocate_exact_size(vec2(width, 28.0), Sense::hover());
        let bar_radius = CornerRadius::same(4);
        let dark_border = Color32::from_rgb(38, 41, 54);
        let normal_fill = Color32::from_rgb(15, 17, 23);
        let active_fill = Color32::from_rgb(54, 10, 16);
        let active_stroke = Color32::from_rgb(185, 24, 38);
        let inactive_text = Color32::from_rgb(118, 122, 138);
        let mid_x = bar_rect.center().x;
        let deep_rect = Rect::from_min_max(bar_rect.min, pos2(mid_x, bar_rect.bottom()));
        let fast_rect = Rect::from_min_max(pos2(mid_x, bar_rect.top()), bar_rect.max);
        let painter = ui.painter().clone();
        painter.rect_filled(bar_rect, bar_radius, normal_fill);
        painter.rect_stroke(
            bar_rect,
            bar_radius,
            Stroke::new(1.0_f32, dark_border),
            egui::StrokeKind::Inside,
        );
        painter.line_segment(
            [
                pos2(mid_x, bar_rect.top() + 1.0),
                pos2(mid_x, bar_rect.bottom() - 1.0),
            ],
            Stroke::new(1.0_f32, dark_border),
        );
        let deep_radius = CornerRadius {
            nw: 4,
            sw: 4,
            ne: 0,
            se: 0,
        };
        let fast_radius = CornerRadius {
            nw: 0,
            sw: 0,
            ne: 4,
            se: 4,
        };
        if *fast_scan_mode {
            painter.rect_filled(fast_rect, fast_radius, active_fill);
            painter.rect_stroke(
                fast_rect,
                fast_radius,
                Stroke::new(1.0_f32, active_stroke),
                egui::StrokeKind::Inside,
            );
        } else {
            painter.rect_filled(deep_rect, deep_radius, active_fill);
            painter.rect_stroke(
                deep_rect,
                deep_radius,
                Stroke::new(1.0_f32, active_stroke),
                egui::StrokeKind::Inside,
            );
        }
        let text_font = FontId::proportional(11.0);
        painter.text(
            deep_rect.center(),
            Align2::CENTER_CENTER,
            "ГЛУБОКИЙ",
            text_font.clone(),
            if *fast_scan_mode {
                inactive_text
            } else {
                WHITE
            },
        );
        painter.text(
            fast_rect.center(),
            Align2::CENTER_CENTER,
            "БЫСТРЫЙ",
            text_font,
            if *fast_scan_mode {
                WHITE
            } else {
                inactive_text
            },
        );
        let deep_response = ui
            .interact(deep_rect, ui.id().with("vd_scan_mode_deep"), Sense::click())
            .on_hover_text(DEEP_SCAN_MODE_TOOLTIP);
        let fast_response = ui
            .interact(fast_rect, ui.id().with("vd_scan_mode_fast"), Sense::click())
            .on_hover_text(FAST_SCAN_MODE_TOOLTIP);
        if deep_response.clicked() && *fast_scan_mode {
            *fast_scan_mode = false;
            changed = true;
        }
        if fast_response.clicked() && !*fast_scan_mode {
            *fast_scan_mode = true;
            changed = true;
        }
    });
    changed
}

impl VideoDupesApp {
    pub(super) fn cancel_scan(&mut self) {
        if let Some(progress) = &self.scan_progress {
            progress.cancel();
            self.set_status("Отмена сканирования…", false);
        }
    }

    pub(super) fn start_scan(&mut self, ctx: &egui::Context) {
        if self.scanning || self.deleting || self.hardlinking {
            return;
        }
        // Ручная папка важнее дисков: снимаем диски, чтобы normalize_folders
        // не «поглотил» выбранную папку родительским диском.
        if self
            .config
            .folders
            .iter()
            .any(|folder| !config::is_drive_root(folder))
        {
            self.config
                .folders
                .retain(|folder| !config::is_drive_root(folder));
        }
        normalize_config(&mut self.config);
        if self.config.folders.is_empty() {
            self.set_status(
                "Выберите хотя бы один диск или папку в блоке „Источники“ слева",
                true,
            );
            self.play_sound(SoundEvent::Warning);
            return;
        }
        if self.extensions_error.is_some() {
            self.set_status("Исправьте список расширений перед сканированием.", true);
            self.play_sound(SoundEvent::Warning);
            return;
        }
        self.sync_tab_configs();
        self.save_config_silently();
        self.next_scan_id += 1;
        self.active_scan_id = self.next_scan_id;
        let scan_id = self.active_scan_id;
        self.scanning = true;
        self.scan_intro_started =
            (self.config.animations == AnimationMode::Full).then(|| ctx.input(|input| input.time));
        if self.scan_intro_started.is_some() {
            self.scan_cut_seed = fx::next_cut_seed();
        }
        self.review_open = false;
        self.review_finish = None;
        self.pending_delete_report = None;
        self.freed_animation = None;
        self.selected_file = None;
        self.groups_shown = 40;
        self.video_chart_group = None;
        self.video_chart_extension = None;
        self.video_chart_scroll_to = None;
        self.status = None;
        self.last_delete_messages.clear();
        self.result_search.clear();
        self.reference_folder = None;
        self.previews.clear();
        self.thumbs.clear();
        self.preview_queue.clear();
        let progress = Arc::new(Progress::new(false));
        self.scan_progress = Some(progress.clone());
        ctx.request_repaint();

        // В фоновый обход попадают именно источники текущей вкладки ВИДЕО:
        // выбранные плитки дисков и добавленные папки из блока «Источники».
        let roots = effective_scan_roots(&self.config.folders);
        let exclusions = self.config.exclusions.clone();
        let extensions = self.config.extensions.clone();
        let min_bytes = min_size_bytes(self.config.min_size_mb);
        let include_hidden = self.config.include_hidden;
        let fast_scan_mode = self.config.fast_scan_mode;
        let mode = self.config.mode;
        let threshold = self.config.similarity_threshold;
        let tolerance = self.config.duration_tolerance;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = run_scan_worker(
                scan_id,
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
            let _ = tx.send(UiMessage::ScanFinished {
                id: scan_id,
                outcome,
                cancelled,
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn apply_preset(&mut self, preset: Preset) {
        let Some(model) = &mut self.result else {
            return;
        };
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

    /// Пресет «Оставить эталонную папку»: файлы внутри неё остаются, все
    /// копии за её пределами отмечаются. Если в группе нет файла из эталонной
    /// папки, сохраняется один лучший представитель, чтобы группа не исчезла.
    pub(super) fn apply_reference_folder(&mut self, folder: PathBuf) {
        let Some(model) = &mut self.result else {
            return;
        };
        let mut marked = 0usize;
        let mut kept_in_reference = 0usize;
        let mut groups_with_reference = 0usize;
        let mut fallback_groups = 0usize;
        for group in &mut model.groups {
            group.selected.clear();
            let mut has_reference = false;
            for (index, file) in group.files.iter().enumerate() {
                if path_inside_folder(&file.info.path, &folder) {
                    has_reference = true;
                    kept_in_reference += 1;
                } else {
                    group.selected.insert(index);
                }
            }
            if has_reference {
                groups_with_reference += 1;
            } else {
                fallback_groups += 1;
                let keeper = if group.kind == GroupKind::Similar {
                    group.best_quality.unwrap_or(group.oldest)
                } else {
                    group.oldest
                };
                group.selected.remove(&keeper);
            }
            marked += group.selected.len();
        }
        self.reference_folder = Some(folder.clone());
        self.set_status(
            format!(
                "Эталонная папка: {}. В ней осталось файлов: {kept_in_reference}; отмечено к удалению: {marked}. Групп с эталоном: {groups_with_reference}; вне папки сохранено по одному файлу: {fallback_groups}.",
                folder.display()
            ),
            false,
        );
    }

    pub(super) fn selected_paths(&self, thumbnail_required: bool) -> Vec<PathBuf> {
        let Some(model) = &self.result else {
            return Vec::new();
        };
        let _ = thumbnail_required;
        model
            .groups
            .iter()
            .flat_map(|group| {
                group.selected.iter().filter_map(move |index| {
                    group.files.get(*index).map(|file| file.info.path.clone())
                })
            })
            .collect()
    }

    pub(super) fn start_delete(&mut self, ctx: &egui::Context) {
        if self.hardlinking {
            return;
        }
        let Some(model) = self.result.as_ref() else {
            return;
        };
        let total = model.selected_count();
        if total == 0 {
            self.review_open = false;
            self.set_status("Не отмечено ни одного файла для удаления.", true);
            self.play_sound(SoundEvent::Warning);
            return;
        }
        let groups = model.groups.clone();
        let total_bytes = model.selected_bytes();
        let choice = self.removal_choice;
        let progress = Arc::new(Progress::new(false));
        progress.begin_stage(Stage::Removal, Some(total as u64), Some(total_bytes));
        self.delete_progress = Some(progress.clone());
        self.deleting = true;
        self.freed_animation = None;
        self.status = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let report = run_delete_worker(groups, choice.as_mode(), &progress);
            let _ = tx.send(UiMessage::DeleteFinished(report));
            ctx.request_repaint();
        });
    }

    pub(super) fn finish_delete(&mut self, report: DeleteReport, now: f64) {
        self.deleting = false;
        self.delete_progress = None;
        self.review_open = false;
        self.review_finish = None;
        self.pending_delete_report = None;
        self.selected_file = None;
        if let Some(model) = &mut self.result {
            let mut next_groups = Vec::new();
            for group in model.groups.drain(..) {
                let kind = group.kind;
                let max_distance = group.max_distance;
                let files: Vec<GuiFile> = group
                    .files
                    .into_iter()
                    .filter(|file| !report.removed.contains(&file.info.path))
                    .collect();
                if files.len() >= 2 {
                    next_groups.push(GuiGroup::from_files(kind, files, max_distance));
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
        if reclaimed > 0 && self.config.animations == AnimationMode::Full {
            self.freed_animation = Some(FreedAnimation {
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
        self.last_delete_messages = report.messages;
        self.set_status(text, error);
        let sound = if error || stats.deleted_files == 0 {
            SoundEvent::Warning
        } else {
            SoundEvent::ActionSuccess
        };
        self.play_sound(sound);
    }

    pub(super) fn scan_intro_active(&self, now: f64) -> bool {
        if self.config.animations != AnimationMode::Full {
            return false;
        }
        self.scan_intro_started
            .is_some_and(|started| (now - started) < f64::from(SCAN_CUT_SECONDS))
    }

    pub(super) fn paint_scan_transition(&self, ctx: &egui::Context, now: f64) {
        if self.config.animations != AnimationMode::Full {
            return;
        }
        let Some(started) = self.scan_intro_started else {
            return;
        };
        let elapsed = (now - started) as f32;
        if elapsed < 0.0 || elapsed >= SCAN_CUT_SECONDS {
            return;
        }
        let Some(rect) = self.center_rect else {
            return;
        };
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_scan_cut"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        fx::paint_scan_cut(&painter, rect, elapsed, self.scan_cut_seed);
    }

    pub(super) fn show_settings(&mut self, ctx: &egui::Context) {
        let mut scan_clicked = false;
        let mut cancel_clicked = false;
        let scanning = self.scanning;
        let deleting = self.deleting;
        let cancelled = self
            .scan_progress
            .as_ref()
            .is_some_and(|progress| progress.is_cancelled());
        // При пустом списке источников кнопка остаётся доступной, чтобы
        // start_scan показал понятное предупреждение вместо молчания.
        let can_scan = !scanning && !deleting && self.extensions_error.is_none();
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
        egui::SidePanel::left("vd_settings")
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
                    "ВИДЕО  //  ИСТОЧНИКИ · ФИЛЬТРЫ · АЛГОРИТМ",
                    "settings_scroll",
                    |ui| {
                        if fast_scan_mode_selector(ui, &mut self.config.fast_scan_mode) {
                            self.config_dirty = true;
                            self.save_config_silently();
                        }
                        config_card_icon(ui, Some(CardIcon::Sources), "ИСТОЧНИКИ", |ui| {
                            let drives = self.drives.clone();
                            if source_picker_block(
                                ui,
                                "vd_drive_chips",
                                &drives,
                                &mut self.config.folders,
                                "Выберите папку-источник",
                                true,
                                &mut self.last_clicked_drive,
                            ) {
                                self.config_dirty = true;
                            }
                        });

                        let exclusions_count = self.config.exclusions.len();
                        config_accordion_icon(
                            ui,
                            Some(CardIcon::Exclusions),
                            &format!("ИСКЛЮЧЕНИЯ ({exclusions_count})"),
                            "vd_video_exclusions",
                            true,
                            |ui| {
                                let exclusions = self.config.exclusions.clone();
                                let mut remove_exclusion: Option<usize> = None;
                                if exclusions.is_empty() {
                                    ui.label(
                                        RichText::new("Каталоги не исключены")
                                            .size(12.0)
                                            .color(MUTED),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("exclusions_scroll")
                                        .max_height(100.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                                            for (index, exclusion) in exclusions.iter().enumerate()
                                            {
                                                if path_row(
                                                    ui,
                                                    ("vd_exclusion", index),
                                                    exclusion,
                                                    "Убрать из исключений",
                                                ) {
                                                    remove_exclusion = Some(index);
                                                }
                                            }
                                        });
                                }
                                if let Some(index) = remove_exclusion {
                                    if index < self.config.exclusions.len() {
                                        self.config.exclusions.remove(index);
                                        self.config_dirty = true;
                                    }
                                }
                                if soft_add_button(ui, "ИСКЛЮЧИТЬ ПАПКУ", true).clicked()
                                {
                                    if let Some(folder) = pick_folder_for_drive(
                                        "Выберите папку-исключение",
                                        self.config.folders.as_slice(),
                                        self.last_clicked_drive.as_deref(),
                                        self.config.exclusions.as_slice(),
                                    ) {
                                        if !self
                                            .config
                                            .exclusions
                                            .iter()
                                            .any(|item| same_path(item, &folder))
                                        {
                                            self.config.exclusions.push(folder);
                                            self.config_dirty = true;
                                        }
                                    }
                                }
                            },
                        );

                        config_card_icon(
                            ui,
                            Some(CardIcon::Filters),
                            "РЕЖИМ И ФИЛЬТРЫ",
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                let previous_mode = self.config.mode;
                                mode_choice(
                                    ui,
                                    &mut self.config.mode,
                                    SearchMode::Exact,
                                    "ТОЧНЫЕ ДУБЛИКАТЫ",
                                    "BLAKE3 · размер → начало + конец → полный хеш",
                                );
                                mode_choice(
                                    ui,
                                    &mut self.config.mode,
                                    SearchMode::Similar,
                                    "ПОХОЖИЕ ВИДЕО",
                                    "dHash 64 бита · 4 кадра · Media Foundation",
                                );
                                if self.config.mode != previous_mode {
                                    self.config_dirty = true;
                                }
                                if self.config.mode == SearchMode::Similar {
                                    let mut threshold = self.config.similarity_threshold as f32;
                                    if tactical_slider(
                                        ui,
                                        "ПОРОГ ХЭММИНГА, БИТ",
                                        &mut threshold,
                                        1.0..=32.0,
                                        1.0,
                                        true,
                                        "бит",
                                        "Среднее расстояние dHash по четырём кадрам",
                                    ) {
                                        self.config.similarity_threshold =
                                            threshold.round().clamp(1.0, 32.0) as u32;
                                        self.config_dirty = true;
                                    }
                                    let mut tolerance = self.config.duration_tolerance as f32;
                                    if tactical_slider(
                                        ui,
                                        "ДОПУСК ДЛИТЕЛЬНОСТИ, СЕК",
                                        &mut tolerance,
                                        0.2..=5.0,
                                        0.1,
                                        false,
                                        "сек",
                                        "Встроенный движок Windows; внешние утилиты не требуются",
                                    ) {
                                        self.config.duration_tolerance =
                                            (tolerance as f64 * 10.0).round() / 10.0;
                                        self.config_dirty = true;
                                    }
                                }

                                ui.add_space(1.0);
                                let mut fields_changed = false;
                                filter_field_label(ui, "МИН. РАЗМЕР", |ui| {
                                    if ui
                                        .add_sized(
                                            [148.0, 24.0],
                                            egui::DragValue::new(&mut self.config.min_size_mb)
                                                .speed(0.25)
                                                .range(0.0..=1_000_000.0)
                                                .suffix(" МБ"),
                                        )
                                        .changed()
                                    {
                                        fields_changed = true;
                                    }
                                });
                                if min_size_chips(
                                    ui,
                                    &mut self.config.min_size_mb,
                                    &VIDEO_MIN_PRESETS,
                                ) {
                                    fields_changed = true;
                                }
                                filter_field_label(ui, "РАСШИРЕНИЯ", |ui| {
                                    let response = ui.add_sized(
                                        [148.0, 24.0],
                                        egui::TextEdit::singleline(&mut self.extensions_input)
                                            .hint_text("mp4, mkv, avi"),
                                    );
                                    if response.changed() {
                                        match parse_extensions_input(&self.extensions_input) {
                                            Ok(extensions) => {
                                                self.config.extensions = extensions;
                                                self.extensions_error = None;
                                                fields_changed = true;
                                            }
                                            Err(error) => self.extensions_error = Some(error),
                                        }
                                    }
                                });
                                if let Some(text) = extension_chips(
                                    ui,
                                    &self.config.extensions,
                                    &VIDEO_FORMAT_PRESETS,
                                ) {
                                    self.extensions_input = text.to_string();
                                    self.config.extensions = text
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|item| !item.is_empty())
                                        .map(str::to_string)
                                        .collect();
                                    self.extensions_error = None;
                                    fields_changed = true;
                                }
                                if fields_changed {
                                    self.config_dirty = true;
                                }
                                ui.label(
                                    RichText::new(
                                        "Через запятую; пусто — все поддерживаемые форматы",
                                    )
                                    .size(11.5)
                                    .color(Color32::from_rgb(112, 112, 128)),
                                );
                                if let Some(error) = &self.extensions_error {
                                    ui.label(RichText::new(error).size(12.0).color(ACCENT_BRIGHT));
                                }
                                ui.add_space(2.0);
                                if tactical_checkbox(
                                    ui,
                                    &mut self.config.notifications_enabled,
                                    "Уведомление Windows (Toast)",
                                )
                                .changed()
                                {
                                    self.config_dirty = true;
                                }
                                if tactical_checkbox(
                                    ui,
                                    &mut self.config.sound_enabled,
                                    "Звуковой сигнал по завершении",
                                )
                                .changed()
                                {
                                    self.config_dirty = true;
                                }
                                if tactical_checkbox(
                                    ui,
                                    &mut self.config.include_hidden,
                                    "Искать скрытые и READ-ONLY файлы",
                                )
                                .on_hover_text(
                                    "Включать файлы и папки с атрибутами „Скрытый“ и „Только для чтения“ (кроме корзины и системных каталогов Windows)",
                                )
                                .changed()
                                {
                                    self.config_dirty = true;
                                }
                            },
                        );

                        if let Some(error) = &self.config_error {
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
            self.request_scan(ctx, |app, ctx| app.start_scan(ctx));
        }
        if cancel_clicked {
            self.cancel_scan();
        }
    }

    fn start_hardlink_conversion(&mut self, ctx: &egui::Context) {
        if self.scanning || self.deleting || self.hardlinking {
            return;
        }
        let Some(model) = self.result.as_ref() else {
            self.set_status("Нет результатов для замены на жёсткие ссылки.", true);
            return;
        };
        if model.mode != SearchMode::Exact {
            self.set_status(
                "Жёсткие ссылки доступны только для точных дубликатов (одинаковый BLAKE3).",
                true,
            );
            return;
        }
        let mut jobs: Vec<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)> = Vec::new();
        for group in &model.groups {
            if group.kind != GroupKind::Exact || group.files.is_empty() {
                continue;
            }
            let selected: Vec<usize> = group
                .selected
                .iter()
                .copied()
                .filter(|index| *index < group.files.len())
                .collect();
            if selected.is_empty() || selected.len() >= group.files.len() {
                continue;
            }
            let keeper_index = if !group.selected.contains(&group.oldest) {
                group.oldest
            } else {
                match (0..group.files.len()).find(|index| !group.selected.contains(index)) {
                    Some(index) => index,
                    None => continue,
                }
            };
            let mut duplicates: Vec<PathBuf> = selected
                .iter()
                .filter(|index| **index != keeper_index)
                .filter_map(|index| group.files.get(*index))
                .map(|file| file.info.path.clone())
                .collect();
            duplicates.sort();
            duplicates.dedup();
            if duplicates.is_empty() {
                continue;
            }
            let mut all_paths = duplicates.clone();
            all_paths.push(group.files[keeper_index].info.path.clone());
            jobs.push((
                group.files[keeper_index].info.path.clone(),
                duplicates,
                all_paths,
            ));
        }
        if jobs.is_empty() {
            self.set_status(
                "Отметьте дубликаты в точных группах: неотмеченный файл останется оригиналом.",
                true,
            );
            return;
        }
        let total_files: usize = jobs.iter().map(|(_, duplicates, _)| duplicates.len()).sum();
        let progress = Arc::new(Progress::new(false));
        progress.begin_stage(Stage::Removal, Some(total_files as u64), None);
        self.delete_progress = Some(progress.clone());
        self.hardlinking = true;
        self.status = None;
        self.last_delete_messages.clear();
        self.review_open = false;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            crate::scan::clear_hard_link_cache();
            let mut converted = 0;
            let mut already_linked = 0;
            let mut failed = 0;
            let mut freed_bytes = 0_u64;
            let mut errors = Vec::new();
            for (keeper, duplicates, all_paths) in jobs {
                for _ in &duplicates {
                    progress.add_file();
                }
                let report =
                    crate::removal::replace_duplicates_with_hardlinks(&keeper, &duplicates);
                converted += report.converted;
                already_linked += report.already_linked;
                failed += report.failed;
                freed_bytes = freed_bytes.saturating_add(report.freed_bytes);
                errors.extend(
                    report
                        .errors
                        .into_iter()
                        .map(|error| format!("{}: {error}", file_name(&keeper))),
                );
                for path in &all_paths {
                    let _ = crate::scan::cached_hard_link_info(path);
                }
            }
            let _ = tx.send(UiMessage::HardlinkFinished(Box::new(HardlinkUiReport {
                converted,
                already_linked,
                failed,
                freed_bytes,
                errors,
            })));
            ctx.request_repaint();
        });
    }

    fn show_hardlink_dialog(&mut self, ctx: &egui::Context) {
        let state_id = egui::Id::new("vd_hardlink_dialog_open");
        let mut open = ctx
            .data(|data| data.get_temp::<bool>(state_id))
            .unwrap_or(false);
        if !open {
            return;
        }
        if self.scanning || self.deleting || self.hardlinking || self.review_open {
            ctx.data_mut(|data| data.insert_temp(state_id, false));
            return;
        }
        let (selected_count, group_count) = self.result.as_ref().map_or((0, 0), |model| {
            (
                model.selected_count(),
                model
                    .groups
                    .iter()
                    .filter(|group| !group.selected.is_empty())
                    .count(),
            )
        });
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::new("vd_hardlink_modal"))
            .backdrop_color(Color32::from_black_alpha(210))
            .show(ctx, |ui| {
                ui.set_width(650.0);
                ui.label(
                    RichText::new("ЖЁСТКИЕ ССЫЛКИ ВМЕСТО ДУБЛИКАТОВ")
                        .size(19.0)
                        .color(TEXT)
                        .strong(),
                );
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Будут обработаны отмеченные дубликаты: {selected_count} в {group_count} точных группах. \
                             Неотмеченный файл каждой группы останется оригиналом. После замены оба пути будут \
                             указывать на одни данные на NTFS; содержимое предварительно сверяется полным BLAKE3. \
                             Файлы не удаляются и остаются доступны по прежним путям."
                        ))
                        .size(13.5)
                        .color(TEXT),
                    )
                    .wrap(),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Операция меняет файлы на диске. Продолжайте только если понимаете последствия.",
                    )
                    .size(12.8)
                    .color(ACCENT_BRIGHT),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if outline_button(ui, "ОТМЕНА").clicked() {
                        cancel = true;
                    }
                    if cut_button(
                        ui,
                        "ЗАМЕНИТЬ НА ЖЁСТКИЕ ССЫЛКИ",
                        ACCENT,
                        WHITE,
                        true,
                        true,
                    )
                    .clicked()
                    {
                        confirm = true;
                    }
                });
            });
        if confirm {
            self.start_hardlink_conversion(ctx);
            open = false;
        } else if cancel {
            open = false;
        }
        ctx.data_mut(|data| data.insert_temp(state_id, open));
    }

    pub(super) fn show_center(&mut self, ctx: &egui::Context) {
        if self.deleting {
            let response = egui::CentralPanel::default()
                .frame(Frame::new().fill(BG).inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 18,
                }))
                .show(ctx, |ui| {
                    render_center_subtab_bar(self, ui, ctx);
                    workspace_header(ui, "УДАЛЕНИЕ // ВЫПОЛНЯЕТСЯ", "", None, false);
                    self.show_removal_ui(ui);
                });
            self.center_rect = Some(response.response.rect);
            return;
        }
        if self.scanning {
            let response = egui::CentralPanel::default()
                .frame(Frame::new().fill(BG).inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 18,
                }))
                .show(ctx, |ui| {
                    render_center_subtab_bar(self, ui, ctx);
                    workspace_header(ui, "СКАНИРОВАНИЕ // ИДЁТ ОБРАБОТКА", "", None, false);
                    self.show_scanning_ui(ui);
                });
            self.center_rect = Some(response.response.rect);
            return;
        }
        if self.result.is_none() {
            let response = egui::CentralPanel::default()
                .frame(Frame::new().fill(BG).inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 18,
                }))
                .show(ctx, |ui| {
                    render_center_subtab_bar(self, ui, ctx);
                    workspace_header(
                        ui,
                        "ОЖИДАНИЕ ЗАПУСКА // ВЫБЕРИТЕ ИСТОЧНИКИ СЛЕВА",
                        "",
                        None,
                        false,
                    );
                    if self.config.animations != AnimationMode::Off {
                        let now = ui.input(|input| input.time) as f32;
                        fx::paint_ambient_workspace(ui.painter(), ui.max_rect(), now);
                    }
                    let chart_now = ui.input(|input| input.time);
                    let chart_animate = self.config.animations == AnimationMode::Full;
                    let charts_visible = self.video_charts.factor(chart_now, chart_animate) > 0.002;
                    reserve_idle_charts_slot(ui, charts_visible, "ВИДЕО");
                    let custom_folders = custom_source_folders(&self.config.folders);
                    if custom_folders.is_empty() {
                        self.show_empty_state(ui, false, None);
                    } else {
                        render_selected_folders_showcase(
                            ui,
                            &custom_folders,
                            &mut self.folder_showcase,
                        );
                    }
                });
            self.center_rect = Some(response.response.rect);
            return;
        }

        let mut model = self.result.take().expect("результат проверен выше");
        let mut new_inspector = self.selected_file;
        let mut groups_shown = self.groups_shown;
        let mut chosen_preset: Option<Preset> = None;
        let mut result_search = self.result_search.clone();
        let mut chosen_reference: Option<PathBuf> = None;
        let reference_folder = self.reference_folder.clone();
        let delete_messages = self.last_delete_messages.clone();
        let freed_animation = self.freed_animation;
        let mut analysis_errors_open = self.video_analysis_errors_open;
        let response = egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin {
                        left: 18,
                        right: 18,
                        top: 0,
                        bottom: 16,
                    }),
            )
            .show(ctx, |ui| {
                render_center_subtab_bar(self, ui, ctx);
                if let Some(animation) = freed_animation {
                    let now = ui.input(|input| input.time);
                    draw_freed_banner(ui, &animation, now);
                    ui.add_space(8.0);
                }
                if model.groups.is_empty() {
                    workspace_header(
                        ui,
                        "ДУБЛИКАТЫ НЕ НАЙДЕНЫ",
                        "",
                        None,
                        false,
                    );
                    let chart_now = ui.input(|input| input.time);
                    let chart_animate = self.config.animations == AnimationMode::Full;
                    let charts_visible =
                        self.video_charts.factor(chart_now, chart_animate) > 0.002;
                    reserve_idle_charts_slot(ui, charts_visible, "ВИДЕО");
                    self.show_empty_state(ui, true, model.notice.as_deref());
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
                        "//  ПРОСМОТРЕНО ВИДЕО: {}  //  ФАЙЛОВ: {}  //  ПОТЕНЦИАЛ: {}",
                        model.scanned_videos,
                        model.total_files(),
                        format_size(model.reclaimable_bytes())
                    ),
                    Some(match model.mode {
                        SearchMode::Exact => "BLAKE3 / EXACT",
                        SearchMode::Similar => "dHash / SIMILAR",
                    }),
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
                        egui::Label::new(RichText::new(message).size(12.8).color(ACCENT_BRIGHT))
                            .wrap(),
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
                let total_bytes: u64 = model.groups.iter().map(GuiGroup::total_bytes).sum();
                let reclaimable_bytes: u64 = model
                    .groups
                    .iter()
                    .map(GuiGroup::potential_reclaim)
                    .sum();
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
                let chart_animate = self.config.animations == AnimationMode::Full;
                let chart_visible = self.video_charts.factor(chart_now, chart_animate) > 0.002;
                if let Some(action) = charts::duplicate_panel(
                    ui,
                    &self.video_charts,
                    chart_now,
                    chart_animate,
                    &chart_data,
                    self.video_chart_group,
                    self.video_chart_extension.as_deref(),
                ) {
                    match action {
                        charts::DuplicateChartAction::SelectHeaviestGroup => {
                            if let Some(group) = chart_data.top_groups.first() {
                                self.video_chart_group = Some(group.original_index);
                                self.video_chart_scroll_to = Some(group.original_index);
                                self.video_chart_extension = None;
                                result_search.clear();
                                groups_shown =
                                    groups_shown.max(group.original_index.saturating_add(1));
                            }
                        }
                        charts::DuplicateChartAction::ClearFilters => {
                            self.video_chart_group = None;
                            self.video_chart_scroll_to = None;
                            self.video_chart_extension = None;
                        }
                        charts::DuplicateChartAction::ToggleGroup(index) => {
                            if self.video_chart_group == Some(index) {
                                self.video_chart_group = None;
                                self.video_chart_scroll_to = None;
                            } else {
                                self.video_chart_group = Some(index);
                                self.video_chart_scroll_to = Some(index);
                                self.video_chart_extension = None;
                                result_search.clear();
                                groups_shown = groups_shown.max(index.saturating_add(1));
                            }
                        }
                        charts::DuplicateChartAction::ToggleExtension(extension) => {
                            if self.video_chart_extension.as_deref() == Some(extension.as_str()) {
                                self.video_chart_extension = None;
                            } else {
                                self.video_chart_extension = Some(extension);
                                self.video_chart_group = None;
                                self.video_chart_scroll_to = None;
                                result_search.clear();
                                groups_shown = 40;
                            }
                        }
                    }
                }
                if chart_visible {
                    ui.add_space(7.0);
                }
                if let Some(extension) = self.video_chart_extension.clone() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("ФИЛЬТР ФОРМАТА: .{extension}"))
                                .size(12.0)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                        if outline_button(ui, "× СБРОС").clicked() {
                            self.video_chart_extension = None;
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
                ui.add_space(6.0);
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("ПОИСК")
                                    .size(12.0)
                                    .color(ACCENT_BRIGHT)
                                    .strong(),
                            );
                            let field_width = (ui.available_width() - 164.0).max(84.0);
                            let search = ui.add_sized(
                                [field_width, 26.0],
                                egui::TextEdit::singleline(&mut result_search)
                                    .hint_text("имя или путь файла…")
                                    .margin(Margin::symmetric(8, 4)),
                            );
                            if search.changed() {
                                groups_shown = 40;
                            }
                            if !result_search.is_empty()
                                && outline_button(ui, "×  СБРОС").clicked()
                            {
                                result_search.clear();
                                groups_shown = 40;
                            }
                            let matched = model
                                .groups
                                .iter()
                                .filter(|group| {
                                    group_matches_search(group, &result_search)
                                        && self.video_chart_extension.as_ref().is_none_or(
                                            |extension| group_matches_extension(group, extension),
                                        )
                                })
                                .count();
                            ui.label(
                                RichText::new(format!("{} / {} ГРУПП", matched, model.groups.len()))
                                    .size(12.0)
                                    .color(MUTED),
                            );
                        });
                        ui.add_space(5.0);
                        ui.horizontal_wrapped(|ui| {
                            if outline_button(ui, "ОСТАВИТЬ ЭТАЛОННУЮ ПАПКУ…").clicked() {
                                if let Some(folder) = pick_folder_for_drive(
                                    "Выберите эталонную папку-оригинал",
                                    self.config.folders.as_slice(),
                                    self.last_clicked_drive.as_deref(),
                                    reference_folder.as_slice(),
                                ) {
                                    chosen_reference = Some(folder);
                                }
                            }
                            if let Some(folder) = &reference_folder {
                                ui.label(
                                    RichText::new(format!(
                                        "ЭТАЛОН: {}",
                                        folder.display()
                                    ))
                                    .size(12.0)
                                    .color(TEXT),
                                );
                                if outline_button(ui, "ПРИМЕНИТЬ ЕЩЁ РАЗ").clicked() {
                                    chosen_reference = Some(folder.clone());
                                }
                            } else {
                                ui.label(
                                    RichText::new(
                                        "Дубликаты вне выбранной папки будут отмечены автоматически.",
                                    )
                                    .size(12.0)
                                    .color(MUTED),
                                );
                            }
                        });
                    });
                ui.add_space(6.0);
                draw_hrule(ui);
                ui.add_space(6.0);

                let query = result_search.trim().to_lowercase();
                let visible_groups: Vec<usize> = model
                    .groups
                    .iter()
                    .enumerate()
                    .filter(|(_, group)| {
                        group_matches_search(group, &query)
                            && self.video_chart_extension.as_ref().is_none_or(|extension| {
                                group_matches_extension(group, extension)
                            })
                    })
                    .map(|(index, _)| index)
                    .collect();
                let mut chart_scroll_done = false;
                egui::ScrollArea::vertical()
                    .id_salt("groups_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let total = visible_groups.len();
                        if total == 0 {
                            ui.add_space(24.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("ПО ЗАПРОСУ НИЧЕГО НЕ НАЙДЕНО")
                                        .size(14.0)
                                        .color(TEXT)
                                        .strong(),
                                );
                                ui.add_space(5.0);
                                ui.label(
                                    RichText::new("Измените запрос или сбросьте фильтр.")
                                        .size(13.5)
                                        .color(MUTED),
                                );
                                ui.add_space(10.0);
                                if outline_button(ui, "СБРОСИТЬ ПОИСК").clicked() {
                                    result_search.clear();
                                    groups_shown = 40;
                                }
                            });
                            return;
                        }
                        let limit = groups_shown.min(total);
                        for group_index in visible_groups.iter().copied().take(limit) {
                            let group = &mut model.groups[group_index];
                            let card_rect = draw_group_card(
                                ui,
                                group_index,
                                group,
                                &mut self.row_thumbs,
                                new_inspector,
                                &mut new_inspector,
                                self.video_chart_group == Some(group_index),
                            );
                            if self.video_chart_scroll_to == Some(group_index) {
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
                    self.video_chart_scroll_to = None;
                }
            });
        self.center_rect = Some(response.response.rect);
        let search_changed = result_search != self.result_search;
        self.result_search = result_search;
        self.groups_shown = if search_changed { 40 } else { groups_shown };
        self.result = Some(model);
        self.video_analysis_errors_open = analysis_errors_open;
        if let Some(preset) = chosen_preset {
            self.apply_preset(preset);
        }
        if let Some(folder) = chosen_reference {
            self.apply_reference_folder(folder);
        }
        if self.selected_file != new_inspector {
            self.selected_file = new_inspector;
        }
        if let Some((group_index, file_index)) = self.selected_file {
            let path = self
                .result
                .as_ref()
                .and_then(|model| model.groups.get(group_index))
                .and_then(|group| group.files.get(file_index))
                .map(|file| file.info.path.clone());
            if let Some(path) = path {
                self.ensure_preview(&path, false);
            }
        }
    }

    pub(super) fn show_scanning_ui(&mut self, ui: &mut Ui) {
        let now = ui.input(|input| input.time);
        let animated = self.config.animations == AnimationMode::Full;
        let glints = self.config.animations != AnimationMode::Off;
        let time = if glints { now as f32 } else { 0.0 };
        let opacity = if animated {
            self.scan_intro_started
                .map_or(1.0, |started| fx::scan_intro_alpha((now - started) as f32))
        } else {
            1.0
        };
        // Панель прогресса проявляется уже под следом клинка.
        ui.set_opacity(opacity);
        ui.vertical_centered(|ui| {
            ui.add_space(22.0);
            let side = 300.0_f32
                .min((ui.available_width() - 8.0).max(170.0))
                .min((ui.available_height() - 276.0).max(150.0));
            let (sigil_rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
            fx::paint_scan_sigil(ui.painter(), sigil_rect, time);
            ui.add_space(8.0);
            let progress = self.scan_progress.as_ref();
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
                RichText::new("СКАНИРОВАНИЕ // ВИДЕО")
                    .size(27.0)
                    .color(TEXT)
                    .strong(),
            );
            let done = progress.map_or(0, |progress| progress.done_files());
            let total = progress.map_or(0, |progress| progress.total_files());
            ui.add_space(8.0);
            ui.label(
                RichText::new(stage_title(stage))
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
                self.cancel_scan();
            }
        });
        ui.set_opacity(1.0);
    }

    pub(super) fn show_removal_ui(&self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(130.0);
            let (icon_rect, _) = ui.allocate_exact_size(vec2(110.0, 110.0), Sense::hover());
            paint_knife(ui.painter(), icon_rect, ACCENT_BRIGHT);
            ui.add_space(20.0);
            ui.label(
                RichText::new("ИДЁТ УДАЛЕНИЕ")
                    .size(27.0)
                    .color(TEXT)
                    .strong(),
            );
            let progress = self.delete_progress.as_ref();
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

    pub(super) fn show_empty_state(&self, ui: &mut Ui, no_results: bool, diagnostic: Option<&str>) {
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
                } else {
                    ui.label(
                        RichText::new(
                            "Измените фильтры, источники или режим поиска и запустите сканирование повторно.",
                        )
                        .size(14.5)
                        .color(MUTED),
                    );
                }
                ui.add_space(10.0);
                ui.label(
                    RichText::new("Ни один файл не удаляется без вашего подтверждения.")
                        .size(12.8)
                        .color(MUTED),
                );
            });
            return;
        }

        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("СКАНИРОВАНИЕ НЕ ЗАПУЩЕНО")
                    .size(25.0)
                    .color(TEXT)
                    .strong(),
            );
            ui.add_space(10.0);
            ui.label(
                RichText::new(
                    "Выберите источники, настройте фильтры и запустите проверку.\nНайденные группы появятся здесь.",
                )
                .size(14.0)
                .color(MUTED),
            );
            ui.add_space(22.0);
            render_steps_guide_card(
                ui,
                self.steps_guide_anim_start,
                self.config.animations == AnimationMode::Full,
            );
            ui.add_space(14.0);
            ui.label(
                RichText::new("Ни один файл не удаляется без вашего подтверждения.")
                    .size(12.8)
                    .color(MUTED),
            );
        });
    }

    pub(super) fn show_bottom_bar(&mut self, ctx: &egui::Context) {
        let selected_count = self.result.as_ref().map_or(0, ScanModel::selected_count);
        let selected_bytes = self.result.as_ref().map_or(0, ScanModel::selected_bytes);
        let status_text = self.status.as_ref().map(|status| status.text.clone());
        let status_error = self.status.as_ref().is_some_and(|status| status.error);
        let mut open_review = false;
        let mut open_hardlink = false;
        egui::TopBottomPanel::bottom("vd_bottom")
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
                                RichText::new(if self.scanning {
                                    "Сканирование выполняется в фоне…"
                                } else if self.deleting {
                                    "Удаление выполняется в фоне…"
                                } else {
                                    "Безопасное удаление: только в Корзину после проверки"
                                })
                                .size(12.8)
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
                            && !self.scanning
                            && !self.deleting
                            && !self.hardlinking
                            && !self.review_open;
                        let label = format!("ОЧЕРЕДЬ УДАЛЕНИЯ ({selected_count})");
                        if cut_button(ui, &label, ACCENT, WHITE, true, can_delete).clicked() {
                            open_review = true;
                        }
                        let can_hardlink = selected_count > 0
                            && !self.scanning
                            && !self.deleting
                            && !self.hardlinking
                            && !self.review_open
                            && self
                                .result
                                .as_ref()
                                .is_some_and(|model| model.mode == SearchMode::Exact);
                        let response = ui
                            .add_enabled_ui(can_hardlink, |ui| {
                                outline_button(ui, "ЖЁСТКИЕ ССЫЛКИ")
                            })
                            .inner;
                        if response
                            .on_disabled_hover_text(
                                "Доступно для отмеченных точных дубликатов. Неотмеченный файл останется оригиналом.",
                            )
                            .clicked()
                        {
                            open_hardlink = true;
                        }
                    });
                });
            });
        if open_review {
            self.review_open = true;
        }
        if open_hardlink {
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new("vd_hardlink_dialog_open"), true);
            });
        }
        self.show_hardlink_dialog(ctx);
    }
}

/// Диагностическая карточка для пустого результата: объясняет, на каком
/// фильтре остановился поиск, вместо сухого «дубликаты не найдены».
pub(super) fn show_scan_diagnostics_card(ui: &mut Ui, message: &str) {
    let card_width = ui.available_width().min(680.0);
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(22, 16))
        .show(ui, |ui| {
            ui.set_width((card_width - 44.0).max(220.0));
            ui.horizontal(|ui| {
                let (marker, _) = ui.allocate_exact_size(vec2(3.0, 14.0), Sense::hover());
                ui.painter()
                    .rect_filled(marker, CornerRadius::ZERO, ACCENT_BRIGHT);
                ui.add_space(4.0);
                ui.label(
                    RichText::new("ПОЧЕМУ НИЧЕГО НЕ НАЙДЕНО")
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
            });
            ui.add_space(6.0);
            ui.label(RichText::new(message).size(14.5).color(TEXT));
        });
}

#[allow(clippy::too_many_arguments)]
fn run_scan_worker(
    _id: u64,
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
) -> Result<ScanModel, String> {
    let mut sorted_extensions = extensions.clone();
    sorted_extensions.sort();
    sorted_extensions.dedup();
    let allowed_extensions: Option<HashSet<String>> = if extensions.is_empty() {
        None
    } else {
        Some(extensions.iter().cloned().collect())
    };
    let single_root = roots.len() == 1;

    // Каждый явный запуск сканирования в GUI обязан заново обойти папки:
    // сохранённый снимок сессии мог устареть и не содержать новых файлов.
    // Кэш метаданных/хешей отдельных неизменённых файлов при этом
    // переиспользуется внутри обхода и хеширования.

    let mut all_files = Vec::new();
    let mut scan_stats = ScanStats::default();
    let mut diagnostics = crate::scan::ScanDiagnostics::default();
    let mut root_errors = Vec::new();
    let mut successful_roots = 0_usize;
    for folder in &roots {
        if progress.is_cancelled() {
            return Err("Операция отменена".into());
        }
        match scan_directory_with_exclusions_and_hidden(
            folder,
            allowed_extensions.as_ref(),
            min_bytes,
            &exclusions,
            include_hidden,
            progress,
        ) {
            Ok(outcome) => {
                accumulate_scan_stats(&mut scan_stats, outcome.stats);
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
        // Снимок .video_dupes_cache хранит результаты глубокого BLAKE3-поиска.
        // Быстрые краевые группы туда не пишем, иначе следующий глубокий скан
        // принял бы их за полный хеш.
        if !fast_scan_mode && single_root && root_errors.is_empty() {
            let root = &roots[0];
            if let Some(state_path) = session::state_path_for_with_hidden(
                root,
                min_bytes,
                &sorted_extensions,
                &exclusions,
                mode.as_cache_key(),
                include_hidden,
            ) {
                if groups.is_empty() {
                    // Пустой результат не сохраняем как валидный снимок:
                    // иначе ошибочно пустой обход (в частности, когда корень
                    // диска был отфильтрован как скрытый) оседал бы в
                    // .video_dupes_cache. Устаревший пустой снимок удаляем.
                    let _ = session::remove(&state_path);
                } else {
                    let _ = session::save(
                        &state_path,
                        root,
                        min_bytes,
                        &sorted_extensions,
                        &scan_stats,
                        &hash_stats,
                        &groups,
                    );
                }
            }
        }
        if groups.is_empty() {
            let mut text = diagnostics.empty_result_message();
            if let Some(root_notice) = notice.take() {
                text.push(' ');
                text.push_str(&root_notice);
            }
            notice = Some(text);
        }
        Ok(ScanModel::from_exact(groups, scan_stats, notice))
    } else {
        let outcome = similar::analyze_videos(all_files, progress, threshold, tolerance)?;
        if progress.is_cancelled() {
            return Err("Операция отменена".into());
        }
        let mut model = ScanModel::from_similar(outcome, scan_stats);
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
}

fn run_delete_worker(
    groups: Vec<GuiGroup>,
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

fn accumulate_scan_stats(total: &mut ScanStats, part: ScanStats) {
    total.video_files_found += part.video_files_found;
    total.scanned_videos += part.scanned_videos;
    total.skipped_empty += part.skipped_empty;
    total.skipped_small += part.skipped_small;
    total.metadata_errors += part.metadata_errors;
    total.walk_errors += part.walk_errors;
    total.skipped_system_dirs += part.skipped_system_dirs;
}

pub(super) fn group_matches_search(group: &GuiGroup, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || group.files.iter().any(|file| {
            file.info
                .path
                .to_string_lossy()
                .to_lowercase()
                .contains(&query)
        })
}

fn group_matches_extension(group: &GuiGroup, extension: &str) -> bool {
    group.files.iter().any(|file| {
        file.info
            .path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(extension))
    })
}

fn parse_extensions_input(text: &str) -> Result<Vec<String>, String> {
    let mut extensions = Vec::new();
    for raw in text
        .split(|character: char| character == ',' || character == ';' || character.is_whitespace())
    {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let extension = raw.trim_start_matches('.').to_ascii_lowercase();
        if !crate::cli::is_supported_video_extension(&extension) {
            return Err(format!("неподдерживаемое расширение «{raw}»"));
        }
        if !extensions.iter().any(|known| known == &extension) {
            extensions.push(extension);
        }
    }
    Ok(extensions)
}

fn stage_title(stage: u8) -> &'static str {
    match stage {
        1 => "ОБХОД ФАЙЛОВ",
        2 => "ЧАСТИЧНЫЙ ХЕШ BLAKE3",
        3 => "ПОЛНЫЙ ХЕШ BLAKE3",
        4 => "АНАЛИЗ ПЕРЕЖАТЫХ КОПИЙ",
        5 => "УДАЛЕНИЕ",
        _ => "ПОДГОТОВКА",
    }
}

pub(super) fn video_cache_present(config: &AppConfig) -> bool {
    if config.mode != SearchMode::Exact || config.folders.len() != 1 {
        return false;
    }
    let mut extensions = config.extensions.clone();
    extensions.sort();
    extensions.dedup();
    session::state_path_for_with_hidden(
        &config.folders[0],
        min_size_bytes(config.min_size_mb),
        &extensions,
        &config.exclusions,
        config.mode.as_cache_key(),
        config.include_hidden,
    )
    .is_some_and(|path| path.exists())
}

/// Пустой правый «ИНСПЕКТОР» вкладки ВИДЕО: та же шапка, тот же радар и та же
/// сетка отступов, что и на остальных вкладках. Как только строка выбрана,
/// подробности рисует штатный инспектор видео.
pub(super) fn show_video_empty_inspector(app: &VideoDupesApp, ctx: &egui::Context) {
    let (total, free) = selected_volume_space(&app.config.folders);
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
    let cache_present = video_cache_present(&app.config);
    let telemetry = vec![
        ("ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", total_text, false),
        ("СВОБОДНО НА НИХ", free_text, true),
        (
            "ИСКЛЮЧЕНО ПАПОК",
            app.config.exclusions.len().to_string(),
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
    let monitor_mode = match app.config.mode {
        SearchMode::Exact => "ТОЧНЫЕ / BLAKE3",
        SearchMode::Similar => "ПОХОЖИЕ / dHash",
    };
    let (help_title, help_body) = algorithm_help(MediaKind::Video, app.config.mode);
    let spec = SharedInspectorSpec {
        badge: "ФАЙЛ НЕ ВЫБРАН",
        selected: false,
        monitor_mode,
        cache_present,
        is_scanning: app.scanning,
        scroll_id: "vd_video_inspector_scroll",
        telemetry: &telemetry,
        help_title,
        help_body,
    };
    egui::SidePanel::right("vd_inspector")
        .exact_width(RIGHT_INSPECTOR_WIDTH)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(10, 10)),
        )
        .show(ctx, |ui| {
            shared_inspector_panel(ui, RIGHT_INSPECTOR_WIDTH, &spec, |_| {});
        });
}

fn paint_file_attribute_badge(ui: &mut Ui, label: &str, color: Color32) {
    Frame::new()
        .fill(CARD_ALT)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(10.5).color(color).strong());
        });
}

/// Компактные бейджи HIDDEN/READONLY. Данные берутся из кэша, заполненного
/// фоновым сканированием, поэтому отрисовка не выполняет файловый I/O.
pub(super) fn file_attribute_badges(ui: &mut Ui, path: &Path) {
    let flags = crate::scan::cached_file_attribute_flags(path);
    if flags.hidden {
        paint_file_attribute_badge(ui, "СКРЫТЫЙ", MUTED);
    }
    if flags.readonly {
        paint_file_attribute_badge(ui, "READ-ONLY", ACCENT_BRIGHT);
    }
}

fn draw_group_card(
    ui: &mut Ui,
    group_index: usize,
    group: &mut GuiGroup,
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
                            RichText::new(match group.kind {
                                GroupKind::Exact => "// ТОЧНЫЙ ДУБЛИКАТ",
                                GroupKind::Similar => "// ПЕРЕЖАТАЯ КОПИЯ",
                            })
                            .size(12.0)
                            .color(ACCENT_BRIGHT),
                        );
                        if let Some(distance) = group.max_distance {
                            ui.label(
                                RichText::new(format!("// Δ ≤ {distance:.1} бит"))
                                    .size(12.0)
                                    .color(MUTED),
                            );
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
                            row_thumbnail_widget(ui, row_thumbs, &file.info.path, row_visible);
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
                                    super::hardlink_badge(ui, &file.info.path);
                                    file_attribute_badges(ui, &file.info.path);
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
                // Вся строка, кроме чекбокса и иконки, открывает файл по двойному
                // клику и показывает контекстное меню по правой кнопке.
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
                    ui.id().with(("vd_video_file", group_index, file_index)),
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
