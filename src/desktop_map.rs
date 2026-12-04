use super::{
    CANVAS, Explorer, MUTED, SURFACE, TEAL, TEXT, Tile, bytes, layout, role_color, scope_tiles,
};
use crate::{
    Index,
    review::{self, Entry, Kind, Role},
};
use eframe::egui::{
    self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};

const TITLE_HEIGHT: f32 = 24.;
const MAX_DEPTH: usize = 3;

#[derive(Default)]
pub(super) struct MapLayout {
    size: Vec2,
    tiles: Vec<MapTile>,
}

struct MapTile {
    area: Rect,
    row: Option<usize>,
    entry: Option<Entry>,
    allocated: u64,
    role: Role,
    color: Color32,
    depth: usize,
    nested: bool,
}

impl MapLayout {
    fn add_level(
        &mut self,
        index: &Index,
        entries: &[Entry],
        tiles: &[Tile],
        area: Rect,
        depth: usize,
        family: Option<Color32>,
    ) {
        let total = tiles.iter().map(|tile| tile.bytes as f64).sum();
        let mut position = 0;
        layout(tiles, area, total, &mut |tile, area| {
            let shade = position % 3;
            position += 1;
            if area.width() < 5. || area.height() < 5. {
                return;
            }
            let area = area.shrink(1.);
            let entry = tile.entry.map(|row| &entries[row]);
            let color = match tile.role {
                Role::System => role_color(Role::System).lerp_to_gamma(CANVAS, shade as f32 * 0.1),
                Role::Other => family
                    .unwrap_or_else(|| role_color(tile.role))
                    .lerp_to_gamma(CANVAS, 0.4),
                _ => family.map_or_else(
                    || role_color(tile.role),
                    |color| {
                        color.lerp_to_gamma(
                            if shade == 0 { TEXT } else { CANVAS },
                            0.10 * (shade + 1) as f32,
                        )
                    },
                ),
            };
            let child = entry.and_then(|entry| match entry.kind {
                Kind::Folder(id)
                    if depth < MAX_DEPTH && area.width() > 100. && area.height() > 76. =>
                {
                    if index.children(id).is_empty()
                        && !index.known_files(id).iter().any(|&file| {
                            let file = &index.snapshot.large_files[file];
                            file.allocation_known && file.allocated > 0
                        })
                    {
                        return None;
                    }
                    let entries = review::entries(index, id);
                    let tiles = scope_tiles(entries.iter().enumerate()).0;
                    (!tiles.is_empty()).then_some((entries, tiles))
                }
                _ => None,
            });
            self.tiles.push(MapTile {
                area,
                row: (depth == 0).then_some(tile.entry).flatten(),
                entry: entry.cloned(),
                allocated: tile.bytes,
                role: tile.role,
                color,
                depth,
                nested: child.is_some(),
            });
            if let Some((entries, tiles)) = child {
                let inner =
                    Rect::from_min_max(area.min + vec2(3., TITLE_HEIGHT), area.max - vec2(3., 3.));
                self.add_level(
                    index,
                    &entries,
                    &tiles,
                    inner,
                    depth + 1,
                    Some(family.unwrap_or(color)),
                );
            }
        });
    }

    fn rebuild(&mut self, index: &Index, entries: &[Entry], tiles: &[Tile], size: Vec2) {
        self.size = size;
        self.tiles.clear();
        let area = Rect::from_min_size(Pos2::ZERO, size).shrink(4.);
        self.add_level(index, entries, tiles, area, 0, None);
    }
}

