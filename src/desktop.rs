use crate::{
    Index,
    review::{self, Entry, Kind, Role},
    snapshot,
    workspace::{Settings, Workspace, export_snapshot},
};
use anyhow::{Result, anyhow};
use eframe::egui::{
    self, Align, Align2, Button, Color32, FontId, Frame, Layout, Margin, Rect, RichText, Sense,
    Stroke, StrokeKind, pos2, vec2,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[path = "desktop_history.rs"]
mod history_view;
#[cfg(windows)]
#[path = "desktop_refresh.rs"]
mod refresh_watch;
#[path = "desktop_map.rs"]
mod space_map;
#[path = "desktop_workspace.rs"]
mod workspace_view;
use history_view::HistoryPage;
use workspace_view::{Records, WorkspaceData};

const CANVAS: Color32 = Color32::from_rgb(16, 22, 29);
const RAIL: Color32 = Color32::from_rgb(21, 29, 37);
const SURFACE: Color32 = Color32::from_rgb(25, 34, 43);
const LINE: Color32 = Color32::from_rgb(54, 67, 79);
const TEXT: Color32 = Color32::from_rgb(236, 241, 245);
const MUTED: Color32 = Color32::from_rgb(174, 188, 201);
const TEAL: Color32 = Color32::from_rgb(117, 216, 200);
const TEAL_INK: Color32 = Color32::from_rgb(15, 47, 45);
const AMBER: Color32 = Color32::from_rgb(255, 207, 140);
const TILE_LIMIT: usize = 14;

fn brand() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("app-icon.png"))
        .expect("embedded Disk Atlas icon")
}

fn options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180., 750.])
            .with_min_inner_size([790., 600.])
            .with_app_id("disk-atlas")
            .with_icon(brand()),
        ..Default::default()
    }
}

fn configure(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    let mut visuals = egui::Visuals::dark();
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.override_text_color = Some(TEXT);
    visuals.panel_fill = CANVAS;
    visuals.window_fill = SURFACE;
    visuals.widgets.inactive.weak_bg_fill = SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1., LINE);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(37, 53, 65);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1., TEAL);
    visuals.selection.bg_fill = Color32::from_rgb(34, 67, 67);
    visuals.selection.stroke = Stroke::new(1., TEAL);
    style.visuals = visuals;
    style.spacing.item_spacing = vec2(8., 9.);
    style.spacing.button_padding = vec2(12., 6.);
    style.spacing.interact_size.y = 30.;
    style.interaction.selectable_labels = false;
    ctx.set_global_style(style);
}

pub fn open() -> Result<()> {
    start(Workspace::local()?, false, false)
}

pub fn open_workbench(workspace: Workspace, read_only: bool, history: bool) -> Result<()> {
    start(workspace, read_only, history)
}

