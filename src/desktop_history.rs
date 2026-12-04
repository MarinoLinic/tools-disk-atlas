use super::{AMBER, CANVAS, LINE, MUTED, SURFACE, TEAL, TEXT, bytes, group_count};
use crate::{
    history::{self, FolderChange, FolderComparison, History},
    workspace::Workspace,
};
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Utc};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, Sense, Shape,
    Stroke, pos2, vec2,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration as Wait, Instant};

const ROLLING_REFRESH: Wait = Wait::from_secs(600);
const PERIODS: [(&str, i64); 8] = [
    ("Last 24 hours", 1),
    ("Last 3 days", 3),
    ("Last 7 days", 7),
    ("Last 2 weeks", 14),
    ("Last 30 days", 30),
    ("Last 3 months", 90),
    ("Last 6 months", 180),
    ("Last year", 365),
];

struct Request<T> {
    cancel: Arc<AtomicBool>,
    response: mpsc::Receiver<anyhow::Result<T>>,
}

impl<T> Request<T> {
    fn result(&self) -> Option<anyhow::Result<T>> {
        match self.response.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("History worker ended early")))
            }
        }
    }
}

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) struct HistoryPage {
    pub(super) data: Option<History>,
    pub(super) range: (DateTime<Utc>, DateTime<Utc>),
    worker: Option<Request<History>>,
    initialized: bool,
    refresh_at: Option<Instant>,
    error: String,
    selection: Option<(DateTime<Utc>, DateTime<Utc>)>,
    drag: Option<DateTime<Utc>>,
    stack: bool,
    preset: Option<i64>,
    custom: bool,
    start_day: String,
    end_day: String,
    selected_folder: Option<String>,
    comparison_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    comparison_worker: Option<Request<FolderComparison>>,
    comparison: Option<anyhow::Result<FolderComparison>>,
    #[cfg(windows)]
    controls: Controls,
}

impl Default for HistoryPage {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            range: (now - Duration::days(1), now),
            data: None,
            worker: None,
            initialized: false,
            refresh_at: None,
            error: String::new(),
            selection: None,
            drag: None,
            stack: true,
            preset: Some(1),
            custom: false,
            start_day: String::new(),
            end_day: String::new(),
            selected_folder: None,
            comparison_range: None,
            comparison_worker: None,
            comparison: None,
            #[cfg(windows)]
            controls: Controls::default(),
        }
    }
}

