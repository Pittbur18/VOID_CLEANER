use super::*;

/// Пара файлов, которую правый инспектор показывает в режиме «1 : 1».
pub(super) struct CompareView {
    pub(super) left: GuiFile,
    pub(super) right: GuiFile,
    pub(super) right_marked: bool,
    pub(super) inspected_is_left: bool,
    pub(super) inspected_is_right: bool,
}

impl VideoDupesApp {
    pub(super) fn show_inspector(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("vd_inspector")
            // Как в tools_gui.rs: единая компактная ширина без растяжения.
            .exact_width(super::RIGHT_INSPECTOR_WIDTH)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("inspector_scroll")
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - 32.0).max(48.0))
                    .show(ui, |ui| self.inspector_body(ui));
                ui.add_space(4.0);
                paint_hotkey_hints(ui);
            });
    }

    pub(super) fn inspector_body(&mut self, ui: &mut Ui) {
        let mut compare_mode = self.compare_mode;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("ИНСПЕКТОР")
                    .size(13.0)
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
                                .size(10.5)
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
        if compare_mode != self.compare_mode {
            self.compare_mode = compare_mode;
            ui.ctx().request_repaint();
        }
        draw_hrule(ui);
        ui.add_space(5.0);
        let compare_active = self.compare_mode;
        let selected = self.selected_file.and_then(|(group_index, file_index)| {
            self.result.as_ref().and_then(|model| {
                let group = model.groups.get(group_index)?;
                let file = group.files.get(file_index)?;
                let compare = if compare_active {
                    comparison_pair(group, file_index).map(|(left_index, right_index)| {
                        CompareView {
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
        let Some((file_index, kind, is_marked, group_size, file, compare)) = selected else {
            empty_inspector_summary(
                ui,
                MediaKind::Video,
                self.config.mode,
                &self.config.folders,
                self.config.exclusions.len(),
                video_cache_present(&self.config),
            );
            return;
        };

        if let Some(compare) = compare {
            self.ensure_preview(&compare.left.info.path, false);
            self.ensure_preview(&compare.right.info.path, false);
            self.show_compare_view(ui, &file, kind, &compare);
            return;
        }

        let path = file.info.path.clone();
        self.ensure_preview(&path, false);
        let file_name = file_name(&path);
        ui.label(
            RichText::new(&file_name)
                .size(16.0)
                .color(INSPECTOR_VALUE)
                .strong(),
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(if is_marked {
                    "● В ОЧЕРЕДИ УДАЛЕНИЯ"
                } else {
                    "○ ОСТАЁТСЯ В ГРУППЕ"
                })
                .size(11.0)
                .color(if is_marked {
                    ACCENT_BRIGHT
                } else {
                    INSPECTOR_LABEL
                }),
            );
            ui.label(
                RichText::new(format!(
                    "  //  {}/{} в группе  //  {}",
                    file_index + 1,
                    group_size,
                    match kind {
                        GroupKind::Exact => "BLAKE3",
                        GroupKind::Similar => "dHash",
                    }
                ))
                .size(10.5)
                .color(INSPECTOR_LABEL),
            );
        });
        ui.add_space(6.0);

        let width = ui.available_width();
        let meta = effective_meta(&file, &self.previews);
        let badge = video_preview_badge(meta.as_ref());
        inspector_preview(ui, self.previews.get(&path), width, Some(&badge));
        if let Some(PreviewState::Failed(error)) = self.previews.get(&path) {
            ui.add(egui::Label::new(RichText::new(error).size(10.5).color(ACCENT_BRIGHT)).wrap());
        }
        ui.add_space(8.0);

        let rows = video_meta_rows(meta.as_ref(), &file.info);
        key_value_table(ui, "inspector_meta", &rows);
        ui.add_space(6.0);
        self.inspector_path_actions(ui, &path, "ПОЛНЫЙ ПУТЬ");
    }

    pub(super) fn show_compare_view(
        &mut self,
        ui: &mut Ui,
        inspected: &GuiFile,
        kind: GroupKind,
        compare: &CompareView,
    ) {
        let left_meta = effective_meta(&compare.left, &self.previews);
        let right_meta = effective_meta(&compare.right, &self.previews);
        let winners = compare_winners(
            left_meta.as_ref(),
            compare.left.info.size,
            right_meta.as_ref(),
            compare.right.info.size,
        );
        let duplicate_is_better =
            [winners.resolution, winners.bitrate].contains(&Some(MetricSide::Right));
        let inspected_name = file_name(&inspected.info.path);
        ui.add(
            egui::Label::new(
                RichText::new(format!("ПРОСМОТР: {inspected_name}"))
                    .size(11.5)
                    .color(INSPECTOR_VALUE)
                    .strong(),
            )
            .truncate(),
        )
        .on_hover_text(inspected_name);
        ui.label(
            RichText::new(match kind {
                GroupKind::Exact => "1 : 1  //  ТОЧНЫЕ КОПИИ  /  BLAKE3",
                GroupKind::Similar => "1 : 1  //  ПЕРЕЖАТЫЕ КОПИИ  /  dHash",
            })
            .size(10.0)
            .color(INSPECTOR_LABEL),
        );
        ui.add_space(5.0);

        ui.columns(2, |columns| {
            comparison_card(
                &mut columns[0],
                CompareCard {
                    role: "ОРИГИНАЛ",
                    status: "ОСТАЁТСЯ В ГРУППЕ",
                    status_color: INSPECTOR_LABEL,
                    file: &compare.left,
                    meta: left_meta.as_ref(),
                    preview: self.previews.get(&compare.left.info.path),
                    inspected: compare.inspected_is_left,
                    winner_resolution: winners.resolution == Some(MetricSide::Left),
                    winner_bitrate: winners.bitrate == Some(MetricSide::Left),
                    winner_size: winners.size == Some(MetricSide::Left),
                },
            );
            comparison_card(
                &mut columns[1],
                CompareCard {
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
                        INSPECTOR_LABEL
                    },
                    file: &compare.right,
                    meta: right_meta.as_ref(),
                    preview: self.previews.get(&compare.right.info.path),
                    inspected: compare.inspected_is_right,
                    winner_resolution: winners.resolution == Some(MetricSide::Right),
                    winner_bitrate: winners.bitrate == Some(MetricSide::Right),
                    winner_size: winners.size == Some(MetricSide::Right),
                },
            );
        });
        ui.add_space(6.0);
        if duplicate_is_better && compare.right_marked {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "▲ ДУБЛИКАТ ИМЕЕТ БОЛЬШЕЕ РАЗРЕШЕНИЕ ИЛИ БИТРЕЙТ — ПРОВЕРЬТЕ ВЫБОР ПЕРЕД УДАЛЕНИЕМ",
                    )
                    .size(10.0)
                    .color(ACCENT_BRIGHT),
                )
                .wrap(),
            );
        }
        ui.add(
            egui::Label::new(
                RichText::new(
                    "▲ — БОЛЬШИЙ ПОКАЗАТЕЛЬ. РАЗРЕШЕНИЕ СРАВНИВАЕТСЯ ПО ЧИСЛУ ПИКСЕЛЕЙ; БИТРЕЙТ — ПО ПОТОКУ ВИДЕО.",
                )
                .size(9.0)
                .color(INSPECTOR_LABEL),
            )
            .wrap(),
        );
        ui.add_space(9.0);
        self.inspector_path_actions(ui, &inspected.info.path, "ВЫБРАННЫЙ ФАЙЛ");
    }

    pub(super) fn inspector_path_actions(&mut self, ui: &mut Ui, path: &Path, caption: &str) {
        config_card(ui, caption, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(path.display().to_string())
                        .size(11.0)
                        .color(INSPECTOR_VALUE),
                )
                .wrap(),
            );
            ui.add_space(7.0);
            path_copy_button(ui, self, path);
        });
        ui.add_space(8.0);
        if outline_button_full(ui, "▶  ОТКРЫТЬ В ПЛЕЕРЕ").clicked() {
            match open_in_player(path) {
                Ok(()) => self.set_status(format!("Открываю в плеере: {}", path.display()), false),
                Err(error) => self.set_status(error, true),
            }
        }
        if outline_button_full(ui, "⌖  ПОКАЗАТЬ В ПРОВОДНИКЕ").clicked() {
            match reveal_in_explorer(path) {
                Ok(()) => {}
                Err(error) => self.set_status(error, true),
            }
        }
        ui.add_space(8.0);
        if let Some(stats) = self.config_error.as_ref() {
            ui.label(RichText::new(stats).size(10.5).color(ACCENT_BRIGHT));
        }
    }
}