fn start(workspace: Workspace, read_only: bool, history: bool) -> Result<()> {
    #[cfg(windows)]
    let _ownership = if read_only {
        None
    } else {
        let Some(claim) = crate::history_windows::claim_reporting(&workspace)? else {
            return Ok(());
        };
        Some(claim)
    };
    eframe::run_native(
        "Disk Atlas",
        options(),
        Box::new(move |cc| {
            configure(&cc.egui_ctx);
            let mut app = Desktop {
                workspace: Some(workspace),
                read_only,
                ..Desktop::default()
            };
            if history {
                app.page = Page::History;
            }
            app.load_workspace(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow!("{error}"))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Map,
    Review,
    Candidates,
    LargeFiles,
    Coverage,
    Apps,
    History,
}

#[derive(Default)]
struct Desktop {
    view: Option<Explorer>,
    page: Page,
    status: String,
    worker: Option<mpsc::Receiver<LoadEvent>>,
    worker_cancel: Option<Arc<AtomicBool>>,
    confirming_snapshot: bool,
    show_inline_map: bool,
    brand: Option<egui::TextureHandle>,
    revision: u64,
    workspace: Option<Workspace>,
    workspace_data: WorkspaceData,
    records: Records,
    history: HistoryPage,
    read_only: bool,
    settings_draft: Option<Settings>,
    settings_error: String,
    #[cfg(windows)]
    watch: Option<refresh_watch::Refresh>,
    #[cfg(windows)]
    watch_failed: bool,
}

enum LoadEvent {
    Workspace {
        data: WorkspaceData,
        index: Result<Option<Index>>,
        issues: Vec<String>,
    },
    Saved(Result<Option<()>>, &'static str),
    Committed(Result<()>),
    #[cfg(windows)]
    Verified(Result<Option<Index>>),
    Reading {
        saved: bool,
    },
    Done {
        result: Result<Option<Index>>,
        saved: bool,
    },
}

struct Explorer {
    index: Arc<Index>,
    root: usize,
    current: usize,
    history: Vec<usize>,
    crumbs: Vec<usize>,
    summary: Entry,
    entries: Vec<Entry>,
    tiles: Vec<Tile>,
    selected: Option<usize>,
    overlap: bool,
    saved: bool,
    local_index: bool,
    jump: Option<String>,
    jump_error: bool,
    scope_query: String,
    scope_matches: Option<Vec<usize>>,
    inline_tiles: Option<Vec<Tile>>,
    map_layout: space_map::MapLayout,
    map_selected: Option<Entry>,
}

#[derive(Clone, Copy)]
struct Tile {
    entry: Option<usize>,
    bytes: u64,
    role: Role,
}

impl Explorer {
    fn update_scope_filter(&mut self) {
        self.inline_tiles = None;
        let query = self.scope_query.trim().to_lowercase();
        self.scope_matches = (!query.is_empty()).then(|| {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.path.to_lowercase().contains(&query))
                .map(|(index, _)| index)
                .collect()
        });
        if self.scope_matches.as_ref().is_some_and(|rows| {
            self.selected
                .is_some_and(|selected| !rows.contains(&selected))
        }) {
            self.selected = None;
        }
    }

    fn new(index: Index, saved: bool) -> Self {
        let root = index
            .row(&index.snapshot.root)
            .expect("validated snapshot root");
        let (entries, tiles, overlap) = Self::read_scope(&index, root);
        Self {
            summary: review::folder(&index, root),
            index: Arc::new(index),
            root,
            current: root,
            history: Vec::new(),
            crumbs: vec![root],
            entries,
            tiles,
            selected: None,
            overlap,
            saved,
            local_index: false,
            jump: None,
            jump_error: false,
            scope_query: String::new(),
            scope_matches: None,
            inline_tiles: None,
            map_layout: space_map::MapLayout::default(),
            map_selected: None,
        }
    }

    fn read_scope(index: &Index, row: usize) -> (Vec<Entry>, Vec<Tile>, bool) {
        let entries = review::entries(index, row);
        let (tiles, visible) = scope_tiles(entries.iter().enumerate());
        let overlap = visible > index.snapshot.folders[row].allocated;
        (entries, tiles, overlap)
    }

    fn show(&mut self, next: usize, selected: Option<usize>) {
        self.current = next;
        self.scope_query.clear();
        self.scope_matches = None;
        self.inline_tiles = None;
        self.map_layout = space_map::MapLayout::default();
        self.map_selected = None;
        self.selected = None;
        self.summary = review::folder(&self.index, next);
        (self.entries, self.tiles, self.overlap) = Self::read_scope(&self.index, next);
        self.crumbs.clear();
        let mut current = Some(next);
        while let Some(id) = current {
            self.crumbs.push(id);
            current = self.index.parent(id);
        }
        self.crumbs.reverse();
        if let Some(child) = selected {
            self.selected = self
                .entries
                .iter()
                .position(|entry| entry.kind == Kind::Folder(child));
        }
    }

    fn go(&mut self, next: usize) {
        if next != self.current {
            let previous = self.current;
            self.history.push(previous);
            self.show(next, Some(previous));
        }
    }

    fn back(&mut self) {
        if let Some(previous) = self.history.pop() {
            self.show(previous, Some(self.current));
        }
    }

    fn go_into(&mut self) {
        if let Some(Entry {
            kind: Kind::Folder(id),
            ..
        }) = self.selection()
        {
            let id = *id;
            self.go(id);
        }
    }

    fn selection(&self) -> Option<&Entry> {
        self.map_selected
            .as_ref()
            .or_else(|| self.selected.map(|i| &self.entries[i]))
    }
}

fn bytes(size: Option<u64>) -> String {
    let Some(size) = size else {
        return "Unknown".into();
    };
    if size < 1024 {
        return format!("{size} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = size as f64 / 1024.;
    let mut unit = 0;
    while value >= 1024. && unit + 1 < units.len() {
        value /= 1024.;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

fn role_color(role: Role) -> Color32 {
    match role {
        Role::System => Color32::from_rgb(51, 62, 76),
        Role::InstalledApps => Color32::from_rgb(68, 61, 90),
        Role::AppData => Color32::from_rgb(78, 61, 42),
        Role::Review => Color32::from_rgb(29, 75, 79),
        Role::Other => Color32::from_rgb(39, 54, 67),
    }
}

fn accent(role: Role) -> Color32 {
    match role {
        Role::System => MUTED,
        Role::InstalledApps => Color32::from_rgb(207, 192, 240),
        Role::AppData => AMBER,
        Role::Review => TEAL,
        Role::Other => MUTED,
    }
}

fn scope_tiles<'a>(entries: impl Iterator<Item = (usize, &'a Entry)>) -> (Vec<Tile>, u64) {
    let mut tiles = Vec::new();
    let mut omitted: u64 = 0;
    let mut protected: u64 = 0;
    let mut visible: u64 = 0;
    for (i, entry) in entries {
        if let Some(bytes) = entry.allocated.filter(|&bytes| bytes > 0) {
            visible = visible.saturating_add(bytes);
            if tiles.len() < TILE_LIMIT || entry.kind == Kind::Other {
                tiles.push(Tile {
                    entry: Some(i),
                    bytes,
                    role: entry.role,
                });
            } else if entry.role == Role::System {
                protected = protected.saturating_add(bytes);
            } else {
                omitted = omitted.saturating_add(bytes);
            }
        }
    }
    for (bytes, role) in [(protected, Role::System), (omitted, Role::Other)] {
        if bytes > 0 {
            tiles.push(Tile {
                entry: None,
                bytes,
                role,
            });
        }
    }
    (tiles, visible)
}

fn layout(tiles: &[Tile], rect: Rect, total: f64, paint: &mut impl FnMut(Tile, Rect)) {
    let Some(first) = tiles.first() else { return };
    if tiles.len() == 1 {
        paint(*first, rect);
        return;
    }
    let mut split = 1;
    let mut subtotal = first.bytes as f64;
    while split + 1 < tiles.len() {
        let added = tiles[split].bytes as f64;
        if (total / 2. - subtotal - added).abs() > (total / 2. - subtotal).abs() {
            break;
        }
        subtotal += added;
        split += 1;
    }
    let ratio = (subtotal / total) as f32;
    let (near, far) = if rect.width() >= rect.height() {
        let x = rect.left() + rect.width() * ratio;
        (
            Rect::from_min_max(rect.min, pos2(x, rect.bottom())),
            Rect::from_min_max(pos2(x, rect.top()), rect.max),
        )
    } else {
        let y = rect.top() + rect.height() * ratio;
        (
            Rect::from_min_max(rect.min, pos2(rect.right(), y)),
            Rect::from_min_max(pos2(rect.left(), y), rect.max),
        )
    };
    layout(&tiles[..split], near, subtotal, paint);
    layout(&tiles[split..], far, total - subtotal, paint);
}

impl Desktop {
    #[cfg(windows)]
    fn refresh_watch(&mut self, ctx: &egui::Context) {
        if self.worker.is_some() || self.read_only || self.watch_failed {
            return;
        }
        let (Some(root), Some(view)) = (&self.workspace, &self.view) else {
            return;
        };
        if !view.local_index || view.index.snapshot.journal.is_none() {
            self.watch = None;
            return;
        }
        if self.watch.is_none() {
            let normal_install = root.installed_executable().is_ok_and(|installed| {
                std::env::current_exe().is_ok_and(|exe| {
                    exe.to_string_lossy()
                        .eq_ignore_ascii_case(&installed.to_string_lossy())
                })
            });
            if !normal_install {
                return;
            }
            let path = std::path::PathBuf::from(&view.index.snapshot.root);
            self.watch = Some(refresh_watch::Refresh::new(ctx, path, root.directory()));
        }
        if let Some(watch) = &mut self.watch {
            match watch.check(ctx) {
                Ok(true) => self.verify_saved(ctx),
                Ok(false) => {}
                Err(error) => {
                    self.watch = None;
                    self.watch_failed = true;
                    self.status = format!(
                        "Automatic verification is unavailable. Saved results are still available. {error:#}"
                    );
                }
            }
        }
    }

    fn load_workspace(&mut self, ctx: &egui::Context) {
        let Some(workspace) = self.workspace.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.status = "Opening saved workspace…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let index = workspace.open_index();
            let (data, issues) = WorkspaceData::load(&workspace);
            let _ = tx.send(LoadEvent::Workspace {
                data,
                index,
                issues,
            });
            ctx.request_repaint();
        });
    }

    fn replace_view(&mut self, index: Index, saved: bool, local_index: bool) {
        self.revision = self.revision.wrapping_add(1);
        self.records.rebuild(Some(&index), &self.workspace_data);
        let mut explorer = Explorer::new(index, saved);
        explorer.local_index = local_index;
        if let Some(prior) = &self.view
            && crate::key(&prior.index.snapshot.root) == crate::key(&explorer.index.snapshot.root)
        {
            let old_scope = &prior.index.snapshot.folders[prior.current].path;
            if let Some(row) = explorer.index.row(old_scope) {
                let selected = prior.selected.map(|i| &prior.entries[i].path);
                explorer.show(row, None);
                explorer.history = prior
                    .history
                    .iter()
                    .filter_map(|&i| explorer.index.row(&prior.index.snapshot.folders[i].path))
                    .collect();
                explorer.selected = selected.and_then(|path| {
                    explorer
                        .entries
                        .iter()
                        .position(|entry| crate::key(&entry.path) == crate::key(path))
                });
                explorer.scope_query.clone_from(&prior.scope_query);
                explorer.update_scope_filter();
                explorer.map_selected =
                    prior
                        .map_selected
                        .as_ref()
                        .and_then(|entry| match entry.kind {
                            Kind::Folder(_) => explorer
                                .index
                                .row(&entry.path)
                                .map(|id| review::folder(&explorer.index, id)),
                            Kind::File(_) => explorer
                                .index
                                .snapshot
                                .large_files
                                .iter()
                                .position(|file| crate::key(&file.path) == crate::key(&entry.path))
                                .map(|id| review::file(&explorer.index, id)),
                            Kind::Other => explorer.index.row(&entry.path).and_then(|id| {
                                review::entries(&explorer.index, id)
                                    .into_iter()
                                    .find(|item| item.kind == Kind::Other)
                            }),
                        });
            }
        }
        self.view = Some(explorer);
    }

    fn save_scan(&mut self, ctx: &egui::Context) {
        let Some(view) = &self.view else {
            return;
        };
        let index = Arc::clone(&view.index);
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.status = "Choose a snapshot destination".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = rfd::FileDialog::new()
                .set_file_name("snapshot.json.gz")
                .save_file()
                .map(|path| export_snapshot(&path, &index.snapshot))
                .transpose();
            let _ = tx.send(LoadEvent::Saved(result, "Snapshot exported."));
            ctx.request_repaint();
        });
    }

    fn export_report(&mut self, ctx: &egui::Context) {
        let Some(view) = &self.view else {
            return;
        };
        let index = Arc::clone(&view.index);
        let reviews = self.workspace_data.reviews.clone();
        let details: Vec<_> = self.workspace_data.details.values().cloned().collect();
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.status = "Choose a report destination".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = rfd::FileDialog::new()
                .set_file_name("disk-atlas-report.md")
                .add_filter("Markdown report", &["md"])
                .save_file()
                .map(|path| {
                    crate::workspace::save_report(
                        &path,
                        &crate::workspace::report(&index, &reviews, &details),
                    )
                })
                .transpose();
            let _ = tx.send(LoadEvent::Saved(result, "Report exported."));
            ctx.request_repaint();
        });
    }

    fn save_current_index(&mut self, ctx: &egui::Context) {
        let (Some(view), Some(workspace)) = (&self.view, self.workspace.clone()) else {
            return;
        };
        let index = Arc::clone(&view.index);
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.status = "Saving the current scan…".into();
        std::thread::spawn(move || {
            let result = workspace.save_snapshot(&index.snapshot);
            let _ = tx.send(LoadEvent::Committed(result));
            ctx.request_repaint();
        });
    }

    #[cfg(windows)]
    fn verify_saved(&mut self, ctx: &egui::Context) {
        let Some(workspace) = self.workspace.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.worker = Some(rx);
        self.worker_cancel = Some(cancel.clone());
        self.status = "Verifying the saved snapshot…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<Option<Index>> {
                let mut snapshot = workspace
                    .open_index()?
                    .ok_or_else(|| anyhow!("No saved index to verify"))?
                    .snapshot;
                crate::snapshot::refresh(&mut snapshot, &cancel)?;
                workspace.save_snapshot(&snapshot)?;
                Ok(Some(Index::new(snapshot)?))
            })();
            let _ = tx.send(LoadEvent::Verified(result));
            ctx.request_repaint();
        });
    }

    fn open_dialog(&mut self, ctx: &egui::Context, scan_folder: bool) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.worker_cancel = scan_folder.then(|| cancel.clone());
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.status = if scan_folder {
            "Choose a folder".into()
        } else {
            "Choose a snapshot".into()
        };
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picker = rfd::FileDialog::new();
            let choice = if scan_folder {
                picker.pick_folder()
            } else {
                picker
                    .add_filter("Disk Atlas snapshot", &["json", "gz"])
                    .pick_file()
            };
            let result = choice
                .map(|path| {
                    let _ = tx.send(LoadEvent::Reading {
                        saved: !scan_folder,
                    });
                    ctx.request_repaint();
                    if scan_folder {
                        snapshot::measure(&path, &cancel).and_then(Index::new)
                    } else {
                        Index::open(&path)
                    }
                })
                .transpose();
            let _ = tx.send(LoadEvent::Done {
                result,
                saved: !scan_folder,
            });
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Some(event) = self.worker.as_ref().map(mpsc::Receiver::try_recv) {
            match event {
                Ok(LoadEvent::Workspace {
                    data,
                    index,
                    mut issues,
                }) => {
                    self.worker = None;
                    self.workspace_data = data;
                    match index {
                        Ok(Some(index)) => self.replace_view(index, true, true),
                        Ok(None) => {}
                        Err(error) => issues.push(format!("{error:#}")),
                    }
                    self.status = issues.join("  ·  ");
                }
                Ok(LoadEvent::Committed(result)) => {
                    self.worker = None;
                    match result {
                        Ok(()) => {
                            self.status.clear();
                            if let Some(view) = &mut self.view {
                                view.saved = true;
                                view.local_index = true;
                            }
                        }
                        Err(error) => self.status = format!("{error:#}"),
                    }
                }
                #[cfg(windows)]
                Ok(LoadEvent::Verified(result)) => {
                    self.worker = None;
                    self.worker_cancel = None;
                    self.status = match result {
                        Ok(Some(index)) => {
                            self.replace_view(index, true, true);
                            String::new()
                        }
                        Ok(None) => String::new(),
                        Err(error) => {
                            self.watch = None;
                            self.watch_failed = true;
                            format!("{error:#}")
                        }
                    };
                }
                Ok(LoadEvent::Saved(result, message)) => {
                    self.worker = None;
                    self.status = match result {
                        Ok(Some(())) => message.into(),
                        Ok(None) => String::new(),
                        Err(error) => format!("{error:#}"),
                    };
                }
                Ok(LoadEvent::Reading { saved }) => {
                    self.status = if saved {
                        "Reading snapshot…".into()
                    } else {
                        "Scanning metadata…".into()
                    }
                }
                Ok(LoadEvent::Done { result, saved }) => {
                    self.worker = None;
                    self.worker_cancel = None;
                    self.status.clear();
                    match result {
                        Ok(Some(index)) => self.replace_view(index, saved, false),
                        Ok(None) => {}
                        Err(error) => self.status = format!("{error:#}"),
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.worker_cancel = None;
                    self.status = "The scan worker ended early.".into();
                }
            }
        }
    }

    fn top(&mut self, ui: &mut egui::Ui) {
        let brand = self.brand.get_or_insert_with(|| {
            let data = brand();
            ui.ctx().load_texture(
                "Disk Atlas mark",
                egui::ColorImage::from_rgba_unmultiplied(
                    [data.width as usize, data.height as usize],
                    &data.rgba,
                ),
                egui::TextureOptions::LINEAR,
            )
        });
        let mark = brand.id();
        ui.horizontal(|ui| {
            ui.image((mark, vec2(32., 32.)));
            ui.label(RichText::new("Disk Atlas").size(20.).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        self.workspace.is_some() && !self.read_only,
                        Button::new("Settings"),
                    )
                    .clicked()
                {
                    self.settings_draft = Some(self.workspace_data.settings.clone());
                    self.settings_error.clear();
                }
                if ui
                    .add_enabled(
                        self.worker.is_none() && !self.read_only,
                        Button::new(RichText::new("Scan folder…").strong().color(TEAL_INK))
                            .fill(TEAL)
                            .stroke(Stroke::NONE),
                    )
                    .clicked()
                {
                    self.open_dialog(ui.ctx(), true);
                }
                if ui
                    .add_enabled(self.worker.is_none(), Button::new("Open snapshot…"))
                    .clicked()
                {
                    self.open_dialog(ui.ctx(), false);
                }
                if self.view.is_some() {
                    ui.add_enabled_ui(self.worker.is_none(), |ui| {
                        ui.menu_button("Export", |ui| {
                            if ui.button("Snapshot…").clicked() {
                                self.save_scan(ui.ctx());
                                ui.close();
                            }
                            if ui.button("Storage report…").clicked() {
                                self.export_report(ui.ctx());
                                ui.close();
                            }
                        });
                    });
                }
                if self.view.as_ref().is_some_and(|view| !view.saved)
                    && !self.read_only
                    && self.workspace.is_some()
                    && ui
                        .add_enabled(self.worker.is_none(), Button::new("Use as saved index"))
                        .clicked()
                {
                    self.confirming_snapshot = true;
                }
                #[cfg(windows)]
                if self.view.as_ref().is_some_and(|view| view.local_index)
                    && !self.read_only
                    && ui
                        .add_enabled(self.worker.is_none(), Button::new("Verify saved index"))
                        .clicked()
                {
                    self.verify_saved(ui.ctx());
                }
                if let Some(cancel) = &self.worker_cancel
                    && ui
                        .add_enabled(!cancel.load(Ordering::Relaxed), Button::new("Cancel scan"))
                        .clicked()
                {
                    cancel.store(true, Ordering::Relaxed);
                    self.status = "Canceling…".into();
                }
            });
        });
    }
}