impl HistoryPage {
    pub(super) fn open(
        &mut self,
        ui: &mut egui::Ui,
        workspace: Option<&Workspace>,
        read_only: bool,
    ) {
        if !self.initialized
            && self.data.is_none()
            && let Some(workspace) = workspace
        {
            self.load(ui.ctx(), workspace);
        }
        if let Some(result) = self.worker.as_ref().and_then(Request::result) {
            self.worker = None;
            match result {
                Ok(report) => self.data = Some(report),
                Err(error) => {
                    self.data = None;
                    self.error = format!("{error:#}");
                }
            }
        }
        if let Some(result) = self.comparison_worker.as_ref().and_then(Request::result) {
            self.comparison_worker = None;
            self.comparison = Some(result);
        }
        let height = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("history-page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let top = ui.next_widget_position().y;
                #[cfg(windows)]
                if !read_only && let Some(workspace) = workspace {
                    self.controls.show(ui, workspace, &mut self.error);
                }
                let _ = read_only;
                self.draw(ui, workspace, height - (ui.next_widget_position().y - top));
            });
        if let Some(workspace) = workspace
            && let Some((days, delay)) = self.rolling_refresh(Instant::now())
        {
            if delay.is_zero() {
                let now = Utc::now();
                self.range = (now - Duration::days(days), now);
                self.load(ui.ctx(), workspace);
            } else {
                ui.ctx().request_repaint_after(delay);
            }
        }
    }

    fn rolling_refresh(&self, now: Instant) -> Option<(i64, Wait)> {
        let days = self.preset.filter(|&days| days >= 30)?;
        if self.worker.is_some() || self.custom || self.selection.is_some() || self.drag.is_some() {
            return None;
        }
        Some((days, self.refresh_at?.saturating_duration_since(now)))
    }

    fn load(&mut self, ctx: &egui::Context, workspace: &Workspace) {
        let path = workspace.history_path();
        let ctx = ctx.clone();
        let (from, to) = self.range;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let (tx, response) = mpsc::channel();
        self.worker = Some(Request { cancel, response });
        self.initialized = true;
        self.refresh_at = Some(Instant::now() + ROLLING_REFRESH);
        #[cfg(windows)]
        {
            self.controls.checking = false;
        }
        self.error.clear();
        self.selection = None;
        self.drag = None;
        self.comparison_range = None;
        self.comparison_worker = None;
        self.comparison = None;
        std::thread::spawn(move || {
            let _ = tx.send(history::read(&path, from, to, &stop));
            ctx.request_repaint();
        });
    }

    fn update_comparison(&mut self, ctx: &egui::Context, workspace: Option<&Workspace>) {
        if self.drag.is_some() || self.selection == self.comparison_range {
            return;
        }
        self.comparison_range = self.selection;
        self.comparison_worker = None;
        self.comparison = None;
        let (Some((from, to)), Some(workspace)) = (self.selection, workspace) else {
            return;
        };
        let ctx = ctx.clone();
        let path = workspace.history_path();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let (tx, response) = mpsc::channel();
        self.comparison_worker = Some(Request { cancel, response });
        std::thread::spawn(move || {
            let _ = tx.send(history::compare_folders(&path, from, to, &stop));
            ctx.request_repaint();
        });
    }

    fn draw(&mut self, ui: &mut egui::Ui, workspace: Option<&Workspace>, height: f32) {
        let top = ui.next_widget_position().y;
        ui.spacing_mut().item_spacing.y = 6.;
        let mut new_range = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Space history").strong().size(22.));
            ui.add_space(8.);
            let period = PERIODS
                .iter()
                .find(|(_, days)| self.preset == Some(*days))
                .map_or("Custom range", |(label, _)| *label);
            egui::ComboBox::from_id_salt("history-period")
                .selected_text(period)
                .width(132.)
                .show_ui(ui, |ui| {
                    for (label, days) in PERIODS {
                        if ui
                            .selectable_label(self.preset == Some(days), label)
                            .clicked()
                        {
                            self.preset = Some(days);
                            self.custom = false;
                            let now = Utc::now();
                            new_range = Some((now - Duration::days(days), now));
                        }
                    }
                });
            if ui.selectable_label(self.custom, "Date range").clicked() {
                self.custom = !self.custom;
                if self.custom {
                    self.start_day = self.range.0.with_timezone(&Local).date_naive().to_string();
                    self.end_day = self.range.1.with_timezone(&Local).date_naive().to_string();
                }
            }
            if ui
                .add_enabled(
                    workspace.is_some() && self.worker.is_none(),
                    egui::Button::new("Refresh"),
                )
                .clicked()
            {
                new_range = Some(self.preset.map_or(self.range, |days| {
                    let now = Utc::now();
                    (now - Duration::days(days), now)
                }));
            }
            if self.custom {
                ui.label("From");
                ui.add(
                    egui::TextEdit::singleline(&mut self.start_day)
                        .desired_width(102.)
                        .hint_text("YYYY-MM-DD"),
                );
                ui.label("Through");
                ui.add(
                    egui::TextEdit::singleline(&mut self.end_day)
                        .desired_width(102.)
                        .hint_text("YYYY-MM-DD"),
                );
                if ui.button("Apply dates").clicked() {
                    match dates(&self.start_day, &self.end_day) {
                        Ok(range) => {
                            self.preset = None;
                            new_range = Some(range);
                        }
                        Err(error) => self.error = error.to_string(),
                    }
                }
            }
        });
        if let Some(range) = new_range
            && let Some(workspace) = workspace
        {
            self.range = range;
            self.load(ui.ctx(), workspace);
        }
        if !self.error.is_empty() {
            ui.label(RichText::new(&self.error).color(AMBER));
        }
        if self.worker.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Reading saved measurements…").color(MUTED));
            });
            return;
        }
        let Some(data) = &self.data else {
            if self.error.is_empty() {
                ui.label(
                    RichText::new("Choose a Disk Atlas workspace to open its history.")
                        .color(MUTED),
                );
            }
            return;
        };
        if data.sample_count == 0 && data.folder_changes.is_empty() {
            ui.label(RichText::new("There are no saved measurements in this range.").color(MUTED));
            return;
        }
        if data.incomplete_lines != 0 || data.limited {
            ui.label(
                RichText::new(format!(
                    "{} unreadable records{}",
                    group_count(data.incomplete_lines as u64),
                    if data.limited {
                        " · Reading limits reached"
                    } else {
                        ""
                    }
                ))
                .color(AMBER),
            );
        }
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1., LINE))
            .corner_radius(7)
            .inner_margin(Margin::symmetric(14, 11))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if let Some(last) = data.points.last() {
                        chart_legend(ui, TEAL, format!("Free space {}", bytes(Some(last.free))));
                        chart_legend(ui, AMBER, format!("Page file {}", bytes(last.pagefile)));
                        ui.label(
                            RichText::new(format!(
                                "Available RAM {}",
                                bytes(Some(last.available_memory))
                            ))
                            .color(MUTED),
                        );
                    } else {
                        chart_legend(ui, TEAL, "Free space".into());
                        chart_legend(ui, AMBER, "Page file".into());
                    }
                    ui.separator();
                    ui.checkbox(&mut self.stack, "Stack page file");
                });
                let h = ((height - 155.) * 0.41).clamp(116., 250.);
                chart(
                    ui,
                    data,
                    self.range,
                    self.stack,
                    h,
                    &mut self.drag,
                    &mut self.selection,
                );
            });
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Folder changes").strong().size(17.));
            if let Some((from, to)) = self.selection {
                ui.label(RichText::new(format!("{} to {}", local(from), local(to))).color(MUTED));
                if ui
                    .add_enabled(workspace.is_some(), egui::Button::new("Zoom to selection"))
                    .clicked()
                {
                    new_range = Some((from, to));
                }
                if ui.button("Clear selection").clicked() {
                    self.selection = None;
                }
            } else {
                ui.label(
                    RichText::new("Drag across the chart to compare an interval.").color(MUTED),
                );
            }
        });
        if let Some(range) = new_range
            && let Some(workspace) = workspace
            && range != self.range
        {
            self.range = range;
            self.preset = None;
            self.load(ui.ctx(), workspace);
            return;
        }
        self.update_comparison(ui.ctx(), workspace);
        self.folder_changes(
            ui,
            (height - (ui.next_widget_position().y - top) - 40.).max(172.),
        );
    }

    fn folder_changes(&mut self, ui: &mut egui::Ui, height: f32) {
        let Some(data) = &self.data else {
            return;
        };
        if self.drag.is_some() {
            ui.label(RichText::new("Release to compare folder measurements.").color(MUTED));
            return;
        }
        if self.comparison_worker.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading folder measurements for this interval…");
            });
            return;
        }
        let (changes, measurements) = match &self.comparison {
            None => (&data.folder_changes, data.folder_measurements),
            Some(Ok(report)) => {
                if report.incomplete_lines > 0 || report.limited {
                    ui.colored_label(
                        AMBER,
                        format!(
                            "{} unreadable folder records{}",
                            group_count(report.incomplete_lines as u64),
                            if report.limited {
                                " · Reading limits reached"
                            } else {
                                ""
                            },
                        ),
                    );
                }
                (&report.changes, report.measurements)
            }
            Some(Err(error)) => {
                ui.colored_label(AMBER, format!("Folder comparison unavailable: {error:#}"));
                return;
            }
        };
        let (from, to) = self.selection.unwrap_or(self.range);
        range_summary(ui, data, from, to);
        if changes.is_empty() {
            ui.label(
                RichText::new(
                    "No same-partition folder measurements can be compared in this range.",
                )
                .color(MUTED),
            );
            return;
        }
        let mut selected = self
            .selected_folder
            .as_ref()
            .and_then(|path| changes.iter().position(|row| row.path == *path))
            .unwrap_or(0);
        let width = ui.available_width() - ui.spacing().item_spacing.x;
        let list_width = (width * 0.61).min(width - 260.);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                vec2(list_width, height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(list_width);
                    folder_table(ui, changes, &mut selected, height);
                },
            );
            ui.allocate_ui_with_layout(
                vec2(width - list_width, height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(width - list_width);
                    folder_detail(ui, &changes[selected], height);
                },
            );
        });
        if self.selected_folder.as_ref() != Some(&changes[selected].path) {
            self.selected_folder = Some(changes[selected].path.clone());
        }
        ui.label(
            RichText::new(format!(
                "{} volume samples · {} folder measurements · {} comparable groups",
                group_count(data.sample_count as u64),
                group_count(measurements as u64),
                group_count(changes.len() as u64),
            ))
            .color(MUTED)
            .size(12.),
        );
        if let Some(status) = &data.collector {
            let state = if status.state == "Running"
                && Utc::now() - status.at_utc > Duration::minutes(15)
            {
                "Last reported running"
            } else {
                &status.state
            };
            ui.label(
                RichText::new(format!("Collector: {state} · {}", local(status.at_utc)))
                    .color(MUTED)
                    .size(12.),
            );
            if let Some(error) = &status.error {
                ui.colored_label(AMBER, error);
            }
        }
    }
}