fn video_meta_rows(meta: Option<&VideoMeta>, info: &FileInfo) -> Vec<(&'static str, String)> {
    vec![
        ("РАЗРЕШЕНИЕ", meta.map_or("—".into(), VideoMeta::resolution)),
        (
            "БИТРЕЙТ",
            meta.map_or("—".into(), |meta| format_bitrate(meta.bitrate)),
        ),
        ("КОДЕК", meta.map_or("—".into(), |meta| meta.codec.clone())),
        (
            "ДЛИТЕЛЬНОСТЬ",
            meta.map_or("—".into(), |meta| format_duration(meta.duration_sec)),
        ),
        ("РАЗМЕР", format_size(info.size)),
        ("ДАТА ИЗМЕНЕНИЯ", format_timestamp(info.modified)),
    ]
}

fn effective_meta(file: &GuiFile, previews: &HashMap<PathBuf, PreviewState>) -> Option<VideoMeta> {
    file.meta
        .clone()
        .or_else(|| match previews.get(&file.info.path) {
            Some(PreviewState::Ready {
                meta: Some(meta), ..
            }) => Some(meta.clone()),
            _ => None,
        })
}

/// Инспектор выбирает, какой файл остаётся, а какой показывает справа.
pub(super) fn comparison_pair(group: &GuiGroup, inspected: usize) -> Option<(usize, usize)> {
    if group.files.len() < 2 || inspected >= group.files.len() {
        return None;
    }
    let marked = &group.selected;
    let keeper = if !marked.is_empty() && !marked.contains(&inspected) {
        // Пользователь досматривает ту самую копию, которая остаётся.
        inspected
    } else {
        best_keeper_index(group)?
    };
    let duplicate = if inspected != keeper && (marked.is_empty() || marked.contains(&inspected)) {
        inspected
    } else if marked.is_empty() {
        best_other_index(group, keeper)?
    } else {
        best_marked_index(group, keeper)?
    };
    (duplicate != keeper).then_some((keeper, duplicate))
}