fn navigation(ui: &mut egui::Ui, view: &mut Explorer) {
    let can_back = !view.history.is_empty();
    let parent = view.index.parent(view.current);
    let shortcuts = ui.input_mut(|input| {
        (
            input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft),
            input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp),
        )
    });
    let mut go = None;
    let mut back = shortcuts.0;
    ui.horizontal(|ui| {
        back |= ui
            .add_enabled(can_back, Button::new("Back"))
            .on_hover_text("Previous view · Alt+Left")
            .clicked();
        if ui
            .add_enabled(parent.is_some(), Button::new("Up"))
            .on_hover_text("Parent folder · Alt+Up")
            .clicked()
            || shortcuts.1
        {
            go = parent;
        }

        if view.crumbs.len() > 3 {
            ui.separator();
            if ui
                .button(review::name(&view.index.snapshot.folders[view.root].path))
                .on_hover_text("Open scan root")
                .clicked()
            {
                go = Some(view.root);
            }
            ui.label(RichText::new("›  …  ›").color(MUTED));
        } else {
            ui.separator();
        }
        let start = if view.crumbs.len() > 3 {
            view.crumbs.len() - 2
        } else {
            0
        };
        for (offset, &id) in view.crumbs[start..].iter().enumerate() {
            if offset > 0 {
                ui.label(RichText::new("›").color(MUTED));
            }
            let path = &view.index.snapshot.folders[id].path;
            let name = review::name(path);
            let last = id == view.current;
            let available = if last {
                ui.available_width()
            } else {
                ui.available_width() - 70.
            };
            let max = available.clamp(28., 185.);
            let width = ui.fonts_mut(|f| {
                f.layout_no_wrap(name.into(), FontId::proportional(14.), TEXT)
                    .size()
                    .x
            });
            if last {
                ui.add_sized(
                    [(width + 6.).clamp(24., max), 25.],
                    egui::Label::new(RichText::new(name).strong()).truncate(),
                )
                .on_hover_text(path);
            } else if ui
                .add_sized(
                    [(width + 15.).clamp(28., max), 28.],
                    Button::new(RichText::new(name).color(TEAL))
                        .truncate()
                        .frame(false),
                )
                .on_hover_text(path)
                .clicked()
            {
                go = Some(id);
            }
        }
    });

    ui.horizontal(|ui| {
        if ui
            .button("Go to folder…")
            .on_hover_text("Enter a saved path · Ctrl+L")
            .clicked()
            || ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::L))
        {
            view.jump = Some(view.index.snapshot.folders[view.current].path.clone());
            view.jump_error = false;
            ui.memory_mut(|memory| memory.request_focus(ui.scope_id().with("folder-jump")));
        }
        if let Some(target) = &mut view.jump {
            let input = ui.add(
                egui::TextEdit::singleline(target)
                    .desired_width(ui.available_width().min(420.))
                    .id(ui.scope_id().with("folder-jump"))
                    .hint_text("Path in the saved index"),
            );
            let submit =
                input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let dismiss =
                ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if dismiss {
                view.jump = None;
            } else if submit {
                go = view.index.row(target.trim().trim_matches('"'));
                view.jump_error = go.is_none();
                if go.is_some() {
                    view.jump = None;
                } else {
                    input.request_focus();
                }
            }
        }
    });
    if view.jump.is_some() && view.jump_error {
        ui.colored_label(AMBER, "The folder isn't in this index.");
    }
    if back {
        view.back();
    } else if let Some(next) = go {
        view.go(next);
    }
}