fn range_summary(ui: &mut egui::Ui, data: &History, from: DateTime<Utc>, to: DateTime<Utc>) {
    let start = data.points.partition_point(|point| point.at_utc < from);
    let end = data.points.partition_point(|point| point.at_utc <= to);
    let text = if end.saturating_sub(start) >= 2 {
        let (first, last) = (&data.points[start], &data.points[end - 1]);
        let mut text = format!("Free space {}", delta(last.free, first.free));
        if let (Some(before), Some(after)) = (first.pagefile, last.pagefile) {
            let first_used = first
                .total
                .saturating_sub(first.free)
                .saturating_sub(before);
            let last_used = last.total.saturating_sub(last.free).saturating_sub(after);
            text.push_str(&format!(
                "  ·  Page file {}  ·  Other used {}",
                delta(after, before),
                delta(last_used, first_used)
            ));
        }
        text
    } else {
        "Volume change requires two plotted samples.".into()
    };
    ui.label(RichText::new(text).color(MUTED).size(13.));
}

fn folder_table(ui: &mut egui::Ui, rows: &[FolderChange], selected: &mut usize, height: f32) {
    let header_height = 30.;
    let (header, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), header_height), Sense::hover());
    ui.painter().rect_filled(header, 4., SURFACE);
    paint_folder_row(
        ui,
        header,
        "Folder / other content",
        "Change",
        "Coverage",
        MUTED,
    );
    ui.spacing_mut().item_spacing.y = 3.;
    egui::ScrollArea::vertical()
        .id_salt("history-folders")
        .max_height(height - header_height - ui.spacing().item_spacing.y)
        .auto_shrink([false, false])
        .show_rows(ui, 30., rows.len(), |ui, range| {
            for i in range {
                let row = &rows[i];
                let (rect, hit) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 30.), Sense::click());
                if hit.clicked() {
                    *selected = i;
                }
                let fill = if *selected == i {
                    Color32::from_rgb(33, 65, 66)
                } else {
                    SURFACE
                };
                if *selected == i || hit.hovered() || i % 2 == 0 {
                    ui.painter().rect_filled(rect, 4., fill);
                }
                if hit.has_focus() {
                    ui.painter().rect_stroke(
                        rect,
                        4.,
                        Stroke::new(1., TEAL),
                        egui::StrokeKind::Inside,
                    );
                }
                let coverage = if row.before.errors > 0 || row.after.errors > 0 {
                    "Partial"
                } else if row.starts_late {
                    "Later baseline"
                } else {
                    "Measured"
                };
                paint_folder_row(
                    ui,
                    rect,
                    &row.path,
                    &delta(row.after.allocated, row.before.allocated),
                    coverage,
                    change_color(row),
                );
                hit.on_hover_text(&row.path);
            }
        });
}