fn best_keeper_index(group: &GuiGroup) -> Option<usize> {
    let mut candidates: Vec<usize> = (0..group.files.len())
        .filter(|index| !group.selected.contains(index))
        .collect();
    if candidates.is_empty() {
        candidates.extend(0..group.files.len());
    }
    candidates
        .into_iter()
        .min_by(|&left, &right| match group.kind {
            GroupKind::Similar => {
                let left_quality = group.files[left].meta.as_ref().map(VideoMeta::quality_key);
                let right_quality = group.files[right].meta.as_ref().map(VideoMeta::quality_key);
                right_quality
                    .cmp(&left_quality)
                    .then_with(|| left.cmp(&right))
            }
            GroupKind::Exact => group.files[left]
                .info
                .modified
                .cmp(&group.files[right].info.modified)
                .then_with(|| left.cmp(&right)),
        })
}

/// Запасной «дубликат» для сравнения, когда ничего не отмечено, а выбран
/// именно оригинал: для пережатых копий берём самый слабый вариант.
fn best_other_index(group: &GuiGroup, keeper: usize) -> Option<usize> {
    let candidates = (0..group.files.len()).filter(|&index| index != keeper);
    match group.kind {
        GroupKind::Similar => candidates.min_by(|&left, &right| {
            let left_quality = group.files[left].meta.as_ref().map(VideoMeta::quality_key);
            let right_quality = group.files[right].meta.as_ref().map(VideoMeta::quality_key);
            left_quality
                .cmp(&right_quality)
                .then_with(|| left.cmp(&right))
        }),
        GroupKind::Exact => candidates.min(),
    }
}