fn group_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn notices(n: u64) -> String {
    let label = if n == 1 {
        "coverage notice"
    } else {
        "coverage notices"
    };
    format!("{} {label}", group_count(n))
}

fn metric(ui: &mut egui::Ui, title: &str, value: impl Into<String>, font_size: f32) {
    ui.vertical(|ui| {
        ui.label(RichText::new(title).size(12.).color(MUTED));
        ui.label(
            RichText::new(value.into())
                .size(font_size)
                .strong()
                .monospace(),
        );
    });
}

fn summary(ui: &mut egui::Ui, view: &Explorer) {
    let summary = &view.summary;
    let row = &view.index.snapshot.folders[view.current];
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1., LINE))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(15, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 27.;
                metric(ui, "Allocated", bytes(summary.allocated), 19.);
                metric(ui, "Logical", bytes(summary.logical), 19.);
                metric(ui, "Files", group_count(row.files), 19.);
                if row.errors > 0 {
                    ui.label(RichText::new(notices(row.errors)).size(12.).color(AMBER))
                        .on_hover_text(
                            "Some entries could not be included. Open Review for scope guidance.",
                        );
                }
            });
        });
}

fn inline_map(ui: &mut egui::Ui, view: &mut Explorer, height: f32) {
    let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(field, 9., SURFACE);
    let area = field.shrink(4.);
    let tiles = view.inline_tiles.get_or_insert_with(|| {
        let rows = view.scope_matches.as_deref();
        let entries = view.entries.iter().enumerate().filter(|(id, entry)| {
            matches!(entry.kind, Kind::Folder(_))
                && rows.is_none_or(|rows| rows.binary_search(id).is_ok())
        });
        scope_tiles(entries).0
    });
    let total: f64 = tiles.iter().map(|tile| tile.bytes as f64).sum();
    if total == 0. {
        painter.text(
            area.center(),
            Align2::CENTER_CENTER,
            "No measured children to map",
            FontId::proportional(15.),
            MUTED,
        );
        return;
    }
    let mut activate = None;
    let mut selected = None;
    layout(tiles, area, total, &mut |tile, rect| {
        if rect.width() < 4. || rect.height() < 4. {
            return;
        }
        let rect = rect.shrink(2.);
        let entry = tile.entry.map(|i| &view.entries[i]);
        let role = tile.role;
        let title = entry.map_or(
            if role == Role::System {
                "More system items"
            } else {
                "Smaller entries"
            },
            |item| item.name.as_str(),
        );
        let size = bytes(Some(tile.bytes));
        let id = ui
            .scope_id()
            .with(("tile", view.current, tile.entry, role == Role::System));
        let hit = ui.interact(
            rect,
            id,
            if entry.is_some() {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let active = tile.entry.is_some() && tile.entry == view.selected;
        let animation = ui.style().animation_time.min(0.10);
        let hover = ui
            .ctx()
            .animate_bool_with_time(id, hit.hovered(), animation);
        let fill = role_color(role).lerp_to_gamma(TEXT, hover * 0.10);
        painter.rect_filled(rect, 6., fill);
        let line = if active || hit.has_focus() {
            Stroke::new(2., TEAL)
        } else {
            Stroke::new(1., fill.lerp_to_gamma(TEXT, 0.14))
        };
        painter.rect_stroke(rect, 6., line, StrokeKind::Inside);
        if rect.width() >= 55. && rect.height() >= 25. {
            let p = painter.with_clip_rect(rect.shrink(7.));
            let mut label = egui::text::LayoutJob::simple_singleline(
                title.into(),
                FontId::proportional(14.),
                if role == Role::System { MUTED } else { TEXT },
            );
            label.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 19.);
            let label = p.layout_job(label);
            p.galley(rect.left_top() + vec2(10., 9.), label, TEXT);
            let size_font = FontId::monospace(12.);
            let size_label = p.layout_no_wrap(size, size_font, accent(role));
            if rect.height() >= 48. && size_label.size().x <= rect.width() - 16. {
                p.galley(rect.left_top() + vec2(10., 30.), size_label, MUTED);
            }
            if role == Role::System && rect.height() >= 75. && rect.width() >= 92. {
                p.text(
                    rect.left_bottom() + vec2(11., -10.),
                    Align2::LEFT_BOTTOM,
                    "Keep / System",
                    FontId::proportional(11.),
                    MUTED,
                );
            }
        }
        if let Some(entry) = entry {
            let hit = hit
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(format!(
                    "{}\n{} allocated · {}",
                    entry.path,
                    bytes(entry.allocated),
                    entry.role.label()
                ));
            if hit.clicked() {
                selected = tile.entry;
            }
            if hit.double_clicked()
                && let Kind::Folder(id) = entry.kind
            {
                activate = Some(id);
            }
        } else {
            hit.on_hover_text("Smaller entries are listed below the map.");
        }
    });
    if let Some(i) = selected {
        view.selected = Some(i);
    }
    if let Some(id) = activate {
        view.go(id);
    }
}

fn list(ui: &mut egui::Ui, view: &mut Explorer, page: Page, revision: u64) {
    let row_height = 38.;
    let filter = (page == Page::Review)
        .then_some(view.scope_matches.as_deref())
        .flatten();
    let row_count = filter.map_or(view.entries.len(), |rows| rows.len());
    if row_count == 0 {
        let empty = if filter.is_some() {
            "No entries match this filter."
        } else {
            "No indexed children in this folder."
        };
        ui.label(RichText::new(empty).color(MUTED));
        return;
    }
    let (header, _) = ui.allocate_exact_size(vec2(ui.available_width(), 27.), Sense::hover());
    let columns = |r: Rect| [r.left() + 12., r.left() + r.width() * 0.50, r.right() - 15.];
    let [name_x, role_x, size_x] = columns(header);
    for (label, align, x) in [
        ("Name", Align2::LEFT_CENTER, name_x),
        ("Review", Align2::LEFT_CENTER, role_x),
        ("Allocated", Align2::RIGHT_CENTER, size_x),
    ] {
        ui.painter().text(
            pos2(x, header.center().y),
            align,
            label,
            FontId::proportional(12.),
            MUTED,
        );
    }
    ui.painter()
        .hline(header.x_range(), header.bottom(), Stroke::new(1., LINE));
    let mut go = None;
    egui::ScrollArea::vertical()
        .id_salt((revision, view.current, page == Page::Map, filter.is_some()))
        .auto_shrink([false, false])
        .show_rows(ui, row_height, row_count, |ui, range| {
            for row in range {
                let i = filter.map_or(row, |rows| rows[row]);
                let entry = &view.entries[i];
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_height), Sense::hover());
                let hit = ui
                    .interact(rect, ui.scope_id().with(i), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(&entry.path);
                let color = if view.selected == Some(i) {
                    Color32::from_rgb(33, 65, 66)
                } else if hit.hovered() {
                    SURFACE
                } else {
                    CANVAS
                };
                let painter = ui.painter();
                painter.rect_filled(rect, 5., color);
                if hit.has_focus() {
                    painter.rect_stroke(rect, 5., Stroke::new(1., TEAL), StrokeKind::Inside);
                }
                let [name, role, size] = columns(rect);
                painter
                    .with_clip_rect(Rect::from_min_max(rect.min, pos2(role - 8., rect.bottom())))
                    .text(
                        pos2(name, rect.center().y),
                        Align2::LEFT_CENTER,
                        &entry.name,
                        FontId::proportional(14.),
                        if entry.role == Role::System {
                            MUTED
                        } else {
                            TEXT
                        },
                    );
                painter
                    .with_clip_rect(Rect::from_min_max(
                        pos2(role, rect.top()),
                        pos2(size - 93., rect.bottom()),
                    ))
                    .text(
                        pos2(role, rect.center().y),
                        Align2::LEFT_CENTER,
                        entry.role.label(),
                        FontId::proportional(12.),
                        accent(entry.role),
                    );
                painter.text(
                    pos2(size, rect.center().y),
                    Align2::RIGHT_CENTER,
                    bytes(entry.allocated),
                    FontId::monospace(12.),
                    TEXT,
                );
                if hit.clicked() {
                    view.selected = Some(i);
                    view.map_selected = None;
                }
                if hit.double_clicked()
                    && let Kind::Folder(id) = entry.kind
                {
                    go = Some(id);
                }
            }
        });
    if let Some(id) = go {
        view.go(id);
    }
}

