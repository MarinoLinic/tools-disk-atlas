use super::history_view::local;
use super::{AMBER, LINE, MUTED, SURFACE, TEAL, TEXT, bytes, group_count, metric};
use crate::{
    Index, key,
    review::name,
    workspace::{
        self, AppRecord, Candidate, FileOpener, FolderDetail, ReviewedCandidate, Settings,
        Workspace,
    },
};
use eframe::egui::{self, Align2, FontId, Rect, RichText, Sense, pos2, vec2};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct WorkspaceData {
    pub(super) reviews: Vec<ReviewedCandidate>,
    pub(super) apps: Vec<AppRecord>,
    pub(super) details: HashMap<String, FolderDetail>,
    pub(super) settings: Settings,
}

impl WorkspaceData {
    pub(super) fn load(root: &Workspace) -> (Self, Vec<String>) {
        let mut issues = Vec::new();
        let mut read = |condition: &str, error: anyhow::Error| {
            issues.push(format!("{condition}: {error:#}"));
        };
        let reviews = root.reviews().unwrap_or_else(|e| {
            read("Reviewed candidates", e);
            Vec::new()
        });
        let mut apps = root.apps().unwrap_or_else(|e| {
            read("App inventory", e);
            Vec::new()
        });
        apps.sort_by_key(|app| std::cmp::Reverse(app.measured_bytes.or(app.reported_bytes)));
        let details = root.details().unwrap_or_else(|e| {
            read("Folder details", e);
            Vec::new()
        });
        let settings = root.settings().unwrap_or_else(|e| {
            read("File opener settings", e);
            Settings::default()
        });
        let mut detail_index = HashMap::new();
        for detail in details {
            let path = key(&detail.folder_path);
            if detail_index
                .get(&path)
                .is_none_or(|old: &FolderDetail| old.measured_at_utc <= detail.measured_at_utc)
            {
                detail_index.insert(path, detail);
            }
        }
        (
            Self {
                reviews,
                apps,
                details: detail_index,
                settings,
            },
            issues,
        )
    }
}

#[derive(Default)]
pub(super) struct Records {
    pub(super) candidates: Vec<Candidate>,
    candidate_query: Search,
    app_query: Search,
    file_query: Search,
}

#[derive(Default)]
struct Search {
    query: String,
    filtered: Vec<usize>,
    selected: Option<usize>,
    fresh: bool,
    category: String,
}

impl Search {
    fn filter<T>(&mut self, data: &[T], mut matches: impl FnMut(&T, &[String], &str) -> bool) {
        let terms: Vec<_> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.filtered = data
            .iter()
            .enumerate()
            .filter_map(|(i, row)| matches(row, &terms, &self.category).then_some(i))
            .collect();
        self.selected = self
            .selected
            .filter(|id| self.filtered.contains(id))
            .or_else(|| self.filtered.first().copied());
        self.fresh = true;
    }
}

fn terms_match(fields: &[&str], terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let values: Vec<_> = fields.iter().map(|field| field.to_lowercase()).collect();
    terms
        .iter()
        .all(|term| values.iter().any(|value| value.contains(term)))
}

impl Records {
    pub(super) fn rebuild(&mut self, source: Option<&Index>, data: &WorkspaceData) {
        self.candidates = source
            .map(|index| workspace::reviewed_candidates(index, &data.reviews))
            .unwrap_or_default();
        self.candidate_query.fresh = false;
        self.candidate_query.selected = None;
        self.app_query.fresh = false;
        self.app_query.selected = None;
        self.file_query.fresh = false;
        self.file_query.selected = None;
    }

