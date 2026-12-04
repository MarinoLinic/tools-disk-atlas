use super::{Desktop, Explorer, Page, configure, options};
use crate::{Folder, Index, KnownFile, Snapshot};
use anyhow::{Result, anyhow, ensure};
use eframe::egui;
use std::path::PathBuf;

pub fn capture(output: PathBuf, scenario: &str) -> Result<()> {
    ensure!(!output.exists(), "Choose a new PNG destination");
    ensure!(
        matches!(
            scenario,
            "map"
                | "map-compact"
                | "inside"
                | "review"
                | "empty"
                | "candidates"
                | "apps"
                | "history"
                | "history-compact"
                | "history-empty"
                | "settings"
                | "large-files"
                | "coverage"
                | "scope-search"
        ),
        "Unknown fictional review scenario"
    );
    let mut app = Desktop::default();
    if scenario != "empty" {
        let mut view = Explorer::new(fixture()?, true);
        if scenario == "inside" {
            let users = view.index.row(r"S:\Users").unwrap();
            view.go(users);
            let media = view.index.row(r"S:\Users\Avery").unwrap();
            view.go(media);
        } else {
            let name = if scenario.starts_with("map") {
                "Windows"
            } else {
                "pagefile.sys"
            };
            view.selected = view.entries.iter().position(|entry| entry.name == name);
        }
        if scenario == "scope-search" {
            view.scope_query = "windows".into();
            view.update_scope_filter();
        }
        app.view = Some(view);
    }
    match scenario {
        "review" => app.page = Page::Review,
        "scope-search" => {
            app.page = Page::Review;
            app.show_inline_map = true;
        }
        "large-files" => app.page = Page::LargeFiles,
        "coverage" => app.page = Page::Coverage,
        _ => {}
    }
    app.workspace_data.settings.file_pilot_path =
        PathBuf::from(r"S:\Program Files\File Pilot\FPilot.exe");
    seed_panel(&mut app, scenario)?;
    let mut options = options();
    options.viewport = options.viewport.with_visible(false).with_active(false);
    if matches!(scenario, "map-compact" | "history-compact") {
        options.viewport = options.viewport.with_inner_size([790., 600.]);
    } else if matches!(scenario, "inside" | "scope-search") {
        options.viewport = options.viewport.with_inner_size([970., 650.]);
    }
    let verify = output.clone();
    eframe::run_native(
        "Disk Atlas review",
        options,
        Box::new(move |cc| {
            configure(&cc.egui_ctx);
            Ok(Box::new(Capture {
                app,
                output: Some(output),
                frames: 0,
            }))
        }),
    )
    .map_err(|error| anyhow!("{error}"))?;
    ensure!(verify.is_file(), "Renderer did not return a screenshot");
    Ok(())
}