/// Отмеченный к удалению дубликат: для пережатых копий — самый слабый,
/// чтобы контраст с оригиналом был нагляднее.
fn best_marked_index(group: &GuiGroup, keeper: usize) -> Option<usize> {
    let candidates = group
        .selected
        .iter()
        .copied()
        .filter(|&index| index != keeper && index < group.files.len());
    match group.kind {
        GroupKind::Similar => candidates.min_by(|&left, &right| {
            let left_quality = group.files[left].meta.as_ref().map(VideoMeta::quality_key);
            let right_quality = group.files[right].meta.as_ref().map(VideoMeta::quality_key);
            left_quality
                .cmp(&right_quality)
                .then_with(|| left.cmp(&right))
        }),
        GroupKind::Exact => candidates.min(),
    }
}

pub(super) fn winning_side(left: u64, right: u64) -> Option<MetricSide> {
    if left > right {
        Some(MetricSide::Left)
    } else if right > left {
        Some(MetricSide::Right)
    } else {
        None
    }
}

/// Сравнивает только те показатели, которые известны для обеих копий.
pub(super) fn compare_winners(
    left_meta: Option<&VideoMeta>,
    left_size: u64,
    right_meta: Option<&VideoMeta>,
    right_size: u64,
) -> CompareWinners {
    let resolution = match (left_meta, right_meta) {
        (Some(left), Some(right)) if left.pixels() > 0 && right.pixels() > 0 => {
            winning_side(left.pixels(), right.pixels())
        }
        _ => None,
    };
    let bitrate = match (left_meta, right_meta) {
        (Some(left), Some(right)) if left.bitrate > 0 && right.bitrate > 0 => {
            winning_side(left.bitrate, right.bitrate)
        }
        _ => None,
    };
    CompareWinners {
        resolution,
        bitrate,
        size: winning_side(left_size, right_size),
    }
}

pub(super) struct CompareCard<'a> {
    pub(super) role: &'a str,
    pub(super) status: &'a str,
    pub(super) status_color: Color32,
    pub(super) file: &'a GuiFile,
    pub(super) meta: Option<&'a VideoMeta>,
    pub(super) preview: Option<&'a PreviewState>,
    pub(super) inspected: bool,
    pub(super) winner_resolution: bool,
    pub(super) winner_bitrate: bool,
    pub(super) winner_size: bool,
}