fn paint_folder_row(
    ui: &egui::Ui,
    rect: Rect,
    path: &str,
    change: &str,
    coverage: &str,
    color: Color32,
) {
    let path_width = rect.width() - 188.;
    let painter = ui.painter_at(rect);
    let font = FontId::proportional(13.);
    let shortened = painter
        .layout_no_wrap(path.to_owned(), font.clone(), TEXT)
        .size()
        .x
        > path_width;
    let value = if shortened {
        format!("… / {}", crate::review::name(path))
    } else {
        path.to_owned()
    };
    let mut path = egui::text::LayoutJob::simple_singleline(value, font, TEXT);
    path.wrap = egui::text::TextWrapping::truncate_at_width(path_width.max(40.));
    let path = painter.layout_job(path);
    painter.galley(
        pos2(rect.left() + 8., rect.center().y - path.size().y / 2.),
        path,
        TEXT,
    );
    painter.text(
        pos2(rect.right() - 104., rect.center().y),
        Align2::RIGHT_CENTER,
        change,
        FontId::proportional(13.),
        color,
    );
    painter.text(
        pos2(rect.right() - 94., rect.center().y),
        Align2::LEFT_CENTER,
        coverage,
        FontId::proportional(12.),
        MUTED,
    );
}

fn change_color(row: &FolderChange) -> Color32 {
    match row.delta_bytes.cmp(&0) {
        std::cmp::Ordering::Greater => AMBER,
        std::cmp::Ordering::Less => TEAL,
        std::cmp::Ordering::Equal => MUTED,
    }
}