pub(super) fn draw(ui: &mut egui::Ui, view: &mut Explorer, height: f32) {
    let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    if view.map_layout.size != field.size() {
        view.map_layout
            .rebuild(&view.index, &view.entries, &view.tiles, field.size());
    }
    let painter = ui.painter_at(field);
    painter.rect_filled(field, 7., SURFACE);
    if view.map_layout.tiles.is_empty() {
        painter.text(
            field.center(),
            Align2::CENTER_CENTER,
            "No measured children to map",
            FontId::proportional(15.),
            MUTED,
        );
        return;
    }
    let mut selected = None;
    let mut activate = None;
    let mut outline = None;
    for (i, tile) in view.map_layout.tiles.iter().enumerate() {
        let rect = tile.area.translate(field.min.to_vec2());
        let entry = tile.entry.as_ref();
        // A parent owns its title band; children own the map area beneath it.
        let hit_rect = if tile.nested {
            Rect::from_min_max(rect.min, pos2(rect.right(), rect.top() + TITLE_HEIGHT))
        } else {
            rect
        };
        let id = ui.scope_id().with(("space-tile", view.current, i));
        let sense = if entry.is_some() {
            Sense::click()
        } else {
            Sense::hover()
        };
        let hit = ui.interact(hit_rect, id, sense);
        let active = entry
            .zip(view.selection())
            .is_some_and(|(entry, selected)| {
                entry.kind == selected.kind && entry.path == selected.path
            });
        if active || hit.has_focus() {
            outline = Some(rect);
        }
        let hover = ui.ctx().animate_bool_with_time(id, hit.hovered(), 0.1);
        let fill = tile.color.lerp_to_gamma(TEXT, hover * 0.13);
        painter.rect_filled(rect, 3., fill);
        painter.rect_stroke(
            rect,
            3.,
            Stroke::new(1., fill.lerp_to_gamma(TEXT, 0.18)),
            StrokeKind::Inside,
        );
        let title = entry.map_or(
            if tile.role == Role::System {
                "More system items"
            } else {
                "Smaller entries"
            },
            |entry| entry.name.as_str(),
        );
        if rect.width() >= 45. && rect.height() >= 21. {
            let inside = painter.with_clip_rect(rect.shrink2(vec2(5., 2.)));
            let label_color = if tile.role == Role::System {
                MUTED
            } else {
                TEXT
            };
            let mut label = egui::text::LayoutJob::simple_singleline(
                title.into(),
                FontId::proportional(if tile.depth == 0 { 14. } else { 12. }),
                label_color,
            );
            label.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 13.);
            inside.galley(
                rect.min + vec2(6., 4.),
                inside.layout_job(label),
                label_color,
            );
            if !tile.nested && rect.height() >= 40. {
                let size = inside.layout_no_wrap(
                    bytes(Some(tile.allocated)),
                    FontId::monospace(11.),
                    MUTED,
                );
                if size.size().x <= rect.width() - 12. {
                    inside.galley(rect.min + vec2(6., 22.), size, MUTED);
                }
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
                selected = Some((tile.row, entry));
            }
            if hit.double_clicked()
                && let Kind::Folder(id) = entry.kind
            {
                activate = Some(id);
            }
        } else {
            hit.on_hover_text("Open the folder or use the list to inspect smaller entries.");
        }
    }
    if let Some(rect) = outline {
        painter.rect_stroke(rect, 3., Stroke::new(2., TEAL), StrokeKind::Inside);
    }
    if let Some((direct, entry)) = selected {
        view.selected = direct;
        view.map_selected = direct.is_none().then(|| entry.clone());
    }
    if let Some(id) = activate {
        view.go(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::capture;

    #[test]
    fn layout_displays_descendants_and_keeps_parent_title_clear() -> anyhow::Result<()> {
        let view = Explorer::new(capture::fixture()?, true);
        let mut map = MapLayout::default();
        map.rebuild(&view.index, &view.entries, &view.tiles, vec2(900., 440.));
        let users = map
            .tiles
            .iter()
            .find(|tile| {
                tile.entry
                    .as_ref()
                    .is_some_and(|entry| entry.path == r"S:\Users")
            })
            .unwrap();
        let media = map
            .tiles
            .iter()
            .find(|tile| {
                tile.entry
                    .as_ref()
                    .is_some_and(|entry| entry.path == r"S:\Users\Avery\Media")
            })
            .unwrap();
        assert!(users.nested);
        assert_eq!(media.depth, 2);
        assert!(users.area.contains_rect(media.area));
        assert!(media.area.top() > users.area.top() + TITLE_HEIGHT);
        assert!(media.row.is_none());
        Ok(())
    }

    #[test]
    fn a_nested_tile_click_selects_the_folder_without_replacing_the_scope() -> anyhow::Result<()> {
        let mut view = Explorer::new(capture::fixture()?, true);
        let ctx = egui::Context::default();
        let mut origin = Pos2::ZERO;
        let input = |time, events| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900., 540.))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut frame = ctx.run_ui(input(0., Vec::new()), |ui| {
            origin = ui.next_widget_position();
            draw(ui, &mut view, 440.);
        });
        frame.textures_delta.clear();
        let media = view
            .map_layout
            .tiles
            .iter()
            .find(|tile| {
                tile.entry
                    .as_ref()
                    .is_some_and(|entry| entry.path == r"S:\Users\Avery\Media")
            })
            .unwrap();
        let pos = pos2(media.area.center().x, media.area.min.y + 11.) + origin.to_vec2();
        for (time, pressed) in [(0.1, true), (0.2, false)] {
            let mut frame = ctx.run_ui(
                input(
                    time,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
                |ui| draw(ui, &mut view, 440.),
            );
            frame.textures_delta.clear();
        }
        assert_eq!(view.selection().unwrap().path, r"S:\Users\Avery\Media");
        assert_eq!(view.current, view.root);
        view.go_into();
        assert_eq!(view.summary.path, r"S:\Users\Avery\Media");
        view.back();
        assert_eq!(view.current, view.root);
        Ok(())
    }
}