fn inspector(ui: &mut egui::Ui, view: &mut Explorer, data: &WorkspaceData, status: &mut String) {
    let selection = view.selection();
    let entry = selection.unwrap_or(&view.summary);
    let open = selection.is_some() && matches!(entry.kind, Kind::Folder(_));
    ui.label(
        RichText::new(if selection.is_some() {
            "Selection"
        } else {
            "Current folder"
        })
        .size(12.)
        .color(MUTED),
    );
    ui.label(RichText::new(&entry.name).size(23.).strong());
    let color = accent(entry.role);
    Frame::new()
        .fill(role_color(entry.role))
        .inner_margin(Margin::symmetric(8, 4))
        .corner_radius(4)
        .show(ui, |ui| {
            ui.label(
                RichText::new(entry.role.label())
                    .size(12.)
                    .strong()
                    .color(color),
            );
        });
    ui.add_space(8.);
    ui.label(
        RichText::new(&entry.path)
            .monospace()
            .color(MUTED)
            .size(12.),
    );
    workspace_view::folder_actions(
        ui,
        &data.settings,
        &entry.path,
        !matches!(entry.kind, Kind::File(_)),
        status,
    );
    if open && ui.button("Open folder in map").clicked() {
        view.go_into();
        return;
    }

    ui.add_space(8.);
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        metric(ui, "Allocated", bytes(entry.allocated), 16.);
        metric(ui, "Logical", bytes(entry.logical), 16.);
    });
    if entry.coverage_notices > 0 {
        ui.label(
            RichText::new(notices(entry.coverage_notices))
                .size(12.)
                .color(AMBER),
        );
    }
    ui.add_space(8.);
    ui.separator();
    ui.label(RichText::new("What to review").size(15.).strong());
    ui.label(RichText::new(entry.guidance).color(MUTED));
    if entry.kind == Kind::Other && entry.role == Role::System {
        ui.label(RichText::new(Role::System.guidance()).color(MUTED));
    }
    workspace_view::folder_evidence(ui, &view.index, &entry.path, data);
    if view.saved {
        ui.add_space(12.);
        let description = view.index.snapshot.verified_at_utc.map_or_else(
            || "Saved snapshot".to_owned(),
            |time| format!("Saved verification {}", history_view::local(time)),
        );
        ui.label(RichText::new(description).size(12.).color(MUTED));
        ui.label(
            RichText::new("Live changes may not be included.")
                .size(12.)
                .color(MUTED),
        );
    }
    if !view.index.snapshot.verification_notice.is_empty() {
        ui.add_space(8.);
        ui.label(
            RichText::new(&view.index.snapshot.verification_notice)
                .color(AMBER)
                .size(12.),
        );
    }
}