    pub(super) fn files(&mut self, ui: &mut egui::Ui, index: &Index) {
        ui.label(RichText::new("Large files").strong().size(24.));
        let files = &index.snapshot.large_files;
        let search = &mut self.file_query;
        if input(ui, &mut search.query, "Find a retained file") || !search.fresh {
            let selected = search.selected;
            search.filter(files, |file, terms, _| terms_match(&[&file.path], terms));
            search.filtered.sort_by_key(|&id| {
                let file = &files[id];
                std::cmp::Reverse((file.allocation_known, file.allocated, file.logical))
            });
            search.selected = selected
                .filter(|id| search.filtered.contains(id))
                .or_else(|| search.filtered.first().copied());
            ui.ctx().request_repaint();
        }
        if search.filtered.is_empty() {
            ui.label(
                RichText::new(if files.is_empty() {
                    "This snapshot has no retained file entries."
                } else {
                    "No retained files match this search."
                })
                .color(MUTED),
            );
            return;
        }
        ui.label(
            RichText::new(format!(
                "{} retained files · Allocated / logical",
                group_count(search.filtered.len() as u64)
            ))
            .color(MUTED),
        );
        list(ui, "retained-files", search, |id| {
            let file = &files[id];
            (
                name(&file.path),
                &file.path,
                format!(
                    "{} / {}",
                    bytes(file.allocation_known.then_some(file.allocated)),
                    bytes(Some(file.logical))
                ),
            )
        });
    }

    pub(super) fn file_inspector(
        &self,
        ui: &mut egui::Ui,
        index: &Index,
        settings: &Settings,
        status: &mut String,
    ) {
        let Some(id) = self
            .file_query
            .selected
            .filter(|&id| id < index.snapshot.large_files.len())
        else {
            ui.label(RichText::new("Select a retained file").color(MUTED));
            return;
        };
        let entry = crate::review::file(index, id);
        rail_title(ui, &entry.name, &entry.path);
        folder_actions(ui, settings, &entry.path, false, status);
        ui.separator();
        metric(ui, "Allocated", bytes(entry.allocated), 16.);
        metric(ui, "Logical", bytes(entry.logical), 16.);
        details(ui, entry.role.label(), entry.guidance);
    }