fn folder_detail(ui: &mut egui::Ui, row: &FolderChange, height: f32) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1., LINE))
        .corner_radius(6)
        .inner_margin(Margin::same(11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_salt(("history-folder-detail", &row.path))
                .max_height(height - 24.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.label(RichText::new(&row.path).strong().size(15.));
                    ui.label(
                        RichText::new(delta(row.after.allocated, row.before.allocated))
                            .color(change_color(row))
                            .strong()
                            .size(16.),
                    );
                    ui.spacing_mut().item_spacing.y = 5.;
                    ui.label(format!(
                        "Before  {}  ·  {}",
                        bytes(Some(row.before.allocated)),
                        local(row.before.at_utc)
                    ));
                    ui.label(format!(
                        "After     {}  ·  {}",
                        bytes(Some(row.after.allocated)),
                        local(row.after.at_utc)
                    ));
                    let exclusions = row.before.errors.saturating_add(row.after.errors);
                    ui.label(
                        RichText::new(format!("{} recorded exclusions", group_count(exclusions)))
                            .color(if exclusions > 0 { AMBER } else { MUTED }),
                    );
                    if row.starts_late {
                        ui.colored_label(
                            AMBER,
                            "The baseline measurement starts after the interval begins.",
                        );
                    }
                    ui.add_space(4.);
                    if ui.button("Copy path").clicked() {
                        ui.ctx().copy_text(row.path.clone());
                    }
                    if !row.after.largest.is_empty() {
                        ui.separator();
                        ui.label(RichText::new("Largest files in the later measurement").strong());
                        for file in &row.after.largest {
                            ui.label(format!(
                                "{}  ·  {}",
                                bytes(file.allocation_known.then_some(file.allocated)),
                                crate::review::name(&file.path)
                            ))
                            .on_hover_text(&file.path);
                        }
                    }
                });
        });
}
fn chart_legend(ui: &mut egui::Ui, color: Color32, label: String) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.;
        let (mark, _) = ui.allocate_exact_size(vec2(12., 3.), Sense::hover());
        ui.painter().rect_filled(mark, 1., color);
        ui.label(RichText::new(label).color(color));
    });
}