fn seed_panel(app: &mut Desktop, scenario: &str) -> Result<()> {
    use crate::{
        history::{FileExample, FolderChange, Gap, History, Observation, Sample},
        workspace::{AppRecord, ReviewedCandidate},
    };
    use chrono::{DateTime, Duration, Utc};
    let start: DateTime<Utc> = "2026-11-22T08:00:00Z".parse()?;
    let end = start + Duration::hours(24);
    let update = end - Duration::hours(4);
    const GIB: u64 = 1024 * 1024 * 1024;
    match scenario {
        "candidates" => {
            app.page = Page::Candidates;
            for (title, path, size, action, caution) in [
                (
                    "Project templates",
                    r"S:\Users\Avery\Projects",
                    8,
                    "Review",
                    "Confirm the exported examples open.",
                ),
                (
                    "Local capture exports",
                    r"S:\Users\Avery\Media",
                    92,
                    "Archive",
                    "Keep source recordings and active edits.",
                ),
                (
                    "Reference documents",
                    r"S:\Users\Avery\Documents",
                    39,
                    "Review",
                    "Confirm an existing backup before moving files.",
                ),
            ] {
                app.workspace_data.reviews.push(ReviewedCandidate {
                    title: title.into(),
                    path: path.into(),
                    bytes: size * GIB,
                    kind: action.into(),
                    evidence: "Reviewed against the fictional storage inventory.".into(),
                    caution: caution.into(),
                    reviewed_at_utc: Some(update),
                    measured_at_utc: Some(start),
                    decision: action.into(),
                    contents: vec!["Documented source and output files".into()],
                    recommended_action: "Inspect the saved copy and review the selected files."
                        .into(),
                    preserve: vec!["Originals and unfinished work".into()],
                    ..Default::default()
                });
            }
            app.records.rebuild(
                app.view.as_ref().map(|view| view.index.as_ref()),
                &app.workspace_data,
            );
        }
        "apps" => {
            app.page = Page::Apps;
            for (name, publisher, path, measured, reported) in [
                (
                    "Render Workshop",
                    "Fable Studio",
                    r"S:\Program Files\Render Workshop",
                    Some(21),
                    Some(13),
                ),
                (
                    "Reference Desk",
                    "Sample Publishing",
                    r"S:\Program Files\Reference Desk",
                    Some(11),
                    None,
                ),
                (
                    "Layout Editor",
                    "Avery Studio",
                    r"S:\Program Files\Layout Editor",
                    None,
                    Some(7),
                ),
            ] {
                app.workspace_data.apps.push(AppRecord {
                    display_name: name.into(),
                    publisher: publisher.into(),
                    install_path: path.into(),
                    measured_bytes: measured.map(|n| n * GIB),
                    reported_bytes: reported.map(|n| n * GIB),
                    measurement_scope: "Installed application folder".into(),
                    registration_state: "Uninstall entry found".into(),
                    reviewed_at_utc: Some(update),
                    confidence: "Measured folder scope verified.".into(),
                    ..Default::default()
                });
            }
        }
        "history-empty" => {
            app.page = Page::History;
            app.history.data = Some(History::default());
        }
        "history" | "history-compact" => {
            app.page = Page::History;
            let points: Vec<_> = (0..96)
                .filter(|n| !(35..45).contains(n))
                .map(|n| Sample {
                    at_utc: start + Duration::minutes(n * 15),
                    free: (75 + (n / 7) as u64 - ((n * 17) % 13) as u64) * GIB,
                    total: 475 * GIB,
                    available_memory: 3 * GIB,
                    pagefile: Some((21 + n as u64 / 16) * GIB),
                    note: String::new(),
                    uptime_ms: None,
                    awake_ms: None,
                })
                .collect();
            let folder_changes: Vec<_> = [
                (r"S:\Users\Avery\Media", 85, 92, 0, false),
                (r"S:\Users\Avery\Downloads", 27, 23, 0, false),
                (r"S:\Users\Avery\Documents", 36, 39, 3, false),
                (r"S:\Program Files\Render Workshop", 20, 21, 0, true),
                (r"S:\ProgramData\Render Cache", 8, 8, 0, false),
            ]
            .into_iter()
            .map(|(path, before, after, errors, starts_late)| {
                let observe = |at, size, errors| Observation {
                    at_utc: at,
                    started_utc: at,
                    plan: "example".into(),
                    path: path.into(),
                    allocated: size * GIB,
                    logical: (size + 1) * GIB,
                    files: 2100,
                    errors,
                    note: String::new(),
                    largest: Vec::new(),
                };
                let before = observe(
                    start + Duration::minutes(if starts_late { 75 } else { 0 }),
                    before,
                    0,
                );
                let mut after = observe(end - Duration::minutes(11), after, errors);
                if path.ends_with("Media") {
                    after.largest = vec![FileExample {
                        path: format!("{path}\\shoreline-edit.mkv"),
                        allocated: 5 * GIB,
                        logical: 5 * GIB,
                        allocation_known: true,
                    }];
                }
                FolderChange {
                    path: path.into(),
                    delta_bytes: after.allocated as i64 - before.allocated as i64,
                    before,
                    after,
                    starts_late,
                }
            })
            .collect();
            app.history.range = (start, end);
            app.history.data = Some(History {
                sample_count: points.len(),
                points,
                folder_measurements: 12,
                gaps: vec![Gap {
                    start: start + Duration::minutes(34 * 15),
                    end: start + Duration::minutes(45 * 15),
                    label: "No samples",
                }],
                folder_changes,
                ..Default::default()
            });
        }
        "settings" => app.settings_draft = Some(app.workspace_data.settings.clone()),
        _ => {}
    }
    Ok(())
}

