use super::*;

impl PictureMobverApp {
    pub fn gallery_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.gallery.drain(ctx) {
            self.save_settings();
        }
        self.gallery.queue_running = self.downloads.running;
        if self.gallery.selected.is_some() {
            self.gallery.ensure_preview(ctx);
        }
        if self.downloads.running {
            let completed_before = self.downloads.items.iter()
                .filter(|item| item.status == GalleryDownloadStatus::Completed)
                .count();
            self.downloads.drain_events();
            let completed_after = self.downloads.items.iter()
                .filter(|item| item.status == GalleryDownloadStatus::Completed)
                .count();
            if completed_after > completed_before {
                self.gallery.refresh_local_index();
            }
        }

        egui::TopBottomPanel::top("gallery_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 255, 255))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PICTUREMOBVER · GALLERY BROWSER")
                                .size(17.0)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(
                                self.gallery
                                    .destination
                                    .as_ref()
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|| "No download destination".into()),
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Settings").clicked() {
                            self.settings_open = true;
                        }
                        if ui.button("Choose destination").clicked() {
                            if let Some(path) =
                                util::pick_folder("Choose gallery download folder")
                            {
                                self.gallery.set_destination(path);
                                self.save_settings();
                            }
                        }
                        if ui.button("Open destination").clicked() {
                            if let Some(path) = &self.gallery.destination {
                                util::open_in_file_manager(path);
                            }
                        }
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("SOURCES")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let providers: Vec<(String, String)> = self
                        .gallery
                        .providers
                        .providers()
                        .iter()
                        .map(|provider| {
                            (
                                provider.source_id().to_string(),
                                provider.display_name().to_string(),
                            )
                        })
                        .collect();
                    let mut changed = false;
                    for (source_id, name) in providers {
                        let mut selected = self.gallery.selected_sources.contains(&source_id);
                        if ui.checkbox(&mut selected, name).changed() {
                            changed = true;
                            if selected {
                                self.gallery.selected_sources.insert(source_id);
                            } else {
                                self.gallery.selected_sources.remove(&source_id);
                            }
                        }
                    }
                    if changed {
                        self.save_settings();
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Query");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.advanced_query)
                            .hint_text("optional extra search terms")
                            .desired_width(260.0),
                    );
                    ui.label("Page size");
                    ui.add(
                        egui::DragValue::new(&mut self.gallery.page_size).range(12..=200),
                    );
                    let can_search = !self.gallery.searching && !self.gallery.download_all.running;
                    if ui
                        .add_enabled(can_search, egui::Button::new("Search"))
                        .clicked()
                    {
                        self.gallery.start_search();
                    }
                    if ui
                        .add_enabled(
                            self.gallery.searching,
                            egui::Button::new("Stop search"),
                        )
                        .clicked()
                    {
                        self.gallery.stop_search();
                    }
                    if self.gallery.searching {
                        ui.spinner();
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("INCLUDE TAGS")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.include_input)
                            .hint_text("add tag")
                            .desired_width(160.0),
                    );
                    if response.changed() {
                        self.gallery.request_suggestions(false);
                    }
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        let tag = self.gallery.include_input.clone();
                        self.gallery.add_tag(&tag, false);
                    }
                    if ui.button("Add").clicked() {
                        let tag = self.gallery.include_input.clone();
                        self.gallery.add_tag(&tag, false);
                    }
                    ui.separator();
                    ui.label(
                        RichText::new("EXCLUDE TAGS")
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.gallery.exclude_input)
                            .hint_text("add excluded tag")
                            .desired_width(160.0),
                    );
                    if response.changed() {
                        self.gallery.request_suggestions(true);
                    }
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        let tag = self.gallery.exclude_input.clone();
                        self.gallery.add_tag(&tag, true);
                    }
                    if ui.button("Add").clicked() {
                        let tag = self.gallery.exclude_input.clone();
                        self.gallery.add_tag(&tag, true);
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    let include_tags = self.gallery.include_tags.clone();
                    for tag in include_tags {
                        if ui
                            .small_button(format!("{tag} ×"))
                            .on_hover_text("Remove included tag")
                            .clicked()
                        {
                            self.gallery.remove_tag(&tag, false);
                        }
                    }
                    if !self.gallery.exclude_tags.is_empty() {
                        ui.separator();
                    }
                    let exclude_tags = self.gallery.exclude_tags.clone();
                    for tag in exclude_tags {
                        if ui
                            .small_button(
                                RichText::new(format!("-{tag} ×"))
                                    .color(Color32::from_rgb(170, 40, 40)),
                            )
                            .on_hover_text("Remove excluded tag")
                            .clicked()
                        {
                            self.gallery.remove_tag(&tag, true);
                        }
                    }
                });

                if !self.gallery.include_suggestions.is_empty()
                    || !self.gallery.exclude_suggestions.is_empty()
                {
                    ui.horizontal_wrapped(|ui| {
                        let include = self.gallery.include_suggestions.clone();
                        let exclude = self.gallery.exclude_suggestions.clone();
                        for tag in include {
                            if ui.small_button(&tag).clicked() {
                                self.gallery.add_tag(&tag, false);
                            }
                        }
                        for tag in exclude {
                            if ui
                                .small_button(RichText::new(&tag).weak())
                                .clicked()
                            {
                                self.gallery.add_tag(&tag, true);
                            }
                        }
                    });
                }

                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&self.gallery.search_status)
                            .size(11.0)
                            .color(Color32::from_rgb(65, 65, 65)),
                    );
                    ui.separator();
                    let stats: Vec<(String, SourceStat)> = self
                        .gallery
                        .source_stats
                        .iter()
                        .map(|(source, stat)| (source.clone(), stat.clone()))
                        .collect();
                    for (source, stat) in stats {
                        let mut text = format!(
                            "{source}: {} posts · {} pages",
                            stat.posts, stat.pages
                        );
                        if let Some(total) = stat.total_count {
                            text.push_str(&format!(" · total {total}"));
                        }
                        if let Some(total_pages) = stat.total_pages {
                            text.push_str(&format!(" · {total_pages} pages"));
                        }
                        if stat.finished {
                            text.push_str(" · done");
                        }
                        if let Some(error) = &stat.error {
                            text.push_str(&format!(" · {error}"));
                        }
                        ui.label(
                            RichText::new(text)
                                .size(10.0)
                                .color(if stat.error.is_some() {
                                    Color32::from_rgb(170, 40, 40)
                                } else {
                                    Color32::from_rgb(82, 82, 82)
                                }),
                        );
                    }
                    // C# distinguishes exact source totals from estimates when it
                    // combines them; mirror that summary here.
                    let stat_values: Vec<(Option<i64>, bool)> = self
                        .gallery
                        .source_stats
                        .values()
                        .map(|stat| (stat.total_count, stat.is_total_count_exact))
                        .collect();
                    let stat_count = stat_values.len();
                    let known: Vec<(i64, bool)> = stat_values
                        .iter()
                        .filter_map(|(total, exact)| total.map(|total| (total, *exact)))
                        .collect();
                    let all_exact = stat_count > 0
                        && known.len() == stat_count
                        && known.iter().all(|(_, exact)| *exact);
                    let combined_total: i64 = known.iter().map(|(total, _)| *total).sum();
                    let count_summary = if all_exact {
                        format!("{combined_total} exact images across selected sources")
                    } else if !known.is_empty() {
                        "Some source totals are estimates or unavailable".to_string()
                    } else {
                        "Source totals unavailable".to_string()
                    };
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "{} posts shown · {}",
                            self.gallery.posts.len(),
                            count_summary
                        ))
                        .size(10.0)
                        .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let total_posts = self.gallery.posts.len();
                    if total_posts > 0 {
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "thumbnails {}/{}",
                                self.gallery.thumb_settled.len().min(total_posts),
                                total_posts
                            ))
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    }
                });
            });

        egui::TopBottomPanel::bottom("gallery_actions")
            .resizable(true)
            .default_height(150.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(10.0),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("DOWNLOAD QUEUE")
                            .strong()
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                    let (pending, downloading, completed, failed, unavailable) =
                        self.gallery.queue_status_counts;
                    ui.label(format!(
                        "{pending} pending · {downloading} downloading · {completed} completed · {failed} failed · {unavailable} unavailable"
                    ));
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            !self.gallery.searching && !self.gallery.download_all.running,
                            egui::Button::new("Download selected"),
                        )
                        .clicked()
                    {
                        self.gallery.enqueue_selected();
                    }
                    egui::ComboBox::from_id_salt("gallery-sequential-format")
                        .selected_text(format!("Sequential format: {}", self.viewer.output_format))
                        .show_ui(ui, |ui| {
                            for format in ["Original", "PNG", "JPEG", "WebP"] {
                                ui.selectable_value(&mut self.viewer.output_format, format.to_string(), format);
                            }
                        });
                    if ui
                        .add_enabled(
                            !self.gallery.searching && !self.gallery.posts.is_empty() && self.gallery.selected.is_some(),
                            egui::Button::new("Sequential loading from gallery"),
                        )
                        .clicked()
                    {
                        if self.gallery.destination.is_none() {
                            self.status = "Select a destination folder before sequential loading.".into();
                        } else if let Some(index) = self.gallery.selected {
                            self.viewer.open_gallery(&self.gallery, index, ctx);
                            self.viewer.start_sequential();
                        }
                    }
                    if ui
                        .add_enabled(
                            !self.gallery.searching && !self.gallery.download_all.running,
                            egui::Button::new("Download all results"),
                        )
                        .clicked()
                    {
                        self.gallery.enqueue_all();
                        // Match the C# gallery workflow: enqueue the visible results and start the queue.
                        self.start_gallery_downloads();
                    }
                    if ui
                        .add_enabled(self.downloads.running, egui::Button::new("Pause queue"))
                        .clicked()
                    {
                        self.downloads.pause();
                    }
                    if ui
                        .add_enabled(
                            !self.downloads.running
                                && !self.gallery.searching
                                && !self.gallery.download_all.running,
                            egui::Button::new("Resume queue"),
                        )
                        .clicked()
                    {
                        self.start_gallery_downloads();
                    }
                    if ui.button("Retry failed").clicked() {
                        self.downloads.retry_failed();
                        self.gallery.refresh_queue_status_counts();
                    }
                    if ui.button("Clear completed").clicked() {
                        self.downloads.clear_completed();
                        self.gallery.refresh_queue_status_counts();
                    }
                    if ui.button("Clear all").clicked() {
                        self.downloads.clear_all();
                        self.gallery.refresh_queue_status_counts();
                    }
                    ui.separator();
                    ui.label("Order");
                    let current = self.gallery.queue_order;
                    egui::ComboBox::from_id_salt("gallery_queue_order")
                        .selected_text(current.label())
                        .show_ui(ui, |ui| {
                            for order in GalleryDownloadOrder::ALL {
                                if ui
                                    .selectable_label(current == order, order.label())
                                    .clicked()
                                {
                                    self.gallery.set_queue_order(order);
                                }
                            }
                        });
                    ui.label(
                        RichText::new(&self.gallery.queue_status)
                            .size(10.0)
                            .color(Color32::from_rgb(82, 82, 82)),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Parallel queue slots");
                    if ui.add(
                        egui::Slider::new(&mut self.gallery.download_lanes, 1..=4)
                            .show_value(true),
                    ).changed() {
                        self.downloads.set_concurrency_limit(self.gallery.download_lanes);
                        self.save_settings();
                    }
                });
                for lane in self.downloads.lanes.clone() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&lane.title).size(9.0));
                        if lane.indeterminate {
                            ui.add(egui::ProgressBar::new(0.0).desired_height(6.0).animate(true));
                        } else {
                            ui.add(egui::ProgressBar::new(lane.progress).desired_height(6.0));
                        }
                    });
                }

                ui.collapsing("Download all pages / sources", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Lanes");
                        ui.add(
                            egui::Slider::new(&mut self.gallery.download_lanes, 1..=4)
                                .show_value(true),
                        );
                        ui.label("Start page");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_start_page)
                                .range(1..=100_000),
                        );
                        ui.label("Max images (0 = unlimited)");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_image_limit)
                                .range(0..=1_000_000),
                        );
                        ui.label("Max pages/source (0 = auto)");
                        ui.add(
                            egui::DragValue::new(&mut self.gallery.download_page_limit)
                                .range(0..=10_000),
                        );
                    });
                    ui.horizontal_wrapped(|ui| {
                        if self.gallery.download_all.running {
                            if ui.button("Pause Download all").clicked() {
                                self.gallery.download_all.pause();
                                self.save_settings();
                            }
                        } else {
                            let label = if self.gallery.download_session_active {
                                format!(
                                    "Resume download all · page {}",
                                    self.gallery.download_start_page
                                )
                            } else {
                                "Start Download all".to_string()
                            };
                            if ui
                                .add_enabled(
                                    !self.gallery.searching,
                                    egui::Button::new(label),
                                )
                                .clicked()
                            {
                                self.gallery.start_download_all();
                                self.save_settings();
                            }
                        }
                        if ui
                            .add_enabled(
                                self.gallery.download_all.running
                                    || self.gallery.download_session_active,
                                egui::Button::new("Stop Download all"),
                            )
                            .clicked()
                        {
                            self.gallery.stop_download_all();
                            self.save_settings();
                        }
                        ui.label(
                            RichText::new(&self.gallery.download_all.status)
                                .size(10.0)
                                .color(Color32::from_rgb(65, 65, 65)),
                        );
                    });
                    ui.add(
                        egui::ProgressBar::new(self.gallery.download_all.progress)
                            .desired_height(8.0)
                            .show_percentage(),
                    );
                    for lane in &self.gallery.download_all.lanes {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Lane {}", lane.number))
                                    .size(10.0)
                                    .color(lane.accent()),
                            );
                            if lane.indeterminate {
                                ui.add(
                                    egui::ProgressBar::new(0.0)
                                        .desired_height(6.0)
                                        .animate(true),
                                );
                            } else {
                                ui.add(
                                    egui::ProgressBar::new(lane.progress)
                                        .desired_height(6.0),
                                );
                            }
                            ui.label(
                                RichText::new(&lane.title)
                                    .size(9.0)
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                        });
                    }
                    if !self.gallery.download_all.failures.is_empty() {
                        egui::ScrollArea::vertical()
                            .max_height(60.0)
                            .show(ui, |ui| {
                                for failure in &self.gallery.download_all.failures {
                                    ui.label(
                                        RichText::new(failure)
                                            .size(9.0)
                                            .color(Color32::from_rgb(170, 40, 40)),
                                    );
                                }
                            });
                    }
                });
            });

        egui::SidePanel::right("gallery_preview")
            .resizable(true)
            .default_width(380.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(248, 248, 248))
                    .inner_margin(12.0),
            )
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let Some(post) = self
                            .gallery
                            .selected
                            .and_then(|index| self.gallery.posts.get(index))
                            .cloned()
                        else {
                            ui.label(
                                RichText::new("Select a result to preview it")
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                            return;
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} · Post #{}",
                                post.source_id, post.id
                            ))
                            .strong(),
                        );
                        let local = self.gallery.local_file_for(&post).cloned();
                        let mut details = format!(
                            "{} · {} · {}",
                            post.dimensions_text(),
                            post.file_extension.to_ascii_uppercase(),
                            post.file_size_text()
                        );
                        if let Some(local) = &local {
                            details.push_str(&format!(
                                " · local {}",
                                if local.is_sample { "sample" } else { "original" }
                            ));
                        }
                        ui.label(
                            RichText::new(details)
                                .size(10.0)
                                .color(Color32::from_rgb(65, 65, 65)),
                        );
                        if let Some(rating) = &post.rating {
                            ui.label(
                                RichText::new(format!("Rating: {rating}"))
                                    .size(10.0)
                                    .color(Color32::from_rgb(82, 82, 82)),
                            );
                        }
                        ui.add_space(6.0);

                        egui::Frame::new()
                            .fill(Color32::from_rgb(242, 242, 242))
                            .corner_radius(6.0)
                            .inner_margin(6.0)
                            .show(ui, |ui| {
                                ui.set_min_height(260.0);
                                ui.centered_and_justified(|ui| {
                                    if let Some(texture) = self.gallery.preview_texture.clone() {
                                        let size = texture.size_vec2();
                                        let available = ui.available_size();
                                        let scale = (available.x / size.x)
                                            .min(available.y / size.y)
                                            .min(1.0)
                                            .max(0.05);
                                        ui.add(
                                            egui::Image::new(&texture)
                                                .fit_to_exact_size(size * scale),
                                        );
                                    } else if let Some(error) = &self.gallery.preview_error {
                                        ui.label(
                                            RichText::new(error).color(Color32::from_rgb(
                                                240, 160, 160,
                                            )),
                                        );
                                    } else {
                                        ui.spinner();
                                    }
                                });
                            });

                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Open full size").clicked() {
                                if let Some(index) = self.gallery.selected {
                                    self.viewer.open_gallery(&self.gallery, index, ctx);
                                }
                            }
                            if ui.button("Download").clicked() {
                                let posts = vec![post.clone()];
                                self.gallery.enqueue(&posts);
                            }
                            if ui.button("Retouch local copy").clicked() {
                                if let Some(local) = &local {
                                    self.open_retouch(local.path.clone(), ctx);
                                } else {
                                    self.gallery.status =
                                        "Download the post before retouching.".into();
                                }
                            }
                            if let Some(local) = &local {
                                if ui.button("Show in folder").clicked() {
                                    util::open_in_file_manager(&local.path);
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("TAGS")
                                .size(10.0)
                                .color(Color32::from_rgb(82, 82, 82)),
                        );
                        let mut clicked_include = None;
                        let mut clicked_exclude = None;
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let mut seen = HashSet::new();
                                    for tag in &post.tags {
                                        if tag.trim().is_empty()
                                            || !seen.insert(tag.to_ascii_lowercase())
                                        {
                                            continue;
                                        }
                                        let included = self
                                            .gallery
                                            .include_tags
                                            .iter()
                                            .any(|value| value.eq_ignore_ascii_case(tag));
                                        let excluded = self
                                            .gallery
                                            .exclude_tags
                                            .iter()
                                            .any(|value| value.eq_ignore_ascii_case(tag));
                                        let label = if excluded {
                                            RichText::new(tag).color(Color32::from_rgb(
                                                240, 160, 160,
                                            ))
                                        } else if included {
                                            RichText::new(tag).color(Color32::from_rgb(
                                                120, 190, 255,
                                            ))
                                        } else {
                                            RichText::new(tag)
                                        };
                                        let response = ui.small_button(label);
                                        if response.clicked() {
                                            clicked_include = Some(tag.clone());
                                        }
                                        response.context_menu(|ui| {
                                            if ui.button("Include tag").clicked() {
                                                clicked_include = Some(tag.clone());
                                                ui.close();
                                            }
                                            if ui.button("Exclude tag").clicked() {
                                                clicked_exclude = Some(tag.clone());
                                                ui.close();
                                            }
                                        });
                                    }
                                });
                            });
                        if let Some(tag) = clicked_include {
                            self.gallery.add_tag(&tag, false);
                        }
                        if let Some(tag) = clicked_exclude {
                            self.gallery.add_tag(&tag, true);
                        }

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(&self.gallery.status)
                                .size(10.0)
                                .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(8.0))
            .show_inside(ui, |ui| {
                if self.gallery.posts.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new(if self.gallery.searching {
                                "Searching…"
                            } else {
                                "No results yet. Choose sources and press Search."
                            })
                            .color(Color32::from_rgb(82, 82, 82)),
                        );
                    });
                    return;
                }

                let available_width = ui.available_width().max(180.0);
                let cell_width = 170.0;
                let cell_height = 190.0;
                let columns = ((available_width + 8.0) / (cell_width + 8.0))
                    .floor()
                    .max(1.0) as usize;
                let total = self.gallery.posts.len();
                let rows = total.div_ceil(columns);
                let mut clicked: Option<(usize, bool)> = None;
                let mut opened: Option<usize> = None;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show_rows(ui, cell_height + 8.0, rows, |ui, row_range| {
                        for row in row_range {
                            ui.horizontal(|ui| {
                                for column in 0..columns {
                                    let index = row * columns + column;
                                    let Some(post) = self.gallery.posts.get(index).cloned() else {
                                        continue;
                                    };
                                    let key = format!("{}:{}", post.source_id, post.id);
                                    let selected = self.gallery.selected == Some(index);
                                    let multi = self.gallery.selected_posts.contains(&(
                                        post.source_id.clone(),
                                        post.id,
                                    ));
                                    let local = self.gallery.local_file_for(&post).cloned();
                                    self.gallery.ensure_thumbnail(&post);
                                    let texture =
                                        self.gallery.thumb_textures.get(&key).cloned();

                                    let response = ui
                                        .allocate_ui_with_layout(
                                            egui::vec2(cell_width, cell_height),
                                            egui::Layout::top_down(egui::Align::Center),
                                            |ui| {
                                                ui.set_width(cell_width);
                                                let image_response = if let Some(texture) =
                                                    texture
                                                {
                                                    ui.add(
                                                        egui::ImageButton::new(
                                                            egui::Image::new(&texture)
                                                                .fit_to_exact_size(egui::vec2(
                                                                    158.0, 140.0,
                                                                )),
                                                        )
                                                        .selected(selected || multi)
                                                        .frame(true),
                                                    )
                                                } else if let Some(error) =
                                                    self.gallery.thumb_errors.get(&key)
                                                {
                                                    ui.add_sized(
                                                        [158.0, 140.0],
                                                        egui::Label::new(
                                                            RichText::new("preview failed")
                                                                .size(10.0)
                                                                .color(Color32::from_rgb(
                                                                    240, 160, 160,
                                                                )),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(error)
                                                } else {
                                                    ui.add_sized(
                                                        [158.0, 140.0],
                                                        egui::Label::new(
                                                            RichText::new("loading…")
                                                                .size(10.0)
                                                                .color(Color32::from_rgb(
                                                                    114, 123, 138,
                                                                )),
                                                        ),
                                                    )
                                                };
                                                if local.is_some() {
                                                    let badge = egui::Rect::from_min_size(
                                                        image_response.rect.min + egui::vec2(6.0, 6.0),
                                                        egui::vec2(62.0, 18.0),
                                                    );
                                                    ui.painter().rect_filled(
                                                        badge,
                                                        4.0,
                                                        Color32::from_rgb(36, 74, 56),
                                                    );
                                                    ui.painter().text(
                                                        badge.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "DOWNLOADED",
                                                        egui::FontId::proportional(8.0),
                                                        Color32::from_rgb(210, 245, 220),
                                                    );
                                                }
                                                let caption = if local.is_some() {
                                                    RichText::new(format!(
                                                        "{} #{} · local",
                                                        post.source_id, post.id
                                                    ))
                                                    .size(9.0)
                                                    .color(Color32::from_rgb(30, 125, 55))
                                                } else {
                                                    RichText::new(format!(
                                                        "{} #{}",
                                                        post.source_id, post.id
                                                    ))
                                                    .size(9.0)
                                                    .color(Color32::from_rgb(65, 65, 65))
                                                };
                                                ui.label(caption);
                                                image_response
                                            },
                                        )
                                        .inner;
                                    let ctrl = ui.input(|input| input.modifiers.command);
                                    if response.clicked() {
                                        clicked = Some((index, ctrl));
                                    }
                                    if response.double_clicked() {
                                        opened = Some(index);
                                    }
                                    response.on_hover_text(post.display_title());
                                }
                            });
                        }
                    });

                if let Some((index, ctrl)) = clicked {
                    if let Some(post) = self.gallery.posts.get(index) {
                        let key = (post.source_id.clone(), post.id);
                        if ctrl {
                            if !self.gallery.selected_posts.remove(&key) {
                                self.gallery.selected_posts.insert(key);
                            }
                        } else {
                            self.gallery.selected = Some(index);
                        }
                    }
                }
                if let Some(index) = opened {
                    self.gallery.selected = Some(index);
                    self.viewer.open_gallery(&self.gallery, index, ctx);
                }
            });
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Copy)]
    enum MockKind {
        EmptyAfterFirstPage,
        GelbooruWindow,
        DuplicateAcrossPages,
    }

    struct MockProvider {
        kind: MockKind,
        source: &'static str,
        queries: Mutex<Vec<String>>,
    }

    fn post(id: i64) -> GalleryPost {
        GalleryPost {
            source_id: "mock".into(),
            id,
            preview_url: format!("https://example.test/{id}.jpg"),
            file_url: format!("https://example.test/{id}.jpg"),
            tags: vec!["test".into()],
            width: Some(100),
            height: Some(100),
            file_size: Some(1024),
            rating: Some("s".into()),
            file_extension: ".jpg".into(),
            sample_url: None,
            is_sample: false,
        }
    }

    fn empty_page(page: u32) -> GallerySearchPage {
        GallerySearchPage {
            posts: Vec::new(),
            page,
            has_more: false,
            total_count: None,
            is_total_count_exact: false,
            total_pages: None,
        }
    }

    impl MockProvider {
        fn new(kind: MockKind) -> Self {
            let source = match kind {
                MockKind::GelbooruWindow => "gelbooru",
                _ => "mock",
            };
            Self {
                kind,
                source,
                queries: Mutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<String> {
            self.queries.lock().unwrap().clone()
        }

        fn page(&self, request: &GallerySearchRequest) -> GallerySearchPage {
            self.queries.lock().unwrap().push(request.tags.clone());
            match self.kind {
                MockKind::EmptyAfterFirstPage => {
                    if request.page == 1 {
                        GallerySearchPage {
                            posts: vec![post(1)],
                            page: 1,
                            has_more: true,
                            total_count: None,
                            is_total_count_exact: false,
                            total_pages: None,
                        }
                    } else {
                        empty_page(request.page)
                    }
                }
                MockKind::GelbooruWindow => {
                    let has_id_term = request
                        .tags
                        .split_whitespace()
                        .any(|term| term.to_ascii_lowercase().starts_with("id:"));
                    if has_id_term || request.page > 42 {
                        empty_page(request.page)
                    } else {
                        let start = 100_000 - ((request.page as i64 - 1) * 200);
                        let posts = (0..200).map(|i| post(start - i)).collect();
                        GallerySearchPage {
                            posts,
                            page: request.page,
                            has_more: true,
                            total_count: None,
                            is_total_count_exact: false,
                            total_pages: None,
                        }
                    }
                }
                MockKind::DuplicateAcrossPages => match request.page {
                    1 => GallerySearchPage {
                        posts: vec![post(10), post(9)],
                        page: 1,
                        has_more: true,
                        total_count: None,
                        is_total_count_exact: false,
                        total_pages: None,
                    },
                    2 => GallerySearchPage {
                        posts: vec![post(9), post(8)],
                        page: 2,
                        has_more: true,
                        total_count: None,
                        is_total_count_exact: false,
                        total_pages: None,
                    },
                    _ => empty_page(request.page),
                },
            }
        }
    }

    impl GallerySourceProvider for MockProvider {
        fn source_id(&self) -> &str {
            self.source
        }

        fn display_name(&self) -> &str {
            "Mock"
        }

        fn search(&self, request: &GallerySearchRequest) -> Result<GallerySearchPage, String> {
            Ok(self.page(request))
        }

        fn suggest_tags(&self, _prefix: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        fn open_read(&self, _media_url: &str) -> Result<Vec<u8>, String> {
            Err("not supported".into())
        }

        fn download(
            &self,
            _post: &GalleryPost,
            _destination_directory: &std::path::Path,
        ) -> Result<PathBuf, String> {
            Err("not supported".into())
        }
    }

    fn run(mock: &MockProvider, query: &str) -> Vec<SearchEvent> {
        let (tx, rx) = unbounded();
        let cancel = AtomicBool::new(false);
        run_provider_search(mock, query, 200, &[], &tx, &cancel, mock.source_id());
        drop(tx);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn posts_in(events: &[SearchEvent]) -> Vec<GalleryPost> {
        events
            .iter()
            .filter_map(|event| match event {
                SearchEvent::Page { page, .. } => Some(page.posts.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn stops_at_the_first_empty_page() {
        let mock = MockProvider::new(MockKind::EmptyAfterFirstPage);
        let events = run(&mock, "test");
        let page_events = events
            .iter()
            .filter(|event| matches!(event, SearchEvent::Page { .. }))
            .count();
        assert_eq!(page_events, 2, "the empty page must stop the scan");
    }

    #[test]
    fn gelbooru_continues_by_id_after_the_search_window() {
        let mock = MockProvider::new(MockKind::GelbooruWindow);
        let events = run(&mock, "blue_sky");
        let queries = mock.queries();
        assert!(
            queries.iter().any(|query| query.contains("id:<")),
            "expected an ID continuation query, got {queries:?}"
        );
        assert!(
            queries[0].contains("sort:id:desc"),
            "the first window must be sorted by descending ID"
        );
        let posts = posts_in(&events);
        let unique: HashSet<i64> = posts.iter().map(|post| post.id).collect();
        assert_eq!(posts.len(), unique.len(), "posts must not be duplicated");
        assert_eq!(unique.len(), 42 * 200);
    }

    #[test]
    fn drops_repeated_post_ids() {
        let mock = MockProvider::new(MockKind::DuplicateAcrossPages);
        let events = run(&mock, "test");
        let posts = posts_in(&events);
        let unique: HashSet<i64> = posts.iter().map(|post| post.id).collect();
        assert_eq!(posts.len(), 3, "duplicate IDs should be dropped");
        assert_eq!(unique.len(), 3);
    }
}