    pub(super) fn candidates(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Cleanup review").strong().size(24.));
        let search = &mut self.candidate_query;
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            changed |= input(ui, &mut search.query, "Search names, paths and actions");
            let mut category = search.category.clone();
            egui::ComboBox::from_id_salt("candidate-action")
                .selected_text(if category.is_empty() {
                    "All actions"
                } else {
                    &category
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut category, String::new(), "All actions");
                    ui.selectable_value(
                        &mut category,
                        "Generated".to_owned(),
                        "Reviewed generated files",
                    );
                    let mut tags: Vec<_> = self
                        .candidates
                        .iter()
                        .map(|item| item.review.kind.as_str())
                        .filter(|kind| !kind.is_empty() && *kind != "Generated")
                        .collect();
                    tags.sort_unstable();
                    tags.dedup();
                    for kind in tags {
                        ui.selectable_value(&mut category, kind.to_owned(), kind);
                    }
                });
            if category != search.category {
                search.category = category;
                changed = true;
            }
        });
        if changed || !search.fresh {
            search.filter(&self.candidates, |row, terms, category| {
                let r = &row.review;
                let action = if category == "Generated" {
                    r.generated_area
                } else {
                    category.is_empty() || r.kind.eq_ignore_ascii_case(category)
                };
                action && terms_match(&[&r.title, &r.path, &r.kind, &r.decision], terms)
            });
        }
        if self.candidates.is_empty() {
            ui.label(
                RichText::new("No reviewed candidates were found for this snapshot.").color(MUTED),
            );
            return;
        }
        if search.filtered.is_empty() {
            ui.label(RichText::new("No entries match the current search.").color(MUTED));
            return;
        }
        ui.label(
            RichText::new(format!(
                "{} reviewed entries",
                group_count(search.filtered.len() as u64)
            ))
            .size(12.)
            .color(MUTED),
        );
        list(ui, "candidates", search, |index| {
            let row = &self.candidates[index];
            (
                &row.review.title,
                if row.review.decision.is_empty() {
                    &row.review.kind
                } else {
                    &row.review.decision
                },
                bytes(Some(row.bytes)),
            )
        });
    }

    pub(super) fn apps(&mut self, ui: &mut egui::Ui, apps: &[AppRecord]) {
        ui.label(RichText::new("App inventory").strong().size(24.));
        let search = &mut self.app_query;
        if input(
            ui,
            &mut search.query,
            "Search app names, publishers and paths",
        ) || !search.fresh
        {
            search.filter(apps, |app, terms, _| {
                terms_match(
                    &[
                        &app.display_name,
                        &app.install_path,
                        &app.publisher,
                        &app.registration_state,
                    ],
                    terms,
                )
            });
        }
        if apps.is_empty() {
            ui.label(
                RichText::new("No reviewed app inventory was found in this workspace.")
                    .color(MUTED),
            );
            return;
        }
        if search.filtered.is_empty() {
            ui.label(RichText::new("No apps match the current search.").color(MUTED));
            return;
        }
        ui.label(
            RichText::new(format!(
                "{} apps · Measured allocation and reported estimates are shown separately",
                group_count(search.filtered.len() as u64)
            ))
            .size(12.)
            .color(MUTED),
        );
        list(ui, "apps", search, |index| {
            let app = &apps[index];
            let amount = if let Some(size) = app.measured_bytes {
                bytes(Some(size))
            } else if let Some(size) = app.reported_bytes {
                format!("{} reported", bytes(Some(size)))
            } else {
                "Not measured".to_owned()
            };
            (&app.display_name, &app.registration_state, amount)
        });
    }

    pub(super) fn candidate_inspector(
        &self,
        ui: &mut egui::Ui,
        settings: &Settings,
        status: &mut String,
    ) {
        let Some(item) = self
            .candidate_query
            .selected
            .and_then(|id| self.candidates.get(id))
        else {
            ui.label(RichText::new("Select a reviewed entry.").color(MUTED));
            return;
        };
        let review = &item.review;
        rail_title(ui, &review.title, &review.path);
        folder_actions(
            ui,
            settings,
            &review.path,
            std::path::Path::new(&review.path).is_dir(),
            status,
        );
        ui.separator();
        metric(ui, "Allocated", bytes(Some(item.bytes)), 16.);
        if let Some(date) = item.measured {
            ui.label(
                RichText::new(format!("Measured {}", local(date)))
                    .color(MUTED)
                    .size(12.),
            );
        }
        ui.label(
            RichText::new(if item.from_snapshot {
                "Measurement from saved index"
            } else {
                "Measurement from local review"
            })
            .color(MUTED)
            .size(12.),
        );
        if !item.present_in_snapshot {
            ui.label(
                RichText::new("This path is not in the current index.")
                    .color(AMBER)
                    .size(12.),
            );
        }
        details(
            ui,
            "Decision",
            if review.decision.is_empty() {
                &review.kind
            } else {
                &review.decision
            },
        );
        details(ui, "Recommended action", &review.recommended_action);
        details(ui, "Caution", &review.caution);
        bullet(ui, "Contents", &review.contents);
        details(ui, "Why it is large", &review.why_large);
        bullet(ui, "Preserve", &review.preserve);
        details(ui, "Can it be recreated?", &review.recreate);
        details(ui, "Confidence", &review.confidence);
        details(ui, "Evidence", &review.evidence);
        if let Some(date) = review.reviewed_at_utc {
            ui.label(
                RichText::new(format!("Purpose reviewed {}", local(date)))
                    .color(MUTED)
                    .size(12.),
            );
        }
        if let Some(date) = review.newest_utc {
            ui.label(
                RichText::new(format!("Newest item at review {}", local(date)))
                    .color(MUTED)
                    .size(12.),
            );
        }
    }

    pub(super) fn app_inspector(
        &self,
        ui: &mut egui::Ui,
        apps: &[AppRecord],
        settings: &Settings,
        status: &mut String,
    ) {
        let Some(app) = self.app_query.selected.and_then(|id| apps.get(id)) else {
            ui.label(RichText::new("Select an app.").color(MUTED));
            return;
        };
        rail_title(ui, &app.display_name, &app.install_path);
        folder_actions(ui, settings, &app.install_path, true, status);
        ui.separator();
        metric(ui, "Measured", bytes(app.measured_bytes), 16.);
        metric(ui, "Reported estimate", bytes(app.reported_bytes), 16.);
        details(ui, "Version", &app.version);
        details(ui, "Publisher", &app.publisher);
        details(ui, "Measurement scope", &app.measurement_scope);
        details(ui, "Registration", &app.registration_state);
        details(ui, "Confidence", &app.confidence);
        details(ui, "Notes", &app.notes);
        details(ui, "Evidence", &app.evidence);
        if let Some(date) = app.reviewed_at_utc {
            ui.label(
                RichText::new(format!("Reviewed {}", local(date)))
                    .color(MUTED)
                    .size(12.),
            );
        }
    }
}