fn chart(
    ui: &mut egui::Ui,
    data: &History,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    stack: bool,
    height: f32,
    dragging: &mut Option<DateTime<Utc>>,
    selection: &mut Option<(DateTime<Utc>, DateTime<Utc>)>,
) {
    let (bounds, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::drag());
    let bounds = bounds.shrink2(vec2(1., 4.));
    let plot = Rect::from_min_max(bounds.min + vec2(64., 8.), bounds.max - vec2(12., 23.));
    let painter = ui.painter_at(bounds);
    painter.rect_filled(plot, 4., CANVAS);
    let (mut min, mut max) = (u64::MAX, 0u64);
    for point in &data.points {
        min = min.min(point.free);
        max = max.max(point.free);
        if let Some(page) = point.pagefile {
            let value = if stack {
                point.free.saturating_add(page)
            } else {
                page
            };
            min = min.min(value);
            max = max.max(value);
        }
    }
    if data.points.is_empty() {
        min = 0;
    }
    let len = max.saturating_sub(min).max(1) as f64;
    let millis = (to - from).num_milliseconds().max(1);
    let x = |t: DateTime<Utc>| {
        plot.left() + plot.width() * ((t - from).num_milliseconds() as f64 / millis as f64) as f32
    };
    let at = |x: f32| {
        from + Duration::milliseconds(
            f64::from(((x - plot.left()) / plot.width()).clamp(0., 1.)).mul_add(millis as f64, 0.)
                as i64,
        )
    };
    let y = |v: u64| plot.bottom() - plot.height() * ((v.saturating_sub(min)) as f64 / len) as f32;
    for i in 0..=3 {
        let v = min.saturating_add((len * f64::from(i) / 3.) as u64);
        let height = y(v);
        painter.hline(plot.x_range(), height, Stroke::new(1., LINE));
        painter.text(
            pos2(plot.left() - 8., height),
            Align2::RIGHT_CENTER,
            bytes(Some(v)),
            FontId::proportional(10.),
            MUTED,
        );
    }
    let chart_painter = painter.with_clip_rect(plot);
    for gap in &data.gaps {
        let area = Rect::from_min_max(
            pos2(x(gap.start), plot.top()),
            pos2(x(gap.end), plot.bottom()),
        )
        .intersect(plot);
        chart_painter.rect_filled(area, 0., Color32::from_rgb(47, 54, 63));
        if area.width() >= 95. {
            chart_painter.text(
                area.min + vec2(6., 6.),
                Align2::LEFT_TOP,
                gap.label,
                FontId::proportional(11.),
                MUTED,
            );
        }
    }
    for (field, color) in [(false, TEAL), (true, AMBER)] {
        let mut line = Vec::new();
        let mut gap = 0;
        for point in &data.points {
            let mut split = false;
            while gap < data.gaps.len() && data.gaps[gap].end <= point.at_utc {
                split = true;
                gap += 1;
            }
            let value = if field {
                point.pagefile.map(|p| {
                    if stack {
                        p.saturating_add(point.free)
                    } else {
                        p
                    }
                })
            } else {
                Some(point.free)
            };
            if (split || value.is_none()) && line.len() > 1 {
                chart_painter.add(Shape::line(
                    std::mem::take(&mut line),
                    Stroke::new(1.8, color),
                ));
            } else if split || value.is_none() {
                line.clear();
            }
            if let Some(value) = value {
                line.push(pos2(x(point.at_utc), y(value)));
            }
        }
        if line.len() > 1 {
            chart_painter.add(Shape::line(line, Stroke::new(1.8, color)));
        } else if let Some(point) = line.first() {
            chart_painter.circle_filled(*point, 3., color);
        }
    }
    if let Some(cursor) = response.interact_pointer_pos() {
        if response.drag_started() {
            let origin = cursor.x - response.drag_delta().x;
            *dragging = Some(at(origin));
        }
        if let Some(start) = *dragging
            && (response.dragged() || response.drag_stopped())
        {
            let current = at(cursor.x);
            if (current - start).num_seconds().abs() >= 30 {
                *selection = Some((start.min(current), start.max(current)));
            }
        }
    }
    if response.drag_stopped() {
        *dragging = None;
    }
    if let Some((start, end)) = *selection {
        chart_painter.rect_filled(
            Rect::from_min_max(pos2(x(start), plot.top()), pos2(x(end), plot.bottom())),
            0.,
            TEAL.gamma_multiply(0.22),
        );
    }
    if let Some(pos) = response.hover_pos().filter(|pos| plot.contains(*pos)) {
        let hover = at(pos.x);
        let index = data.points.partition_point(|point| point.at_utc < hover);
        let nearest = data
            .points
            .get(index)
            .into_iter()
            .chain(index.checked_sub(1).and_then(|i| data.points.get(i)))
            .min_by_key(|p| (p.at_utc - hover).num_milliseconds().abs());
        let tip = if let Some(gap) = data
            .gaps
            .iter()
            .find(|g| (g.start..=g.end).contains(&hover))
        {
            Some(format!(
                "{} · {} to {}",
                gap.label,
                local(gap.start),
                local(gap.end)
            ))
        } else {
            nearest.map(|p| {
                format!(
                    "{} · Free {} · Page file {}",
                    local(p.at_utc),
                    bytes(Some(p.free)),
                    bytes(p.pagefile)
                )
            })
        };
        chart_painter.vline(pos.x, plot.y_range(), Stroke::new(1., MUTED));
        if let Some(caption) = tip {
            response.on_hover_text_at_pointer(caption);
        }
    }
    painter.text(
        pos2(plot.left(), bounds.bottom() - 4.),
        Align2::LEFT_BOTTOM,
        local(from),
        FontId::proportional(11.),
        MUTED,
    );
    painter.text(
        pos2(plot.right(), bounds.bottom() - 4.),
        Align2::RIGHT_BOTTOM,
        local(to),
        FontId::proportional(11.),
        MUTED,
    );
}