fn coverage(ui: &mut egui::Ui, view: &Explorer) {
    let snapshot = &view.index.snapshot;
    ui.label(RichText::new("Coverage").strong().size(24.));
    ui.label(RichText::new(&snapshot.root).monospace().color(MUTED));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 18.;
        metric(
            ui,
            "Indexed folders",
            group_count(snapshot.folders.len() as u64),
            15.,
        );
        metric(
            ui,
            "Recorded notices",
            group_count(snapshot.errors.len() as u64),
            15.,
        );
        ui.vertical(|ui| {
            ui.label(RichText::new("Baseline access").color(MUTED).size(12.));
            ui.label(if snapshot.access_mode.is_empty() {
                "Unknown"
            } else {
                &snapshot.access_mode
            });
        });
    });
    if let Some(time) = snapshot.verified_at_utc {
        ui.label(
            RichText::new(format!("Saved verification {}", history_view::local(time))).color(MUTED),
        );
    }
    if !snapshot.source.is_empty() {
        ui.label(RichText::new(&snapshot.source).color(MUTED));
    }
    if !snapshot.verification_notice.is_empty() {
        ui.colored_label(AMBER, &snapshot.verification_notice);
    } else if !snapshot.complete {
        ui.colored_label(
            AMBER,
            "This snapshot covers only part of the scanned scope.",
        );
    }
    ui.separator();
    if snapshot.errors.is_empty() {
        ui.label(RichText::new("No coverage notices were recorded.").color(MUTED));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("coverage-notices")
        .auto_shrink([false, false])
        .show_rows(ui, 30., snapshot.errors.len(), |ui, rows| {
            for position in rows {
                let message = &snapshot.errors[position];
                let (rect, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 30.), Sense::click());
                if response.hovered() {
                    ui.painter().rect_filled(rect, 4., SURFACE);
                }
                ui.painter().with_clip_rect(rect).text(
                    pos2(rect.left() + 9., rect.center().y),
                    Align2::LEFT_CENTER,
                    message,
                    FontId::monospace(12.),
                    TEXT,
                );
                response.on_hover_text(message).context_menu(|ui| {
                    if ui.button("Copy notice").clicked() {
                        ui.ctx().copy_text(message.clone());
                        ui.close();
                    }
                });
            }
        });
}