pub(super) fn input(ui: &mut egui::Ui, query: &mut String, hint: &str) -> bool {
    let response = ui.add(
        egui::TextEdit::singleline(query)
            .desired_width(310.)
            .hint_text(hint),
    );
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
        response.request_focus();
    }
    response.changed()
}

fn list<'a>(
    ui: &mut egui::Ui,
    id: &str,
    search: &mut Search,
    row: impl Fn(usize) -> (&'a str, &'a str, String),
) {
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show_rows(ui, 36., search.filtered.len(), |ui, range| {
            for visible in range {
                let index = search.filtered[visible];
                let (title, caption, amount) = row(index);
                let (rect, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 36.), Sense::click());
                let selected = search.selected == Some(index);
                if response.hovered() || selected {
                    let color = if selected { SURFACE } else { LINE };
                    ui.painter().rect_filled(rect, 4., color);
                }
                if selected {
                    ui.painter().rect_filled(
                        Rect::from_min_size(rect.min, vec2(2., rect.height())),
                        2.,
                        TEAL,
                    );
                }
                let left = rect.left() + 10.;
                let center = rect.center().y;
                let amount = ui
                    .painter()
                    .layout_no_wrap(amount, FontId::proportional(13.), TEXT);
                let amount_x = rect.right() - 9. - amount.size().x;
                let text_limit = (rect.right() - 142.).min(amount_x - 10.);
                let text = ui.painter().with_clip_rect(Rect::from_min_max(
                    rect.min,
                    pos2(text_limit, rect.bottom()),
                ));
                text.text(
                    pos2(left, center - 6.),
                    Align2::LEFT_CENTER,
                    title,
                    FontId::proportional(14.),
                    TEXT,
                );
                text.text(
                    pos2(left, center + 9.),
                    Align2::LEFT_CENTER,
                    caption,
                    FontId::proportional(11.),
                    MUTED,
                );
                ui.painter()
                    .galley(pos2(amount_x, center - amount.size().y / 2.), amount, TEXT);
                if response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(title)
                    .clicked()
                {
                    search.selected = Some(index);
                }
            }
        });
}

fn rail_title(ui: &mut egui::Ui, title: &str, path: &str) {
    ui.label(RichText::new(title).strong().size(22.));
    if !path.is_empty() {
        ui.label(RichText::new(path).monospace().size(12.).color(MUTED));
    }
}

fn details(ui: &mut egui::Ui, title: &str, body: &str) {
    if !body.trim().is_empty() {
        ui.add_space(3.);
        ui.label(RichText::new(title).strong().size(13.));
        ui.label(RichText::new(body).color(MUTED));
    }
}

fn bullet(ui: &mut egui::Ui, title: &str, entries: &[String]) {
    if !entries.is_empty() {
        ui.add_space(3.);
        ui.label(RichText::new(title).strong().size(13.));
        for entry in entries {
            ui.label(RichText::new(format!("• {entry}")).color(MUTED));
        }
    }
}