fn dates(start: &str, end: &str) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    use anyhow::{Context, ensure};
    let parse =
        |text| NaiveDate::parse_from_str(text, "%Y-%m-%d").context("Enter dates as YYYY-MM-DD");
    let start = parse(start)?;
    let end = parse(end)?;
    let end = end.succ_opt().context("Choose an earlier end date")?;
    ensure!(
        start < end && (end - start).num_days() <= 367,
        "Choose a span up to one year"
    );
    let local_start = |date: NaiveDate| {
        Local
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|dt| dt.with_timezone(&Utc))
            .context("Could not convert the selected local date")
    };
    Ok((
        local_start(start)?,
        local_start(end)? - Duration::milliseconds(1),
    ))
}

pub(super) fn local(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%b %-d %H:%M")
        .to_string()
}

fn delta(after: u64, before: u64) -> String {
    let size = bytes(Some(after.abs_diff(before)));
    if after > before {
        format!("+{size}")
    } else if after < before {
        format!("−{size}")
    } else {
        size
    }
}

#[cfg(windows)]
#[derive(Default)]
struct Controls {
    checking: bool,
    online: bool,
    sign_in: bool,
    worker: Option<mpsc::Receiver<anyhow::Result<()>>>,
}

#[cfg(windows)]
impl Controls {
    fn show(&mut self, ui: &mut egui::Ui, workspace: &Workspace, message: &mut String) {
        use crate::history_windows as service;
        let executable = match std::env::current_exe() {
            Ok(path)
                if workspace.installed_executable().is_ok_and(|installed| {
                    path.to_string_lossy()
                        .eq_ignore_ascii_case(&installed.to_string_lossy())
                }) =>
            {
                path
            }
            _ => return,
        };
        if let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(result) => {
                    self.worker = None;
                    self.checking = false;
                    if let Err(error) = result {
                        *message = format!("{error:#}");
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.checking = false;
                    *message = "The collector control worker ended early.".into();
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if !self.checking {
            self.online = service::running(&workspace.history_path());
            self.sign_in = service::starts_with_windows();
            self.checking = true;
        }
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(self.worker.is_none(), |ui| {
                if self.online {
                    if ui.button("Stop tracking").clicked() {
                        action = Some(false);
                    }
                } else if ui.button("Start tracking").clicked() {
                    action = Some(true);
                }
                if ui
                    .checkbox(&mut self.sign_in, "Start with Windows")
                    .changed()
                {
                    if let Err(error) = service::set_startup(self.sign_in, &executable) {
                        *message = format!("{error:#}");
                        self.checking = false;
                    }
                }
            });
            if self.worker.is_some() {
                ui.spinner();
            }
        });
        if let Some(enable) = action {
            let workspace = workspace.clone();
            let ctx = ui.ctx().clone();
            let (sender, receiver) = mpsc::channel();
            self.worker = Some(receiver);
            std::thread::spawn(move || {
                let result = if enable {
                    service::enable(&workspace, &executable)
                } else {
                    service::disable(&workspace)
                        .and_then(|()| service::set_startup(false, &executable))
                };
                if result.is_ok() {
                    // Let the named process claim or release its workspace before refreshing buttons.
                    for _ in 0..30 {
                        if service::running(&workspace.history_path()) == enable {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
                let _ = sender.send(result);
                ctx.request_repaint();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_history_refresh_obeys_range_and_does_not_interrupt_selection() {
        let start = Instant::now();
        let mut history = HistoryPage {
            preset: Some(30),
            refresh_at: Some(start + ROLLING_REFRESH),
            ..HistoryPage::default()
        };
        assert_eq!(history.rolling_refresh(start), Some((30, ROLLING_REFRESH)));
        assert_eq!(
            history.rolling_refresh(start + ROLLING_REFRESH),
            Some((30, Wait::ZERO))
        );
        history.selection = Some(history.range);
        assert!(history.rolling_refresh(start).is_none());
        history.selection = None;
        history.preset = None;
        assert!(history.rolling_refresh(start).is_none());
        history.preset = Some(14);
        assert!(history.rolling_refresh(start).is_none());
    }
}