pub(super) fn comparison_card(ui: &mut Ui, card: CompareCard<'_>) {
    let border = if card.inspected {
        ACCENT_BRIGHT
    } else {
        BORDER
    };
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(8, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(card.role)
                        .size(10.5)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                if card.inspected {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("◆ ПРОСМОТР").size(8.5).color(INSPECTOR_VALUE));
                    });
                }
            });
            ui.label(
                RichText::new(card.status)
                    .size(9.5)
                    .color(card.status_color),
            );
            ui.add_space(2.0);
            let name = file_name(&card.file.info.path);
            ui.add(
                egui::Label::new(
                    RichText::new(&name)
                        .size(12.5)
                        .color(INSPECTOR_VALUE)
                        .strong(),
                )
                .truncate(),
            )
            .on_hover_text(name);
            hardlink_badge(ui, &card.file.info.path);
            ui.add_space(2.0);
            let width = ui.available_width();
            let badge = card
                .meta
                .map(|meta| format!("{}  //  {}", meta.resolution(), meta.codec));
            inspector_preview(ui, card.preview, width, badge.as_deref());
            ui.add_space(4.0);

            let resolution = card
                .meta
                .map_or_else(|| "—".to_string(), VideoMeta::resolution);
            let bitrate = card
                .meta
                .map_or_else(|| "—".to_string(), |meta| format_bitrate(meta.bitrate));
            let duration = card.meta.map_or_else(
                || "—".to_string(),
                |meta| format_duration(meta.duration_sec),
            );
            let codec = card
                .meta
                .map_or_else(|| "—".to_string(), |meta| meta.codec.clone());

            comparison_metric_row(ui, "РАЗРЕШЕНИЕ", &resolution, card.winner_resolution);
            comparison_metric_row(ui, "БИТРЕЙТ", &bitrate, card.winner_bitrate);
            comparison_metric_row(
                ui,
                "РАЗМЕР",
                &format_size(card.file.info.size),
                card.winner_size,
            );
            comparison_metric_row(ui, "ДЛИТЕЛЬНОСТЬ", &duration, false);
            comparison_metric_row(ui, "КОДЕК", &codec, false);
            comparison_metric_row(
                ui,
                "ИЗМЕНЁН",
                &format_timestamp(card.file.info.modified),
                false,
            );
        });
}

fn comparison_metric_row(ui: &mut Ui, label: &str, value: &str, winner: bool) {
    let frame = Frame::new()
        .fill(if winner {
            Color32::from_rgb(74, 16, 24)
        } else {
            CARD_ALT
        })
        .stroke(if winner {
            Stroke::new(1.0_f32, fx::blood(0.75))
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(5, 3));
    frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(label)
                    .size(9.0)
                    .color(if winner { WHITE } else { INSPECTOR_LABEL })
                    .strong(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(value)
                        .size(10.5)
                        .color(if winner { WHITE } else { INSPECTOR_VALUE })
                        .strong(),
                );
                if winner {
                    ui.label(RichText::new("▲").size(8.0).color(ACCENT_BRIGHT));
                }
            });
        });
    });
}

fn video_preview_badge(meta: Option<&VideoMeta>) -> String {
    match meta {
        Some(meta) => format!("{}  //  {}", meta.resolution(), meta.codec),
        None => "ВИДЕО  //  КАДР".to_string(),
    }
}

fn inspector_preview(ui: &mut Ui, state: Option<&PreviewState>, width: f32, badge: Option<&str>) {
    let width = width.max(1.0);
    let height = width * 9.0 / 16.0;
    if let Some(PreviewState::Ready { texture, .. }) = state {
        let response = ui.add(
            egui::Image::new((texture.id(), vec2(width, height)))
                .fit_to_exact_size(vec2(width, height)),
        );
        let frame = response.rect;
        ui.painter().rect_stroke(
            frame,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, BORDER),
            egui::StrokeKind::Inside,
        );
        paint_preview_chrome(ui.painter(), frame, badge);
        return;
    }
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, BG);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, BORDER),
        egui::StrokeKind::Inside,
    );
    paint_preview_chrome(ui.painter(), rect, badge);
    let (title, detail) = match state {
        Some(PreviewState::Failed(_)) => ("ПРЕВЬЮ НЕДОСТУПНО", ""),
        Some(PreviewState::Loading) | None => {
            ("ЗАГРУЗКА КАДРА…", "Windows извлекает кадр в фоновом потоке")
        }
        Some(PreviewState::Ready { .. }) => ("", ""),
    };
    ui.painter().text(
        rect.center() - vec2(0.0, 11.0),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(12.0),
        if matches!(state, Some(PreviewState::Failed(_))) {
            ACCENT_BRIGHT
        } else {
            INSPECTOR_LABEL
        },
    );
    if !detail.is_empty() {
        ui.painter().text(
            rect.center() + vec2(0.0, 11.0),
            Align2::CENTER_CENTER,
            detail,
            FontId::proportional(if width < 220.0 { 8.5 } else { 10.0 }),
            INSPECTOR_LABEL,
        );
    }
}