pub(super) fn folder_actions(
    ui: &mut egui::Ui,
    settings: &Settings,
    path: &str,
    directory: bool,
    status: &mut String,
) {
    if path.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Open folder").clicked() {
            *status = settings
                .open_folder(path, directory, false)
                .err()
                .map_or_else(String::new, |e| format!("{e:#}"));
        }
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(path.to_owned());
        }
        if cfg!(windows)
            && settings.default_opener == FileOpener::FilePilot
            && ui.small_button("Explorer").clicked()
        {
            *status = settings
                .open_folder(path, directory, true)
                .err()
                .map_or_else(String::new, |e| format!("{e:#}"));
        }
    });
}

pub(super) fn folder_evidence(
    ui: &mut egui::Ui,
    index: &Index,
    folder: &str,
    entries: &WorkspaceData,
) {
    let Some(detail) = entries.details.get(&key(folder)) else {
        return;
    };
    let superseded = index.snapshot.complete
        && index
            .snapshot
            .verified_at_utc
            .is_some_and(|at| detail.measured_at_utc.is_none_or(|date| date < at));
    ui.separator();
    ui.label(RichText::new("Local folder evidence").strong().size(14.));
    if let Some(at) = detail.measured_at_utc {
        ui.label(
            RichText::new(format!("Measured {}", local(at)))
                .color(MUTED)
                .size(12.),
        );
    }
    if superseded {
        ui.label(
            RichText::new("This saved evidence predates the current complete index.").color(AMBER),
        );
    } else if detail.complete_immediate_children {
        ui.label(RichText::new("Immediate children measured.").color(MUTED));
    }
    details(ui, "Evidence", &detail.evidence);
    for (title, items) in [
        ("Child folders", &detail.child_folders),
        ("Largest known files", &detail.large_files),
    ] {
        if items.is_empty() {
            continue;
        }
        ui.add_space(4.);
        ui.label(RichText::new(title).strong().size(13.));
        for item in items.iter().take(8) {
            let footprint = if item.allocation_known {
                bytes(Some(item.allocated))
            } else {
                format!("{} logical", bytes(Some(item.logical)))
            };
            ui.collapsing(format!("{}  {footprint}", name(&item.path)), |ui| {
                ui.label(RichText::new(&item.path).monospace().size(11.));
                details(ui, "Evidence", &item.evidence);
                details(ui, "Recommendation", &item.recommendation);
                details(ui, "Caution", &item.caution);
            });
        }
    }
}

pub(super) fn settings_modal(
    ctx: &egui::Context,
    draft: &mut Option<Settings>,
    target: Option<&Workspace>,
    active: &mut Settings,
    error: &mut String,
) {
    let Some(settings) = draft.as_mut() else {
        return;
    };
    let dialog = egui::Modal::new(egui::Id::unique("opener-settings")).show(ctx, |ui| {
        ui.set_width(385.);
        ui.heading("Folder opener");
        if cfg!(windows) {
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut settings.default_opener,
                    FileOpener::FilePilot,
                    "File Pilot",
                );
                ui.selectable_value(
                    &mut settings.default_opener,
                    FileOpener::Explorer,
                    "Windows Explorer",
                );
            });
            if settings.default_opener == FileOpener::FilePilot {
                ui.label("File Pilot executable");
                let mut text = settings.file_pilot_path.to_string_lossy().into_owned();
                if ui
                    .add(egui::TextEdit::singleline(&mut text).desired_width(f32::INFINITY))
                    .changed()
                {
                    settings.file_pilot_path = text.into();
                }
            }
        } else {
            ui.label("Folders open in your system file manager.");
        }
        if !error.is_empty() {
            ui.label(RichText::new(&*error).color(AMBER));
        }
        ui.horizontal(|ui| {
            (
                ui.button("Save settings").clicked(),
                ui.button("Cancel").clicked(),
            )
        })
        .inner
    });
    if dialog.inner.1 || dialog.should_close() {
        *draft = None;
        return;
    }
    if dialog.inner.0 {
        match target.map_or(Ok(()), |root| root.save_settings(settings)) {
            Ok(()) => {
                *active = settings.clone();
                *draft = None;
                error.clear();
            }
            Err(e) => *error = format!("{e:#}"),
        }
    }
}