impl eframe::App for Desktop {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.poll();
        #[cfg(windows)]
        self.refresh_watch(ui.ctx());
        egui::Panel::top("atlas-command-bar")
            .frame(
                Frame::new()
                    .fill(RAIL)
                    .stroke(Stroke::new(1., LINE))
                    .inner_margin(Margin::symmetric(22, 11)),
            )
            .show(ui, |ui| {
                self.top(ui);
                if !self.status.is_empty() {
                    let color = if self.worker.is_some() { MUTED } else { AMBER };
                    ui.label(RichText::new(&self.status).color(color));
                }
            });
        egui::Panel::top("atlas-pages")
            .frame(
                Frame::new()
                    .fill(CANVAS)
                    .inner_margin(Margin::symmetric(22, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (page, label) in [
                        (Page::Map, "Space map"),
                        (Page::Review, "Scope review"),
                        (Page::Candidates, "Cleanup review"),
                        (Page::LargeFiles, "Large files"),
                        (Page::Coverage, "Coverage"),
                        (Page::Apps, "Apps"),
                        (Page::History, "Space history"),
                    ] {
                        ui.selectable_value(&mut self.page, page, RichText::new(label).strong());
                    }
                });
            });
        if self.page != Page::Map
            && let Some(view) = &mut self.view
        {
            view.map_selected = None;
        }
        let show_rail = match self.page {
            Page::Map | Page::Review | Page::LargeFiles => self.view.is_some(),
            Page::Apps | Page::Candidates => true,
            Page::History | Page::Coverage => false,
        };
        if show_rail {
            let rail = if ui.available_width() < 980. {
                218.
            } else {
                282.
            };
            egui::Panel::right("atlas-inspector")
                .exact_size(rail)
                .frame(
                    Frame::new()
                        .fill(RAIL)
                        .stroke(Stroke::new(1., LINE))
                        .inner_margin(Margin::symmetric(17, 21)),
                )
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt(self.page as u8)
                        .auto_shrink([false, false])
                        .show(ui, |ui| match self.page {
                            Page::Candidates => self.records.candidate_inspector(
                                ui,
                                &self.workspace_data.settings,
                                &mut self.status,
                            ),
                            Page::Apps => self.records.app_inspector(
                                ui,
                                &self.workspace_data.apps,
                                &self.workspace_data.settings,
                                &mut self.status,
                            ),
                            Page::LargeFiles => {
                                if let Some(view) = &self.view {
                                    self.records.file_inspector(
                                        ui,
                                        &view.index,
                                        &self.workspace_data.settings,
                                        &mut self.status,
                                    );
                                }
                            }
                            _ => {
                                if let Some(view) = &mut self.view {
                                    inspector(ui, view, &self.workspace_data, &mut self.status);
                                }
                            }
                        })
                });
        }
        egui::CentralPanel::default().frame(Frame::new().fill(CANVAS).inner_margin(Margin::symmetric(22, 18))).show(ui, |ui| {
            match self.page {
                Page::Candidates => {
                    self.records.candidates(ui);
                    return;
                }
                Page::Apps => { self.records.apps(ui, &self.workspace_data.apps); return; }
                Page::History => { self.history.open(ui, self.workspace.as_ref(), self.read_only); return; }
                _ => {}
            }
            let Some(view) = &mut self.view else {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.);
                    if self.worker.is_some() { ui.spinner(); }
                    ui.label(RichText::new("Explore disk usage").size(32.).strong());
                    ui.label(RichText::new("Open a saved snapshot or scan a folder to get started.").color(MUTED));
                });
                return;
            };
            match self.page {
                Page::LargeFiles => { self.records.files(ui, &view.index); return; }
                Page::Coverage => { coverage(ui, view); return; }
                _ => {}
            }
            navigation(ui, view);
            ui.add_space(3.);
            summary(ui, view);
            if self.page == Page::Map {
                let height = (ui.available_height() * 0.66).clamp(184., 520.);
                space_map::draw(ui, view, height);
                ui.label(RichText::new(if view.overlap { "Scanned children · Some entries overlap the recorded parent total" } else { "Scanned children" }).size(13.).strong());
            } else {
                ui.label(RichText::new("Inspect the largest entries first").size(16.).strong());
                ui.label(RichText::new("Each entry shows its measured footprint and what to check before making changes.").color(MUTED));
            }
            if self.page == Page::Review {
                let changed = ui.horizontal_wrapped(|ui| {
                    let changed = workspace_view::input(ui, &mut view.scope_query, "Filter this folder");
                    ui.checkbox(&mut self.show_inline_map, "Folder map");
                    changed
                }).inner;
                if changed {
                    view.update_scope_filter();
                    ui.ctx().request_repaint();
                }
                if self.show_inline_map {
                    let width = ui.available_width();
                    egui::Resize::default().id_salt("scope-folder-map").default_width(width).min_width(width).max_width(width)
                        .default_height(175.).min_height(100.).max_height(300.)
                        .resizable([false, true])
                        .show(ui, |ui| {
                            let height = ui.available_height().clamp(100., 300.);
                            inline_map(ui, view, height);
                        });
                }
            }
            list(ui, view, self.page, self.revision);
        });

        if self.confirming_snapshot {
            let prompt =
                egui::Modal::new(egui::Id::unique("replace-atlas-snapshot")).show(ui.ctx(), |ui| {
                    ui.heading("Set the saved Disk Atlas index?");
                    ui.label("This scan will open next time. Only the saved index changes.");
                    ui.horizontal(|ui| {
                        (
                            ui.button("Use this scan").clicked(),
                            ui.button("Cancel").clicked(),
                        )
                    })
                    .inner
                });
            if prompt.inner.0 {
                self.confirming_snapshot = false;
                self.save_current_index(ui.ctx());
            } else if prompt.inner.1 || prompt.should_close() {
                self.confirming_snapshot = false;
            }
        }
        workspace_view::settings_modal(
            ui.ctx(),
            &mut self.settings_draft,
            self.workspace.as_ref(),
            &mut self.workspace_data.settings,
            &mut self.settings_error,
        );
    }
}

#[path = "desktop_review.rs"]
mod capture;
pub use capture::capture;