pub(super) fn fixture() -> Result<Index> {
    const GIB: u64 = 1024 * 1024 * 1024;
    let row = |path: &str, allocated, extra, files, errors| Folder {
        path: path.into(),
        allocated: allocated * GIB,
        logical: (allocated + extra) * GIB,
        files,
        errors,
    };
    Index::new(Snapshot {
        schema: 1,
        root: r"S:\".into(),
        source: "Fictional storage sample".into(),
        complete: false,
        errors: vec![r"S:\System Volume Information: access restricted".into()],
        folders: vec![
            row(r"S:\", 436, 26, 268412, 3),
            row(r"S:\Users", 170, 8, 95610, 0),
            row(r"S:\Users\Avery", 167, 8, 85464, 0),
            row(r"S:\Users\Avery\Media", 92, 2, 9807, 0),
            row(r"S:\Users\Avery\Media\Footage", 55, 1, 6604, 0),
            row(r"S:\Users\Avery\Media\Exports", 30, 0, 546, 0),
            row(r"S:\Users\Avery\Documents", 39, 2, 4315, 0),
            row(r"S:\Users\Avery\Downloads", 23, 1, 1532, 0),
            row(r"S:\Users\Avery\Projects", 8, 0, 2108, 0),
            row(r"S:\Users\Public", 2, 0, 97, 0),
            row(r"S:\Windows", 101, 7, 104027, 1),
            row(r"S:\Windows\WinSxS", 52, 7, 42582, 1),
            row(r"S:\Windows\System32", 39, 0, 24003, 0),
            row(r"S:\Program Files", 72, 6, 53932, 0),
            row(r"S:\ProgramData", 35, 1, 15452, 0),
            row(r"S:\Recovery", 13, 1, 90, 0),
            row(r"S:\System Volume Information", 0, 0, 0, 1),
        ],
        large_files: vec![
            KnownFile {
                path: r"S:\pagefile.sys".into(),
                allocated: 21 * GIB,
                logical: 21 * GIB,
                allocation_known: true,
            },
            KnownFile {
                path: r"S:\hiberfil.sys".into(),
                allocated: 0,
                logical: 8 * GIB,
                allocation_known: false,
            },
        ],
        ..Default::default()
    })
}

struct Capture {
    app: Desktop,
    output: Option<PathBuf>,
    frames: u8,
}

impl eframe::App for Capture {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        ctx.request_repaint();
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.app.ui(ui, frame);
        self.frames = self.frames.saturating_add(1);
        if self.frames == 4
            && let Some(output) = self.output.take()
        {
            let ctx = ui.ctx().clone();
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::ScreenshotCallback::new(move |frame| {
                        let rgba: Vec<_> = frame
                            .pixels
                            .iter()
                            .flat_map(|color| color.to_array())
                            .collect();
                        let [width, height] = frame.size;
                        let _ = image::save_buffer(
                            output,
                            &rgba,
                            width as u32,
                            height as u32,
                            image::ColorType::Rgba8,
                        );
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }),
                ));
        }
        if self.frames == 120 {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_search_clear_selection_and_reset_on_folder_navigation() -> Result<()> {
        let mut view = Explorer::new(fixture()?, true);
        view.selected = view
            .entries
            .iter()
            .position(|entry| entry.name == "pagefile.sys");
        assert!(view.selected.is_some());
        view.scope_query = "  WINDOWS  ".into();
        view.update_scope_filter();
        let filtered = view.scope_matches.as_ref().unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(view.entries[filtered[0]].name, "Windows");
        assert!(view.selected.is_none());
        let mut app = Desktop {
            view: Some(view),
            ..Desktop::default()
        };
        app.replace_view(fixture()?, true, true);
        let mut view = app.view.unwrap();
        assert_eq!(view.scope_query, "  WINDOWS  ");
        assert_eq!(view.scope_matches.as_ref().unwrap().len(), 1);
        view.go(view.index.row(r"S:\Users").unwrap());
        assert!(view.scope_query.is_empty());
        assert!(view.scope_matches.is_none());
        Ok(())
    }
}
