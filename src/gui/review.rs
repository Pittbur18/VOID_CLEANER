use super::*;

impl VideoDupesApp {
    pub(super) fn show_review(&mut self, ctx: &egui::Context) {
        if !self.review_open {
            return;
        }
        let Some(model) = self.result.as_ref() else {
            self.review_open = false;
            return;
        };
        if model.selected_count() == 0 {
            self.review_open = false;
            self.set_status("Нет отмеченных файлов — очередь удаления пуста.", false);
            return;
        }
        let paths = self.selected_paths(false);
        for path in &paths {
            self.ensure_preview(path, true);
        }
        let review_animation = self.review_finish;
        let now = ctx.input(|input| input.time);
        let mut model = self.result.take().expect("результат выше проверен");
        let mut close = false;
        let mut confirm = false;
        let mut choice = self.removal_choice;
        let mut staged_messages = Vec::new();
        {
            let thumbs = &self.thumbs;
            let modal = egui::Modal::new(egui::Id::new("vd_review_modal"))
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
                    let (icon_rect, _) =
                        ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                    paint_knife(ui.painter(), icon_rect, ACCENT_BRIGHT);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("☠ СПИСОК НА УДАЛЕНИЕ")
                                .size(20.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.label(
                            RichText::new("Проверьте состав очереди. Снимите отметку с файлов, которые нужно сохранить.")
                                .size(11.5)
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(4.0);
                draw_hrule(ui);
                ui.add_space(6.0);
                if review_animation.is_none() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("СПОСОБ:").size(11.0).color(MUTED));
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
                            RichText::new("Безвозвратное удаление необратимо. В корзину вернуть файлы будет нельзя.")
                                .size(11.0)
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
                            .size(11.0)
                            .color(MUTED),
                    );
                }
                ui.add_space(4.0);

                if let Some(animation) = review_animation {
                    draw_review_animation_list(ui, &model, animation, now, thumbs);
                } else {
                egui::ScrollArea::vertical()
                    .id_salt("review_scroll")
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
                                .map(|(_, file)| file.info.path.display().to_string())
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
                                                .size(13.0)
                                                .color(TEXT)
                                                .strong(),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "  //  ОСТАЁТСЯ: {remaining_text}  //  файлов в группе: {total_in_group}"
                                            ))
                                            .size(11.0)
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
                                                        .size(11.0)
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
                                            preview_thumb(
                                                ui,
                                                thumbs.get(&path),
                                                vec2(THUMB_WIDTH as f32, THUMB_HEIGHT as f32),
                                            );
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(file_name(&path))
                                                        .size(14.0)
                                                        .color(TEXT)
                                                        .strong(),
                                                );
                                                hardlink_badge(ui, &path);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}  //  {}",
                                                        format_size(file.info.size),
                                                        file.meta
                                                            .as_ref()
                                                            .map_or("—".into(), VideoMeta::resolution)
                                                    ))
                                                    .size(11.0)
                                                    .color(MUTED),
                                                );
                                                if let Some(meta) = &file.meta {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{}  //  {}  //  {}",
                                                            format_duration(meta.duration_sec),
                                                            meta.codec,
                                                            format_bitrate(meta.bitrate)
                                                        ))
                                                        .size(11.0)
                                                        .color(MUTED),
                                                    );
                                                }
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(path.display().to_string())
                                                            .size(10.5)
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
                            .size(13.0)
                            .color(if selected_now > 0 { TEXT } else { MUTED })
                            .strong(),
                        );
                        if selected_now == 0 {
                            ui.label(
                                RichText::new("Все отметки сняты — закройте окно, чтобы ничего не удалять.")
                                    .size(11.0)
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
                                .size(11.5)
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
        self.result = Some(model);
        self.removal_choice = choice;
        if confirm && review_animation.is_none() {
            if !staged_messages.is_empty() {
                self.set_status(staged_messages.join("; "), false);
            }
            if self.config.animations == AnimationMode::Full {
                let total_cards = self.result.as_ref().map_or(0, ScanModel::selected_count);
                self.review_finish = Some(ReviewFinishAnimation {
                    started: now,
                    total_cards,
                });
            } else {
                self.review_open = false;
            }
            self.start_delete(ctx);
            ctx.request_repaint();
        } else if close && review_animation.is_none() {
            self.review_open = false;
        }
    }
}

/// Список отмеченных карточек в момент церемонии удаления в окне ревью.
fn draw_review_animation_list(
    ui: &mut Ui,
    model: &ScanModel,
    animation: ReviewFinishAnimation,
    now: f64,
    thumbs: &HashMap<PathBuf, PreviewState>,
) {
    let elapsed = (now - animation.started).max(0.0) as f32;
    let total = animation.total_cards.max(1);
    let seed_bits = animation.started.to_bits();
    let ceremony_seed = (seed_bits as u32) ^ ((seed_bits >> 32) as u32).rotate_left(7);
    let mut order = 0_usize;
    egui::ScrollArea::vertical()
        .id_salt("review_anim_scroll")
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
                    draw_review_animation_card(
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

pub(super) fn draw_review_animation_card(
    ui: &mut Ui,
    group_index: usize,
    kind: GroupKind,
    file: &GuiFile,
    preview: Option<&PreviewState>,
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
        Some(PreviewState::Ready { texture, .. }) => {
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
                GroupKind::Similar => "ПЕРЕЖАТАЯ КОПИЯ",
            }
        ),
        FontId::proportional(9.5),
        fx::fade(ACCENT_BRIGHT, fade),
    );
    painter.text(
        pos2(text_x, rect.top() + 27.0),
        Align2::LEFT_TOP,
        file_name(&file.info.path),
        FontId::proportional(14.0),
        fx::fade(TEXT, fade),
    );
    let resolution = file
        .meta
        .as_ref()
        .map_or_else(|| "—".to_string(), VideoMeta::resolution);
    painter.text(
        pos2(text_x, rect.top() + 49.0),
        Align2::LEFT_TOP,
        format!("{}  //  {}", format_size(file.info.size), resolution),
        FontId::proportional(11.0),
        fx::fade(MUTED, fade),
    );
    if cached_hard_link_flag(&file.info.path) {
        painter.text(
            pos2(text_x, rect.top() + 67.0),
            Align2::LEFT_TOP,
            "[ЖЁСТКАЯ ССЫЛКА]",
            FontId::proportional(9.0),
            fx::fade(ACCENT_BRIGHT, fade),
        );
    }
    if let Some(meta) = &file.meta {
        painter.text(
            pos2(
                text_x,
                rect.top()
                    + if cached_hard_link_flag(&file.info.path) {
                        81.0
                    } else {
                        67.0
                    },
            ),
            Align2::LEFT_TOP,
            format!(
                "{}  //  {}  //  {}",
                format_duration(meta.duration_sec),
                meta.codec,
                format_bitrate(meta.bitrate)
            ),
            FontId::proportional(10.5),
            fx::fade(MUTED, fade),
        );
    }
    // След клинка режется самой карточкой, а брызги рисуются painter'ом
    // области прокрутки: капли вылетают за границы строки, как настоящие.
    // Геометрия разреза берётся по полной высоте, чтобы не «плыть» при схлопывании.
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
